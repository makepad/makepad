use crate::decode::{value_type, Reader};
use crate::ir::*;
use crate::{invalid, simd, Result, ValType, WasmError, WasmLimits};
use crate::types::{Composite, Field, Heap, Signature, Type, Type::*};

impl CompiledModule {
    pub(crate) fn struct_fields(&self, idx: u32) -> Result<&[Field]> {
        match self.types.get(idx as usize).map(|t| &t.kind) {
            Some(Composite::Struct(fields)) => Ok(fields),
            Some(_) => invalid("expected struct type"),
            None => invalid("unknown type"),
        }
    }

    pub(crate) fn array_field(&self, idx: u32) -> Result<Field> {
        match self.types.get(idx as usize).map(|t| &t.kind) {
            Some(Composite::Array(field)) => Ok(*field),
            Some(_) => invalid("expected array type"),
            None => invalid("unknown type"),
        }
    }
}

/// Constructors have the same immediates and operand types in functions and
/// constant expressions. Check up to one more operand than can be present.
/// This either reports underflow or reaches a polymorphic stack bottom,
/// without looping over a potentially huge array.new_fixed count.
pub(crate) fn gc_const(r: &mut Reader<'_>, module: &CompiledModule, op: u32, limit: usize,
    mut pop: impl FnMut(Type) -> Result<Type>) -> Result<(Init, Type)> {
    let checks = limit.saturating_add(1);
    let mut idx = 0;
    let mut count = 0;
    let result = match op {
        0 | 1 => {
            idx = r.u32()?;
            let fields = module.struct_fields(idx)?;
            if op == 0 {
                for f in fields.iter().rev().take(checks) { pop(f.ty)?; }
            } else if fields.iter().any(|f| !f.ty.defaultable()) {
                return invalid("non-defaultable field");
            }
            Ref { nullable: false, heap: Heap::Index(idx) }
        }
        6..=8 => {
            idx = r.u32()?;
            let field = module.array_field(idx)?;
            if op == 8 {
                count = r.u32()?;
                for _ in 0..(count as usize).min(checks) { pop(field.ty)?; }
            } else {
                pop(I32)?;
                if op == 6 { pop(field.ty)?; }
                else if !field.ty.defaultable() { return invalid("non-defaultable element"); }
            }
            Ref { nullable: false, heap: Heap::Index(idx) }
        }
        26 | 27 => {
            let (input, heap) = if op == 26 { (Heap::Extern, Heap::Any) } else { (Heap::Any, Heap::Extern) };
            let source = pop(Ref { nullable: true, heap: input })?;
            Ref { nullable: source.defaultable(), heap }
        }
        28 => { pop(I32)?; Ref { nullable: false, heap: Heap::I31 } }
        2..=5 | 9..=25 | 29 | 30 => return invalid("constant expression required"),
        _ => return Err(malformed!("illegal opcode")),
    };
    Ok((Init::Gc(op as u8, idx, count), result))
}

struct Control {
    kind: u8,
    init_height: usize,
    start: usize,
    height: usize,
    params: Vec<Type>,
    results: Vec<Type>,
    unreachable: bool,
    otherwise: Option<usize>,
    branches: Vec<(usize, usize)>,
}

struct Validator<'a> {
    module: &'a CompiledModule,
    locals: Vec<Type>,
    initialized: Vec<bool>,
    // First assignments in each control scope are undone at else/end.
    assignments: Vec<usize>,
    stack: Vec<Option<Type>>,
    controls: Vec<Control>,
    code: Vec<Instr>,
    limit: usize,
    saw_ref: bool,
    saw_vector: bool,
    uses_memory_zero: bool,
    consts_u64: Vec<u64>,
    consts_v128: Vec<crate::V128>,
    branches: Vec<BrTarget>,
    cast_types: Vec<Type>,
    handlers: Vec<Handler>,
    br_tables: Vec<Box<[BrTarget]>>,
    mem_args: Vec<(u32, u64)>,
}

impl<'a> Validator<'a> {
    fn pop(&mut self, expect: Option<Type>) -> Result<Option<Type>> {
        let c = self.controls.last().unwrap();
        if self.stack.len() == c.height {
            if c.unreachable { return Ok(None); }
            return invalid("operand stack underflow");
        }
        let actual = self.stack.pop().unwrap();
        if actual.zip(expect).is_some_and(|(a, e)| !self.module.subtype(a, e)) { return invalid("operand type mismatch"); }
        Ok(actual)
    }
    fn non_null(&mut self) -> Result<Type> {
        match self.pop(None)? {
            Some(Ref { heap, .. }) => Ok(Ref { nullable: false, heap }),
            None => Ok(Ref { nullable: false, heap: Heap::Bottom }),
            _ => invalid("expected reference"),
        }
    }
    fn matches(&self, actual: &[Type], expected: &[Type]) -> bool {
        actual.len() == expected.len() && actual.iter().zip(expected).all(|(&a, &e)| self.module.subtype(a, e))
    }
    fn inputs(&mut self, types: &[Type]) -> Result<()> {
        for &t in types.iter().rev() { self.pop(Some(t))?; }
        Ok(())
    }
    fn outputs(&mut self, types: &[Type]) {
        self.saw_vector |= types.contains(&V128);
        self.saw_ref |= types.iter().any(|t| t.is_ref());
        self.stack.extend(types.iter().copied().map(Some));
    }
    fn unreachable(&mut self) {
        let c = self.controls.last_mut().unwrap();
        self.stack.truncate(c.height);
        c.unreachable = true;
    }
    fn branch(&mut self, depth: u32, slot: usize) -> Result<(BrTarget, Vec<Type>)> {
        let idx = self.controls.len().checked_sub(1).and_then(|top| top.checked_sub(depth as usize))
            .ok_or(WasmError::CompileError("branch depth"))?;
        let c = &mut self.controls[idx];
        let (pc, types) = if c.kind == 3 { (c.start, &c.params) } else {
            c.branches.push((self.code.len(), slot));
            (0, &c.results)
        };
        Ok((BrTarget { pc: pc as u32, height: c.height, arity: types.len() }, types.clone()))
    }
    fn tag_params(&self, tag: u32) -> Result<&'a [Type]> {
        let i = self.module.tags.get(tag as usize).ok_or(WasmError::CompileError("unknown tag"))?;
        Ok(&self.module.types[*i as usize].params)
    }
    fn block(&mut self, r: &mut Reader<'_>, kind: u8) -> Result<()> {
        let (params, results) = match r.0.first().copied() {
            Some(0x40) => { r.byte()?; (vec![], vec![]) }
            Some(t) if matches!(t, 0x63 | 0x64) || value_type(t).is_ok() => (vec![], vec![r.ty(self.module.types.len())?]),
            _ => {
                let idx = u32::try_from(r.signed(33)?).map_err(|_| malformed!("malformed block type"))?;
                let t = self.module.function_type(idx)?;
                (t.params.clone(), t.results.clone())
            }
        };
        if kind == 0x1f {
            let mut catches = Vec::new();
            for _ in 0..r.count()? {
                let form = r.byte()?;
                let tag = match form {
                    0 | 1 => Some(r.u32()?),
                    2 | 3 => None,
                    _ => return Err(malformed!("malformed catch")),
                };
                let (target, mut types) = self.branch(r.u32()?, catches.len())?;
                let with_ref = form & 1 != 0;
                if with_ref {
                    let exn = Ref { nullable: false, heap: Heap::Exn };
                    if !types.pop().is_some_and(|t| self.module.subtype(exn, t)) { return invalid("catch reference type"); }
                }
                let payload = match tag { Some(i) => self.tag_params(i)?, None => &[] };
                if !self.matches(payload, &types) { return invalid("catch type mismatch"); }
                catches.push((tag, target, with_ref));
            }
            self.code.push(Instr::TryTable(self.handlers.len() as u32));
            self.handlers.push(Handler { start: self.code.len(), end: 0, catches });
        }
        if kind == 4 { self.pop(Some(I32))?; self.code.push(Instr::If(0)); }
        self.inputs(&params)?;
        let height = self.stack.len();
        self.outputs(&params);
        self.controls.push(Control { kind, init_height: self.assignments.len(), start: self.code.len(), height, params, results,
            unreachable: false, otherwise: None, branches: vec![] });
        Ok(())
    }
    fn end(&mut self, is_else: bool) -> Result<()> {
        let results = self.controls.last().unwrap().results.clone();
        self.inputs(&results)?;
        let mut c = self.controls.pop().unwrap();
        for i in self.assignments.drain(c.init_height..) { self.initialized[i] = false; }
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
        if c.kind == 0x1f {
            let Instr::TryTable(i) = self.code[c.start - 1] else { unreachable!() };
            self.handlers[i as usize].end = self.code.len();
        }
        if c.kind == 4 {
            if let Some(at) = c.otherwise { self.code[at] = Instr::Jump(after); }
            else {
                if !self.matches(&c.params, &results) { return invalid("implicit else type"); }
                self.code[c.start - 1] = Instr::If(after);
            }
        }
        for (at, slot) in c.branches {
            match &mut self.code[at] {
                Instr::Jump(pc) | Instr::JumpIf(pc) => *pc = after,
                Instr::Br(i) | Instr::BrIf(i) | Instr::BrOnNull(i) | Instr::BrOnNonNull(i)
                | Instr::Cast(_, _, i) => self.branches[*i as usize].pc = after,
                Instr::TryTable(i) => self.handlers[*i as usize].catches[slot].1.pc = after,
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
    fn memarg(&self, r: &mut Reader<'_>, align: u32, atomic: bool) -> Result<(u32, u64)> {
        let flags = r.u32()?;
        if flags >= 0x80 { return Err(malformed!("malformed memop flags")); }
        let mem = if flags & 0x40 != 0 { r.u32()? } else { 0 };
        let offset = r.u64()?;
        if mem as usize >= self.module.memories.len() || flags & 0x3f > align || atomic && flags & 0x3f != align {
            return invalid("invalid memory alignment or index");
        }
        if self.module.memories[mem as usize].addr == ValType::I32 && offset > u64::from(u32::MAX) {
            return invalid("offset out of range");
        }
        Ok((mem, offset))
    }
    fn memory(&self, r: &mut Reader<'_>) -> Result<u32> {
        let mem = r.u32()?;
        if mem as usize >= self.module.memories.len() { return invalid("unknown memory"); }
        Ok(mem)
    }
    fn table(&self, r: &mut Reader<'_>) -> Result<(u32, Type)> {
        let i = r.u32()?;
        Ok((i, *self.module.table_refs.get(i as usize).ok_or(WasmError::CompileError("unknown table"))?))
    }
    fn data(&self, r: &mut Reader<'_>) -> Result<u32> {
        let i = r.u32()?;
        let count = self.module.data_count.ok_or(malformed!("data count section required"))?;
        if i >= count { return invalid("unknown data segment"); }
        Ok(i)
    }
    fn element(&self, r: &mut Reader<'_>) -> Result<(u32, Type)> {
        let i = r.u32()?;
        let segment = self.module.elements.get(i as usize).ok_or(WasmError::CompileError("unknown element segment"))?;
        Ok((i, segment.ty))
    }
    fn instr(&mut self, r: &mut Reader<'_>, op: u8) -> Result<()> {
        let ins = match op {
            0 => { self.unreachable(); Instr::Trap }
            1 => return Ok(()),
            2..=4 | 0x1f => return self.block(r, op),
            8 => {
                let tag = r.u32()?;
                self.inputs(self.tag_params(tag)?)?;
                self.unreachable();
                Instr::Throw(tag)
            }
            0x0a => {
                self.pop(Some(Ref { nullable: true, heap: Heap::Exn }))?;
                self.unreachable();
                Instr::ThrowRef
            }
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
                targets.try_reserve_exact(depths.len() + 1).map_err(|_| limit!("branch table size"))?;
                for (i, d) in depths.into_iter().enumerate() {
                    let (t, arm) = self.branch(d, i)?;
                    if arm.len() != types.len() { return invalid("br_table arity"); }
                    // Each target checks the same operands, including polymorphic unknowns.
                    let saved = self.stack.len();
                    for (n, &ty) in arm.iter().rev().enumerate() {
                        let top = self.controls.last().unwrap();
                        if n >= saved - top.height {
                            if !top.unreachable { return invalid("br_table underflow"); }
                        } else if self.stack[saved - 1 - n].is_some_and(|v| !self.module.subtype(v, ty)) { return invalid("br_table type"); }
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
            0x10..=0x15 => {
                let idx = r.u32()?;
                let (sig, instr) = match op {
                    0x10 | 0x12 => {
                        let sig = *self.module.funcs.get(idx as usize).ok_or(WasmError::CompileError("unknown function"))?;
                        (sig, if op == 0x10 { Instr::Call(idx) } else { Instr::TailCall(idx) })
                    }
                    0x11 | 0x13 => {
                        let (table, element) = self.table(r)?;
                        if !self.module.subtype(element, Type::FUNCREF) { return invalid("call_indirect needs funcref table"); }
                        self.pop(Some(self.module.tables[table as usize].limits.addr.into()))?;
                        (idx, if op == 0x11 { Instr::Indirect(idx, table) } else { Instr::TailIndirect(idx, table) })
                    }
                    _ => (idx, if op == 0x14 { Instr::CallRef(idx) } else { Instr::TailCallRef(idx) }),
                };
                let ty = self.module.function_type(sig)?;
                if op >= 0x14 { self.pop(Some(Ref { nullable: true, heap: Heap::Index(sig) }))?; }
                self.inputs(&ty.params)?;
                if matches!(op, 0x12 | 0x13 | 0x15) {
                    if !self.matches(&ty.results, &self.controls[0].results) { return invalid("tail call result type"); }
                    self.unreachable();
                } else { self.outputs(&ty.results); }
                instr
            }
            26 => { self.pop(None)?; Instr::Drop }
            27 | 28 => {
                let declared = if op == 28 {
                    if r.u32()? != 1 { return invalid("select arity"); } Some(r.ty(self.module.types.len())?)
                } else { None };
                self.pop(Some(I32))?;
                let b = self.pop(declared)?;
                let a = self.pop(declared.or(b))?;
                let ty = declared.or(a).or(b);
                if declared.is_none() && ty.is_some_and(Type::is_ref) { return invalid("untyped reference select"); }
                self.stack.push(ty); Instr::Select
            }
            0x20..=0x22 => {
                let idx = r.u32()?;
                let ty = *self.locals.get(idx as usize).ok_or(WasmError::CompileError("unknown local"))?;
                if op != 0x20 { self.pop(Some(ty))?; }
                if !self.initialized[idx as usize] {
                    if op == 0x20 { return invalid("uninitialized local"); }
                    self.initialized[idx as usize] = true;
                    self.assignments.push(idx as usize);
                }
                if op != 0x21 { self.outputs(&[ty]); }
                if ty == V128 { Instr::LocalVector(op, idx) }
                else if ty.is_ref() { Instr::LocalRef(op, idx) }
                else { match op { 0x20 => Instr::LocalGet(idx), 0x21 => Instr::LocalSet(idx), _ => Instr::LocalTee(idx) } }
            }
            0x23 | 0x24 => {
                let idx = r.u32()?;
                let t = self.module.globals.get(idx as usize).ok_or(WasmError::CompileError("unknown global"))?;
                let value = self.module.global_values[idx as usize];
                if op == 0x23 { self.outputs(&[value]); }
                else if t.mutable { self.pop(Some(value))?; } else { return invalid("immutable global"); }
                Instr::Global(op, idx)
            }
            0x25 | 0x26 => {
                let (idx, t) = self.table(r)?;
                if op == 0x26 { self.pop(Some(t))?; }
                self.pop(Some(self.module.tables[idx as usize].limits.addr.into()))?;
                if op == 0x25 { self.outputs(&[t]); }
                Instr::Table(op, idx)
            }
            0x28..=0x3e => {
                let (ty, align) = memory_type(op);
                let (mem, offset) = self.memarg(r, align, false)?;
                let addr = self.module.memories[mem as usize].addr;
                if op >= 0x36 { self.pop(Some(ty.into()))?; }
                self.pop(Some(addr.into()))?;
                if op < 0x36 { self.outputs(&[ty.into()]); }
                if mem != 0 || addr == ValType::I64 || self.module.memory_is_shared(mem as usize) {
                    let i = self.consts_u64.len() as u32;
                    self.consts_u64.push(offset);
                    Instr::MemoryAt(op, mem, i)
                } else {
                    self.uses_memory_zero = true;
                    let offset = offset as u32;
                    match op { 0x28 => Instr::I32Load(offset), 0x36 => Instr::I32Store(offset),
                        0x2d => Instr::I32Load8U(offset), 0x3a => Instr::I32Store8(offset), _ => Instr::Memory(op, offset) }
                }
            }
            0x3f | 0x40 => {
                let mem = self.memory(r)?;
                let addr = self.module.memories[mem as usize].addr.into();
                if op == 0x40 { self.pop(Some(addr))?; }
                self.outputs(&[addr]); Instr::Memory(op, mem)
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
                self.pop(Some(input.into()))?; if binary { self.pop(Some(input.into()))?; }
                self.outputs(&[output.into()]);
                match op {
                    0x45 => Instr::I32Eqz, 0x48 => Instr::I32LtS, 0x4e => Instr::I32GeS,
                    0x6a => Instr::I32Add, 0x6b => Instr::I32Sub, 0x6c => Instr::I32Mul, 0x74 => Instr::I32Shl,
                    _ => Instr::Numeric(op),
                }
            }
            0xd0 => { let t = r.heap_type(true, self.module.types.len())?; self.outputs(&[t]); Instr::RefNull(t.storage(&self.module.types)) }
            0xd1 => {
                if self.pop(None)?.is_some_and(|t| !t.is_ref()) { return invalid("ref.is_null type"); }
                self.outputs(&[I32]); Instr::IsNull
            }
            0xd2 => {
                let idx = r.u32()?;
                if idx as usize >= self.module.funcs.len() || !self.module.declared.contains(&idx) { return invalid("undeclared ref.func"); }
                self.outputs(&[self.module.func_ref(idx)]); Instr::RefFunc(idx)
            }
            0xd3 => {
                self.inputs(&[Ref { nullable: true, heap: Heap::Eq }; 2])?;
                self.outputs(&[I32]);
                Instr::RefEq
            }
            0xd4 => {
                let refined = self.non_null()?;
                self.outputs(&[refined]);
                Instr::AsNonNull
            }
            0xd5 | 0xd6 => {
                let (target, mut types) = self.branch(r.u32()?, 0)?;
                let refined = self.non_null()?;
                if op == 0xd6 {
                    let Some(last) = types.pop().filter(|t| t.is_ref()) else { return invalid("branch needs reference"); };
                    if !self.module.subtype(refined, last) { return invalid("branch reference type"); }
                }
                self.inputs(&types)?;
                self.outputs(&types);
                let i = self.branches.len() as u32;
                self.branches.push(target);
                if op == 0xd5 {
                    self.outputs(&[refined]);
                    Instr::BrOnNull(i)
                } else { Instr::BrOnNonNull(i) }
            }
            0xfb => self.gc(r)?,
            0xfc => return self.bulk(r),
            0xfd => return self.vector(r),
            0xfe => {
                let op = u8::try_from(r.u32()?).map_err(|_| malformed!("illegal atomic opcode"))?;
                let (mem, offset) = if op == 3 {
                    if r.byte()? != 0 { return Err(malformed!("invalid atomic fence immediate")); }
                    (0, 0)
                } else {
                    let align = crate::threads::alignment(op).ok_or(malformed!("illegal atomic opcode"))?;
                    self.memarg(r, align, true)?
                };
                let idx = self.consts_u64.len() as u32;
                self.consts_u64.push(offset);
                let ins = Instr::MemoryAt(crate::threads::ATOMIC | op, mem, idx);
                let sig = crate::threads::atomic_signature(self.module, ins).ok_or(malformed!("illegal atomic opcode"))?;
                for &t in sig.params().iter().rev() { self.pop(Some(t.into()))?; }
                if let Some(t) = sig.result { self.outputs(&[t.into()]); }
                ins
            }
            _ => return Err(malformed!("illegal opcode")),
        };
        self.code.push(ins);
        Ok(())
    }
    fn gc(&mut self, r: &mut Reader<'_>) -> Result<Instr> {
        let op = r.u32()?;
        let mut a = 0;
        let mut b = 0;
        match op {
            0 | 1 | 6..=8 | 26..=28 => {
                let available = self.stack.len() - self.controls.last().unwrap().height;
                let (init, result) = gc_const(r, self.module, op, available, |ty| {
                    Ok(self.pop(Some(ty))?.unwrap_or(Ref { nullable: false, heap: Heap::Bottom }))
                })?;
                let Init::Gc(_, idx, count) = init else { unreachable!() };
                a = idx;
                b = count;
                self.outputs(&[result]);
            }
            2..=5 => {
                a = r.u32()?;
                b = r.u32()?;
                let f = self.module.struct_fields(a)?.get(b as usize).ok_or(WasmError::CompileError("unknown field"))?;
                let object = Ref { nullable: true, heap: Heap::Index(a) };
                if op == 5 {
                    if !f.mutable { return invalid("immutable field"); }
                    self.inputs(&[object, f.ty])?;
                } else {
                    if f.packed.is_some() != (op != 2) { return invalid("invalid field extension"); }
                    self.inputs(&[object])?;
                    self.outputs(&[f.ty]);
                }
            }
            15 | 29 | 30 => {
                self.inputs(&[Ref { nullable: true, heap: if op == 15 { Heap::Array } else { Heap::I31 } }])?;
                self.outputs(&[I32]);
            }
            9..=14 | 16..=19 => {
                a = r.u32()?;
                let f = self.module.array_field(a)?;
                let array = Ref { nullable: true, heap: Heap::Index(a) };
                if op >= 14 && !f.mutable { return invalid("immutable array"); }
                match op {
                    9 | 10 | 18 | 19 => {
                        if matches!(op, 9 | 18) {
                            b = self.data(r)?;
                            if f.ty.is_ref() { return invalid("array type is not numeric or vector"); }
                        } else {
                            let (idx, ty) = self.element(r)?;
                            b = idx;
                            if !self.module.subtype(ty, f.ty) { return invalid("array element type mismatch"); }
                        }
                        if op < 11 {
                            self.inputs(&[I32, I32])?;
                            self.outputs(&[Ref { nullable: false, heap: Heap::Index(a) }]);
                        } else {
                            self.inputs(&[array, I32, I32, I32])?;
                        }
                    }
                    11..=13 => {
                        if f.packed.is_some() != (op != 11) { return invalid("invalid element extension"); }
                        self.inputs(&[array, I32])?;
                        self.outputs(&[f.ty]);
                    }
                    14 => self.inputs(&[array, I32, f.ty])?,
                    16 => self.inputs(&[array, I32, f.ty, I32])?,
                    17 => {
                        b = r.u32()?;
                        let src = self.module.array_field(b)?;
                        if f.packed != src.packed || !self.module.subtype(src.ty, f.ty) { return invalid("array types do not match"); }
                        self.inputs(&[array, I32, Ref { nullable: true, heap: Heap::Index(b) }, I32, I32])?;
                    }
                    _ => unreachable!(),
                }
            }
            20..=25 => return self.cast(r, op as u8),
            _ => return Err(malformed!("illegal opcode")),
        }
        Ok(Instr::Gc(op as u8, a, b))
    }
    fn cast(&mut self, r: &mut Reader<'_>, op: u8) -> Result<Instr> {
        let count = self.module.types.len();
        let (target, branch) = if op < 24 {
            let target = r.heap_type(op & 1 != 0, count)?;
            let Ref { heap, .. } = target else { unreachable!() };
            self.inputs(&[Ref { nullable: true, heap: heap.top(&self.module.types) }])?;
            self.outputs(&[if op < 22 { I32 } else { target }]);
            (target, 0)
        } else {
            let flags = r.byte()?;
            if flags > 3 { return Err(malformed!("malformed cast flags")); }
            let depth = r.u32()?;
            let source = r.heap_type(flags & 1 != 0, count)?;
            let target = r.heap_type(flags & 2 != 0, count)?;
            if !self.module.subtype(target, source) { return invalid("cast target type"); }
            // A failed nullable cast excludes null. The branch and the
            // fallthrough both widen the other operands to the label types.
            let Ref { heap, .. } = source else { unreachable!() };
            let remainder = Ref { nullable: flags == 1, heap };
            let (taken, fallthrough) = if op == 24 { (target, remainder) } else { (remainder, target) };
            let (dest, mut types) = self.branch(depth, 0)?;
            if !types.pop().is_some_and(|t| self.module.subtype(taken, t)) { return invalid("branch reference type"); }
            self.inputs(&[source])?;
            self.inputs(&types)?;
            self.outputs(&types);
            self.outputs(&[fallthrough]);
            let index = self.branches.len() as u32;
            self.branches.push(dest);
            (target, index)
        };
        let i = self.cast_types.len() as u32;
        self.cast_types.push(target);
        Ok(Instr::Cast(op, i, branch))
    }
    fn bulk(&mut self, r: &mut Reader<'_>) -> Result<()> {
        let op = r.u32()?;
        let (a, b) = match op {
            0..=7 => (0, 0),
            8 => (self.data(r)?, self.memory(r)?),
            9 => (self.data(r)?, 0),
            10 => (self.memory(r)?, self.memory(r)?),
            11 => (self.memory(r)?, 0),
            12 => {
                let (segment, elem) = self.element(r)?;
                let (table, dest) = self.table(r)?;
                if !self.module.subtype(elem, dest) { return invalid("table.init type"); }
                (segment, table)
            }
            13 => (self.element(r)?.0, 0),
            14 => {
                let (dst, dst_type) = self.table(r)?;
                let (src, src_type) = self.table(r)?;
                if !self.module.subtype(src_type, dst_type) { return invalid("table.copy type"); }
                (dst, src)
            }
            15..=17 => (self.table(r)?.0, 0),
            _ => return Err(malformed!("illegal opcode")),
        };
        let ins = Instr::Bulk(op as u8, a, b);
        let sig = crate::jit::helper_signature(self.module, ins).ok_or(malformed!("illegal opcode"))?;
        for &param in sig.params().iter().rev() {
            // table.grow and table.fill require the declared heap type and
            // nullability, which the helper's storage type erases.
            let ty = if param.is_ref() { self.module.table_refs[a as usize] } else { param.into() };
            self.pop(Some(ty))?;
        }
        if let Some(result) = sig.result { self.outputs(&[result.into()]); }
        self.code.push(ins);
        Ok(())
    }
    fn vector(&mut self, r: &mut Reader<'_>) -> Result<()> {
        let op = u16::try_from(r.u32()?).ok().and_then(simd::deterministic).ok_or(malformed!("illegal opcode"))?;
        let mut offset = 0;
        let mut lane = 0;
        let mut memory = None;
        let mut wide = false;
        if let Some(align) = simd::alignment(op) {
            let (mem, off) = self.memarg(r, align, false)?;
            wide = self.module.memories[mem as usize].addr == ValType::I64;
            if mem != 0 || wide || self.module.memory_is_shared(mem as usize) {
                memory = Some((mem, off));
            } else {
                self.uses_memory_zero = true;
                offset = off as u32;
            }
        }
        let (args, ret) = simd::signature_for(op, wide).ok_or(malformed!("illegal opcode"))?;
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
        for &t in args.iter().rev() { self.pop(Some(t.into()))?; }
        for &t in ret { self.outputs(&[t.into()]); }
        let form = if let Some(memarg) = memory {
            offset = self.mem_args.len() as u32;
            self.mem_args.push(memarg);
            if wide { SimdForm::Memory64 } else { SimdForm::MemoryAt }
        } else {
            match (op, args, ret) {
                (0, _, _) => SimdForm::Load,
                (_, [ValType::V128], [ValType::V128]) => SimdForm::UnaryVector,
                (_, [ValType::V128, ValType::V128], [ValType::V128]) => SimdForm::BinaryVector,
                _ => SimdForm::Other,
            }
        };
        let instr = if op == 12 { Instr::ConstV128Idx(offset) }
            else { Instr::SimdImm(SimdOp { opcode: op, lane, form }, offset) };
        self.code.push(instr); Ok(())
    }
}

/// The one-byte opcodes `Validator::instr` decodes, with `end`; any other byte is an illegal opcode.
pub(crate) fn is_opcode(op: u8) -> bool {
    matches!(op, 0x00..=0x05 | 0x08 | 0x0a..=0x15 | 0x1a..=0x1c | 0x1f..=0x26 | 0x28..=0xc4 | 0xd0..=0xd6 | 0xfb..=0xfe)
}

pub fn memory_type(op: u8) -> (ValType, u32) {
    use ValType::*;
    match op {
        0x28 | 0x36 => (I32, 2), 0x29 | 0x37 => (I64, 3), 0x2a | 0x38 => (F32, 2), 0x2b | 0x39 => (F64, 3),
        0x2c | 0x2d | 0x3a => (I32, 0), 0x2e | 0x2f | 0x3b => (I32, 1),
        0x30 | 0x31 | 0x3c => (I64, 0), 0x32 | 0x33 | 0x3d => (I64, 1), _ => (I64, 2),
    }
}
pub fn numeric_type(op: u8) -> (ValType, ValType, bool) {
    use ValType::*;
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

pub(crate) fn function(r: &mut Reader<'_>, module: &CompiledModule, ty: &Signature, limits: WasmLimits) -> Result<CompiledFunc> {
    // Fewer than 2^32 declared locals is a binary-format rule.
    let decls = r.vector(|r| Ok((r.u32()?, r.ty(module.types.len())?)))?;
    let declared = decls.iter().map(|&(n, _)| u64::from(n)).sum::<u64>();
    if declared > u64::from(u32::MAX) { return Err(malformed!("too many locals")); }
    let count = ty.params.len().checked_add(declared as usize).ok_or(limit!("local count"))?;
    if count > limits.max_locals_per_function || count > limits.max_value_stack { return Err(limit!("local count")); }
    let mut locals = Vec::new();
    locals.try_reserve_exact(count).map_err(|_| limit!("local count"))?;
    locals.extend_from_slice(&ty.params);
    for (n, t) in decls { locals.resize(locals.len() + n as usize, t); }
    let mut initialized = Vec::new();
    initialized.try_reserve_exact(count).map_err(|_| limit!("local count"))?;
    initialized.extend(locals.iter().enumerate().map(|(i, t)| i < ty.params.len() || t.defaultable()));
    let root = Control { kind: 0, init_height: 0, start: 0, height: 0, params: vec![], results: ty.results.clone(),
        unreachable: false, otherwise: None, branches: vec![] };
    let mut v = Validator { module, locals, initialized, assignments: vec![], controls: vec![root], code: vec![], stack: vec![], limit: limits.max_value_stack, saw_ref: false, saw_vector: false,
        uses_memory_zero: false, consts_u64: vec![], consts_v128: vec![], branches: vec![], cast_types: vec![], handlers: vec![], br_tables: vec![], mem_args: vec![] };
    // A body is length-prefixed with a u32; each emitted instruction consumes an opcode.
    let mut max_operands = 0;
    while !v.controls.is_empty() {
        let op = r.byte()?;
        v.code.try_reserve(1).map_err(|_| limit!("function size"))?;
        v.instr(r, op)?;
        max_operands = max_operands.max(v.stack.len());
        if v.stack.len() > v.limit - v.locals.len() { return Err(limit!("value stack")); }
    }
    let has_ref_locals = v.locals.iter().any(|t| t.is_ref());
    let has_v128_locals = v.locals.contains(&V128);
    let uses_vectors = has_v128_locals || v.saw_vector;
    Ok(CompiledFunc {
        ty: ty.storage.clone(), non_param_locals: u32::try_from(v.locals.len() - ty.params.len())
            .map_err(|_| malformed!("too many locals"))?,
        has_ref_locals, has_v128_locals, uses_vectors, uses_tagged: uses_vectors || has_ref_locals || v.saw_ref,
        local_types: v.locals.into_iter().map(|t| t.storage(&module.types)).collect(),
        word_result: matches!(ty.results.as_slice(), [I32 | I64 | F32 | F64]),
        can_call: v.code.iter().any(|op| matches!(op, Instr::Call(_) | Instr::Indirect(..) | Instr::TailCall(_) | Instr::TailIndirect(..) | Instr::CallRef(_) | Instr::TailCallRef(_))),
        uses_memory_zero: v.uses_memory_zero, max_operands, code: v.code.into_boxed_slice(), consts_u64: v.consts_u64.into_boxed_slice(),
        consts_v128: v.consts_v128.into_boxed_slice(), branches: v.branches.into_boxed_slice(),
        cast_types: v.cast_types.into_boxed_slice(), handlers: v.handlers.into_boxed_slice(),
        br_tables: v.br_tables.into_boxed_slice(), mem_args: v.mem_args.into_boxed_slice(),
    })
}
