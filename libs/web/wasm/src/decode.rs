use crate::ir::*;
use crate::{invalid, validate, Result, Val, ValType, WasmError, WasmLimits};
use std::collections::HashSet;
use std::sync::Arc;

pub(crate) struct Reader<'a>(pub &'a [u8]);
impl<'a> Reader<'a> {
    pub fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let (head, rest) = self.0.split_at_checked(n).ok_or(malformed!("unexpected end"))?;
        self.0 = rest;
        Ok(head)
    }
    pub fn byte(&mut self) -> Result<u8> { Ok(self.take(1)?[0]) }
    pub fn array<const N: usize>(&mut self) -> Result<[u8; N]> { Ok(self.take(N)?.try_into().unwrap()) }
    fn leb(&mut self, bits: u32, signed: bool) -> Result<u64> {
        let mut out = 0u64;
        for shift in (0..bits).step_by(7) {
            let b = self.byte()?;
            let payload = b & 127;
            let used = (bits - shift).min(7);
            let negative = signed && payload & (1 << (used - 1)) != 0;
            let mask = 127u8 << used & 127;
            if payload & mask != if negative { mask } else { 0 } { return Err(malformed!("integer too large")); }
            out |= u64::from(payload) << shift;
            if b & 128 == 0 {
                if negative && shift + used < 64 { out |= u64::MAX << (shift + used); }
                return Ok(out);
            }
        }
        Err(malformed!("integer representation too long"))
    }
    pub fn u32(&mut self) -> Result<u32> { Ok(self.leb(32, false)? as u32) }
    pub fn u64(&mut self) -> Result<u64> { self.leb(64, false) }
    pub fn signed(&mut self, bits: u32) -> Result<i64> { Ok(self.leb(bits, true)? as i64) }
    fn slice(&mut self) -> Result<&'a [u8]> { let n = self.u32()?; self.take(n as usize) }
    fn name(&mut self) -> Result<String> {
        std::str::from_utf8(self.slice()?).map(str::to_owned).map_err(|_| malformed!("malformed UTF-8 encoding"))
    }
    pub fn ty(&mut self) -> Result<ValType> { value_type(self.byte()?) }
    pub fn reference(&mut self) -> Result<ValType> {
        let t = self.ty()?;
        if !t.is_ref() { return Err(malformed!("malformed reference type")); }
        Ok(t)
    }
    pub fn vector<T>(&mut self, mut read: impl FnMut(&mut Self) -> Result<T>) -> Result<Vec<T>> {
        let n = self.count()?;
        (0..n).map(|_| read(self)).collect()
    }
    pub fn count(&mut self) -> Result<u32> {
        let count = self.u32()?;
        if count as usize > self.0.len() { return Err(malformed!("length out of bounds")); }
        Ok(count)
    }
    fn limits(&mut self, memory: bool) -> Result<Limits> {
        let flags = self.byte()?;
        if flags > 1 { return Err(malformed!("malformed limits flags")); }
        // Wasm 3 encodes both bounds as u64; validation keeps them in the 32-bit index range.
        let min = self.u64()?;
        let max = (flags == 1).then(|| self.u64()).transpose()?;
        let bound = if memory { 65536 } else { u64::from(u32::MAX) };
        if min > bound || max.is_some_and(|n| n > bound) { return invalid(if memory { "memory size" } else { "table size" }); }
        if max.is_some_and(|n| n < min) { return invalid("size minimum must not be greater than maximum"); }
        Ok(Limits { min: min as u32, max: max.map(|n| n as u32) })
    }
    fn table(&mut self) -> Result<TableType> {
        Ok(TableType { element: self.reference()?, limits: self.limits(false)? })
    }
    fn global(&mut self) -> Result<GlobalType> {
        let value = self.ty()?;
        let mutable = match self.byte()? { 0 => false, 1 => true, _ => return Err(malformed!("malformed mutability")) };
        Ok(GlobalType { value, mutable })
    }
    /// A constant expression: constants, `ref.null`, `ref.func`, `global.get` of an immutable global
    /// already defined, and the extended-const `add`, `sub` and `mul` on i32 and i64. Its operand
    /// stack is bounded like a function's; `types` never outgrows `items`, so one check bounds both.
    fn init(&mut self, m: &mut CompiledModule, expected: ValType, limits: WasmLimits) -> Result<Init> {
        let mut items = Vec::new();
        let mut types = Vec::new();
        loop {
            let op = self.byte()?;
            let (item, ty) = match op {
                0x0b => break,
                0x41 => (Init::Value(Val::I32(self.signed(32)? as i32)), ValType::I32),
                0x42 => (Init::Value(Val::I64(self.signed(64)?)), ValType::I64),
                0x43 => (Init::Value(Val::F32(f32::from_le_bytes(self.array()?))), ValType::F32),
                0x44 => (Init::Value(Val::F64(f64::from_le_bytes(self.array()?))), ValType::F64),
                0xfd if self.u32()? == 12 => (Init::Value(Val::V128(self.array()?)), ValType::V128),
                0xd0 => { let t = self.reference()?; (Init::Value(t.zero()), t) }
                0xd2 => {
                    let i = self.u32()?;
                    if i as usize >= m.funcs.len() { return invalid("unknown function"); }
                    m.declared.insert(i);
                    (Init::RefFunc(i), ValType::FuncRef)
                }
                0x23 => {
                    let i = self.u32()?;
                    let g = m.globals.get(i as usize).ok_or(WasmError::CompileError("unknown global"))?;
                    if g.mutable { return invalid("constant expression required"); }
                    (Init::Global(i), g.value)
                }
                0x6a..=0x6c | 0x7c..=0x7e => {
                    let t = if op < 0x70 { ValType::I32 } else { ValType::I64 };
                    if types.pop() != Some(t) || types.pop() != Some(t) { return invalid("type mismatch"); }
                    (Init::Op(op), t)
                }
                _ if validate::is_opcode(op) => return invalid("constant expression required"),
                _ => return Err(malformed!("illegal opcode")),
            };
            items.push(item);
            types.push(ty);
            if items.len() > limits.max_value_stack { return Err(limit!("constant expression size")); }
        }
        if types != [expected] { return invalid("type mismatch"); }
        if let [item] = items[..] { return Ok(item); }
        m.const_exprs.push(items.into_boxed_slice());
        Ok(Init::Expr(m.const_exprs.len() as u32 - 1))
    }
}

pub(crate) fn value_type(b: u8) -> Result<ValType> {
    use ValType::*;
    Ok(match b {
        0x7f => I32, 0x7e => I64, 0x7d => F32, 0x7c => F64, 0x7b => V128,
        0x70 => FuncRef, 0x6f => ExternRef, _ => return Err(malformed!("malformed value type")),
    })
}

pub(crate) fn module(bytes: &[u8], limits: WasmLimits) -> Result<CompiledModule> {
    if bytes.len() > limits.max_module_bytes { return Err(limit!("module byte limit")); }
    let mut r = Reader(bytes);
    if r.take(4)? != b"\0asm" { return Err(malformed!("magic header not detected")); }
    if r.take(4)? != b"\x01\0\0\0" { return Err(malformed!("unknown binary version")); }
    let mut m = CompiledModule::default();
    let mut previous = 0;
    while !r.0.is_empty() {
        let section = r.byte()?;
        let mut s = Reader(r.slice()?);
        let order = match section { 0..=9 => section, 12 => 10, 10 | 11 => section + 1, _ => return Err(malformed!("malformed section id")) };
        if order != 0 {
            if order <= previous { return Err(malformed!("unexpected content after last section")); }
            previous = order;
        }
        match section {
            0 => { let name = s.name()?; m.customs.push((name, s.take(s.0.len())?.to_vec())); }
            1 => m.types = s.vector(|s| {
                if s.byte()? != 0x60 { return Err(malformed!("malformed function type")); }
                Ok(Arc::new(FuncType { params: s.vector(Reader::ty)?, results: s.vector(Reader::ty)? }))
            })?,
            2 => for _ in 0..s.count()? {
                let module = s.name()?;
                let name = s.name()?;
                let kind = s.byte()?;
                let ty = match kind {
                    0 => { let i = s.u32()?; declare_func(&mut m, i, limits)?; ExternType::Func(i) }
                    1 => { let t = s.table()?; m.tables.push(t); ExternType::Table(t) }
                    2 => { let t = s.limits(true)?; m.memories.push(t); ExternType::Memory(t) }
                    3 => { let t = s.global()?; m.globals.push(t); ExternType::Global(t) }
                    _ => return Err(malformed!("malformed import kind")),
                };
                m.imported[kind as usize] += 1;
                m.imports.push(Import { module, name, ty });
            },
            3 => for _ in 0..s.count()? { let i = s.u32()?; declare_func(&mut m, i, limits)?; },
            // A table with an initializer is 0x40 0x00, its table type, then a constant expression.
            4 => for _ in 0..s.count()? {
                let explicit = s.0.first() == Some(&0x40);
                if explicit && s.array::<2>()? != [0x40, 0] { return Err(malformed!("malformed table type")); }
                let t = s.table()?;
                let init = if explicit { s.init(&mut m, t.element, limits)? } else { Init::Value(t.element.zero()) };
                m.tables.push(t);
                m.table_inits.push(init);
            },
            5 => m.memories.extend(s.vector(|s| s.limits(true))?),
            6 => for _ in 0..s.count()? {
                let ty = s.global()?;
                let expr = s.init(&mut m, ty.value, limits)?;
                m.globals.push(ty);
                m.initializers.push(expr);
            },
            7 => {
                let mut names = HashSet::new();
                for _ in 0..s.count()? {
                    let name = s.name()?;
                    if !names.insert(name.clone()) { return invalid("duplicate export name"); }
                    let kind = s.byte()?;
                    let index = s.u32()?;
                    let count = match kind {
                        0 => { m.declared.insert(index); m.funcs.len() }, 1 => m.tables.len(),
                        2 => m.memories.len(), 3 => m.globals.len(), _ => return Err(malformed!("malformed export kind")),
                    };
                    if index as usize >= count { return invalid("unknown export"); }
                    m.exports.push(Export { name, kind, index });
                }
            }
            8 => {
                let i = s.u32()?;
                if !m.func_type(i).is_some_and(|t| t.params.is_empty() && t.results.is_empty()) {
                    return invalid("invalid start function");
                }
                m.start = Some(i);
            }
            9 => for _ in 0..s.count()? { read_element(&mut s, &mut m, limits)?; },
            12 => m.data_count = Some(s.u32()?),
            10 => {
                let count = s.count()? as usize;
                if count != m.funcs.len() - m.imported[0] {
                    return Err(malformed!("function and code section have inconsistent lengths"));
                }
                for i in 0..count {
                    let mut body = Reader(s.slice()?);
                    let ty = &m.types[m.funcs[m.imported[0] + i] as usize];
                    let code = validate::function(&mut body, &m, ty, limits)?;
                    if !body.0.is_empty() { return Err(malformed!("section size mismatch")); }
                    m.code.push(Arc::new(code));
                }
            }
            11 => for _ in 0..s.count()? {
                let mode = match s.u32()? {
                    0 => Mode::Active(0, s.init(&mut m, ValType::I32, limits)?), 1 => Mode::Passive,
                    2 => Mode::Active(s.u32()?, s.init(&mut m, ValType::I32, limits)?),
                    _ => return Err(malformed!("malformed data segment kind")),
                };
                if matches!(mode, Mode::Active(i, _) if i as usize >= m.memories.len()) { return invalid("unknown memory"); }
                m.data.push((mode, s.slice()?.to_vec()));
            },
            _ => unreachable!(),
        }
        if !s.0.is_empty() { return Err(malformed!("section size mismatch")); }
    }
    if m.code.len() != m.funcs.len() - m.imported[0] {
        return Err(malformed!("function and code section have inconsistent lengths"));
    }
    if m.data_count.is_some_and(|n| n as usize != m.data.len()) {
        return Err(malformed!("data count and data section have inconsistent lengths"));
    }
    if m.imported[0] == 0 && !m.code.iter().any(|f| f.code.iter().any(|op| matches!(op, Instr::Indirect(..) | Instr::TailIndirect(..)))) {
        m.closed_frame_slots = m.code.iter().map(|f| f.local_types.len() + f.max_operands).max();
        m.uses_tagged = m.code.iter().any(|f| f.uses_tagged);
        m.uses_vectors = m.code.iter().any(|f| f.uses_vectors);
    }
    Ok(m)
}

/// Declares a function of type `ty`; the type section precedes every declaration.
fn declare_func(m: &mut CompiledModule, ty: u32, limits: WasmLimits) -> Result<()> {
    if m.funcs.len() >= limits.max_funcs_per_module { return Err(limit!("function count")); }
    if ty as usize >= m.types.len() { return invalid("unknown type"); }
    m.funcs.push(ty);
    Ok(())
}

fn read_element(s: &mut Reader<'_>, m: &mut CompiledModule, limits: WasmLimits) -> Result<()> {
    let flag = s.u32()?;
    if flag > 7 { return Err(malformed!("malformed elements segment kind")); }
    let mode = match flag & 3 {
        0 => Mode::Active(0, s.init(m, ValType::I32, limits)?),
        1 => Mode::Passive,
        2 => Mode::Active(s.u32()?, s.init(m, ValType::I32, limits)?),
        _ => Mode::Declarative,
    };
    let ty = if flag & 3 == 0 { ValType::FuncRef } else if flag >= 4 { s.reference()? }
        else if s.byte()? == 0 { ValType::FuncRef } else { return Err(malformed!("malformed element kind")); };
    if let Mode::Active(i, _) = mode {
        let table = m.tables.get(i as usize).ok_or(WasmError::CompileError("unknown table"))?;
        if table.element != ty { return invalid("type mismatch"); }
    }
    let items = s.vector(|s| {
        if flag >= 4 { return s.init(m, ty, limits); }
        let i = s.u32()?;
        if i as usize >= m.funcs.len() { return invalid("unknown function"); }
        m.declared.insert(i);
        Ok(Init::RefFunc(i))
    })?;
    m.elements.push(Element { mode, ty, items });
    Ok(())
}
