use crate::ir::*;
use crate::{invalid, validate, Result, Val, ValType, WasmError, WasmLimits};
use std::collections::HashSet;
use std::sync::Arc;

pub(crate) struct Reader<'a>(pub &'a [u8]);
impl<'a> Reader<'a> {
    pub fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let (head, rest) = self.0.split_at_checked(n).ok_or(WasmError::CompileError("unexpected end"))?;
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
            if payload & mask != if negative { mask } else { 0 } { return invalid("LEB128 overflow"); }
            out |= u64::from(payload) << shift;
            if b & 128 == 0 {
                if negative && shift + used < 64 { out |= u64::MAX << (shift + used); }
                return Ok(out);
            }
        }
        invalid("unterminated LEB128")
    }
    pub fn u32(&mut self) -> Result<u32> { Ok(self.leb(32, false)? as u32) }
    pub fn signed(&mut self, bits: u32) -> Result<i64> { Ok(self.leb(bits, true)? as i64) }
    fn slice(&mut self) -> Result<&'a [u8]> { let n = self.u32()?; self.take(n as usize) }
    fn name(&mut self) -> Result<String> {
        std::str::from_utf8(self.slice()?).map(str::to_owned).map_err(|_| WasmError::CompileError("invalid name"))
    }
    pub fn ty(&mut self) -> Result<ValType> { value_type(self.byte()?) }
    pub fn reference(&mut self) -> Result<ValType> {
        let t = self.ty()?;
        if !t.is_ref() { return invalid("reference type required"); }
        Ok(t)
    }
    pub fn vector<T>(&mut self, mut read: impl FnMut(&mut Self) -> Result<T>) -> Result<Vec<T>> {
        let n = self.count()?;
        (0..n).map(|_| read(self)).collect()
    }
    pub fn count(&mut self) -> Result<u32> {
        let count = self.u32()?;
        if count as usize > self.0.len() { return invalid("vector exceeds section"); }
        Ok(count)
    }
    fn limits(&mut self, memory: bool) -> Result<Limits> {
        let flags = self.byte()?;
        if flags > 1 { return invalid("unsupported limits flags"); }
        let min = self.u32()?;
        let max = (flags == 1).then(|| self.u32()).transpose()?;
        if max.is_some_and(|n| n < min) || memory && max.unwrap_or(min) > 65536 {
            return invalid("invalid limits");
        }
        Ok(Limits { min, max })
    }
    fn table(&mut self) -> Result<TableType> {
        Ok(TableType { element: self.reference()?, limits: self.limits(false)? })
    }
    fn global(&mut self) -> Result<GlobalType> {
        let value = self.ty()?;
        let mutable = match self.byte()? { 0 => false, 1 => true, _ => return invalid("invalid mutability") };
        Ok(GlobalType { value, mutable })
    }
    fn init(&mut self, m: &CompiledModule, expected: ValType) -> Result<Init> {
        let expr = match self.byte()? {
            0x41 => Init::Value(Val::I32(self.signed(32)? as i32)),
            0x42 => Init::Value(Val::I64(self.signed(64)?)),
            0x43 => Init::Value(Val::F32(f32::from_le_bytes(self.array()?))),
            0x44 => Init::Value(Val::F64(f64::from_le_bytes(self.array()?))),
            0xfd if self.u32()? == 12 => Init::Value(Val::V128(self.array()?)),
            0xd0 => Init::Value(self.reference()?.zero()),
            0xd2 => Init::RefFunc(self.u32()?),
            0x23 => Init::Global(self.u32()?),
            _ => return invalid("invalid constant expression"),
        };
        let ty = match expr {
            Init::Value(v) => v.ty(),
            Init::RefFunc(i) if (i as usize) < m.funcs.len() => ValType::FuncRef,
            Init::Global(i) if (i as usize) < m.imported[3] && !m.globals[i as usize].mutable => m.globals[i as usize].value,
            _ => return invalid("invalid constant index"),
        };
        if ty != expected || self.byte()? != 0x0b { return invalid("invalid constant type or terminator"); }
        Ok(expr)
    }
}

pub(crate) fn value_type(b: u8) -> Result<ValType> {
    use ValType::*;
    Ok(match b {
        0x7f => I32, 0x7e => I64, 0x7d => F32, 0x7c => F64, 0x7b => V128,
        0x70 => FuncRef, 0x6f => ExternRef, _ => return invalid("unknown value type"),
    })
}

pub(crate) fn module(bytes: &[u8], limits: WasmLimits) -> Result<CompiledModule> {
    if bytes.len() > limits.max_module_bytes { return invalid("module byte limit"); }
    let mut r = Reader(bytes);
    if r.take(8)? != b"\0asm\x01\0\0\0" { return invalid("bad WebAssembly header"); }
    let mut m = CompiledModule::default();
    let mut previous = 0;
    while !r.0.is_empty() {
        let section = r.byte()?;
        let mut s = Reader(r.slice()?);
        let order = match section { 0..=9 => section, 12 => 10, 10 | 11 => section + 1, _ => return invalid("unknown section") };
        if order != 0 {
            if order <= previous { return invalid("duplicate or misordered section"); }
            previous = order;
        }
        match section {
            0 => { let name = s.name()?; m.customs.push((name, s.take(s.0.len())?.to_vec())); }
            1 => m.types = s.vector(|s| {
                if s.byte()? != 0x60 { return invalid("function type required"); }
                Ok(Arc::new(FuncType { params: s.vector(Reader::ty)?, results: s.vector(Reader::ty)? }))
            })?,
            2 => for _ in 0..s.count()? {
                let module = s.name()?;
                let name = s.name()?;
                let kind = s.byte()?;
                let ty = match kind {
                    0 => { let i = s.u32()?; m.funcs.push(i); ExternType::Func(i) }
                    1 => { let t = s.table()?; m.tables.push(t); ExternType::Table(t) }
                    2 => { let t = s.limits(true)?; m.memories.push(t); ExternType::Memory(t) }
                    3 => { let t = s.global()?; m.globals.push(t); ExternType::Global(t) }
                    _ => return invalid("invalid import kind"),
                };
                m.imported[kind as usize] += 1;
                m.imports.push(Import { module, name, ty });
            },
            3 => m.funcs.extend(s.vector(Reader::u32)?),
            4 => m.tables.extend(s.vector(Reader::table)?),
            5 => m.memories.extend(s.vector(|s| s.limits(true))?),
            6 => for _ in 0..s.count()? {
                let ty = s.global()?;
                let expr = s.init(&m, ty.value)?;
                if let Init::RefFunc(idx) = expr { m.declared.insert(idx); }
                m.globals.push(ty);
                m.initializers.push(expr);
            },
            7 => {
                let mut names = HashSet::new();
                for _ in 0..s.count()? {
                    let name = s.name()?;
                    if !names.insert(name.clone()) { return invalid("duplicate export"); }
                    let kind = s.byte()?;
                    let index = s.u32()?;
                    let count = match kind {
                        0 => { m.declared.insert(index); m.funcs.len() }, 1 => m.tables.len(),
                        2 => m.memories.len(), 3 => m.globals.len(), _ => return invalid("invalid export kind"),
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
            9 => for _ in 0..s.count()? { read_element(&mut s, &mut m)?; },
            12 => m.data_count = Some(s.u32()?),
            10 => {
                let count = s.count()? as usize;
                if count != m.funcs.len() - m.imported[0] { return invalid("function body count"); }
                for i in 0..count {
                    let mut body = Reader(s.slice()?);
                    let ty = &m.types[m.funcs[m.imported[0] + i] as usize];
                    let code = validate::function(&mut body, &m, ty, limits)?;
                    if !body.0.is_empty() { return invalid("bytes after function end"); }
                    m.code.push(Arc::new(code));
                }
            }
            11 => for _ in 0..s.count()? {
                let mode = match s.u32()? {
                    0 => Mode::Active(0, s.init(&m, ValType::I32)?), 1 => Mode::Passive,
                    2 => Mode::Active(s.u32()?, s.init(&m, ValType::I32)?), _ => return invalid("data mode"),
                };
                if matches!(mode, Mode::Active(i, _) if i as usize >= m.memories.len()) { return invalid("unknown memory"); }
                m.data.push((mode, s.slice()?.to_vec()));
            },
            _ => unreachable!(),
        }
        if !s.0.is_empty() { return invalid("section size mismatch"); }
        if matches!(section, 2 | 3) && (m.funcs.len() > limits.max_funcs_per_module ||
            m.funcs.iter().any(|&i| i as usize >= m.types.len())) { return invalid("invalid function declarations"); }
        if m.memories.len() > 1 { return invalid("multiple memories"); }
    }
    if m.code.len() != m.funcs.len() - m.imported[0] || m.data_count.is_some_and(|n| n as usize != m.data.len()) {
        return invalid("section count mismatch");
    }
    if m.imported[0] == 0 && !m.code.iter().any(|f| f.code.iter().any(|op| matches!(op, Instr::Indirect(..)))) {
        m.closed_frame_slots = m.code.iter().map(|f| f.local_types.len() + f.max_operands).max();
        m.uses_tagged = m.code.iter().any(|f| f.uses_tagged);
        m.uses_vectors = m.code.iter().any(|f| f.uses_vectors);
    }
    Ok(m)
}

fn read_element(s: &mut Reader<'_>, m: &mut CompiledModule) -> Result<()> {
    let flag = s.u32()?;
    if flag > 7 { return invalid("element flags"); }
    let mode = match flag & 3 {
        0 => Mode::Active(0, s.init(m, ValType::I32)?),
        1 => Mode::Passive,
        2 => Mode::Active(s.u32()?, s.init(m, ValType::I32)?),
        _ => Mode::Declarative,
    };
    let ty = if flag & 3 == 0 { ValType::FuncRef } else if flag >= 4 { s.reference()? }
        else if s.byte()? == 0 { ValType::FuncRef } else { return invalid("invalid element kind"); };
    if let Mode::Active(i, _) = mode {
        if m.tables.get(i as usize).map(|t| t.element) != Some(ty) { return invalid("invalid element table"); }
    }
    let items = s.vector(|s| {
        let expr = if flag >= 4 { s.init(m, ty)? } else { Init::RefFunc(s.u32()?) };
        if let Init::RefFunc(i) = expr {
            if i as usize >= m.funcs.len() { return invalid("unknown element function"); }
            m.declared.insert(i);
        }
        Ok(expr)
    })?;
    m.elements.push(Element { mode, ty, items });
    Ok(())
}
