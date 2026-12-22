use crate::ir::*;
use crate::types::{Composite, Field, Heap, Signature, Type};
use crate::{invalid, validate, Result, Val, ValType, WasmError, WasmLimits};
use std::collections::HashSet;
use std::sync::Arc;

pub(crate) struct Reader<'a>(pub &'a [u8]);
impl<'a> Reader<'a> {
    #[inline(always)]
    #[cfg_attr(relax, relax::no_panic, relax::no_alloc)]
    #[cfg_attr(relax, relax::ensures(Ok(s) => s.len() == n))]
    pub fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let (head, rest) = self.0.split_at_checked(n).ok_or(malformed!("unexpected end"))?;
        self.0 = rest;
        Ok(head)
    }
    #[cfg_attr(relax, relax::no_panic, relax::no_alloc)]
    pub fn byte(&mut self) -> Result<u8> { Ok(self.take(1)?[0]) }
    #[cfg_attr(relax, relax::no_panic, relax::no_alloc)]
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
        let name = std::str::from_utf8(self.slice()?).map_err(|_| malformed!("malformed UTF-8 encoding"))?;
        let mut out = String::new();
        out.try_reserve_exact(name.len()).map_err(|_| limit!("name size"))?;
        out.push_str(name);
        Ok(out)
    }
    pub fn ty(&mut self, count: usize) -> Result<Type> {
        match self.byte()? {
            b @ (0x63 | 0x64) => self.heap_type(b == 0x63, count),
            b => value_type(b),
        }
    }
    pub fn heap_type(&mut self, nullable: bool, count: usize) -> Result<Type> {
        let heap = match self.signed(33)? {
            i if i >= 0 => {
                if i as usize >= count { return invalid("unknown type"); }
                Heap::Index(i as u32)
            }
            n if n >= -64 => abstract_heap((n + 128) as u8)?,
            _ => return Err(malformed!("malformed heap type")),
        };
        Ok(Type::Ref { nullable, heap })
    }
    fn reference(&mut self, count: usize) -> Result<Type> {
        let t = self.ty(count)?;
        if !t.is_ref() { return Err(malformed!("malformed reference type")); }
        Ok(t)
    }
    fn mutable(&mut self) -> Result<bool> {
        match self.byte()? { 0 => Ok(false), 1 => Ok(true), _ => Err(malformed!("malformed mutability")) }
    }
    fn field(&mut self, count: usize) -> Result<Field> {
        let (ty, packed) = match self.0.first() {
            Some(0x78 | 0x77) => (Type::I32, Some(if self.byte()? == 0x78 { 8 } else { 16 })),
            _ => (self.ty(count)?, None),
        };
        Ok(Field { ty, packed, mutable: self.mutable()? })
    }
    fn signatures(&mut self) -> Result<Arc<[Signature]>> {
        let mut types = Vec::<Signature>::new();
        let empty = Arc::new(FuncType::default());
        for _ in 0..self.count()? {
            let count = if self.0.first() == Some(&0x4e) { self.byte()?; self.count()? } else { 1 };
            let start = types.len() as u32;
            let end = start.checked_add(count).ok_or(limit!("type count"))?;
            types.try_reserve(count as usize).map_err(|_| limit!("type count"))?;
            for idx in start..end {
                let mut form = self.byte()?;
                let is_final = form != 0x50;
                let mut parent = None;
                let mut depth = 0;
                if matches!(form, 0x4f | 0x50) {
                    match self.count()? {
                        0 => {}
                        1 => {
                            let i = self.u32()?;
                            if i >= end { return invalid("unknown type"); }
                            if i >= idx { return invalid("forward use of type"); }
                            parent = Some(i);
                            depth = types[i as usize].depth + 1;
                        }
                        _ => return invalid("multiple supertypes"),
                    }
                    form = self.byte()?;
                }
                let (kind, params, results) = match form {
                    0x60 => (Composite::Func, self.vector(|s| s.ty(end as usize))?, self.vector(|s| s.ty(end as usize))?),
                    0x5f => (Composite::Struct(self.vector(|s| s.field(end as usize))?), vec![], vec![]),
                    0x5e => (Composite::Array(self.field(end as usize)?), vec![], vec![]),
                    _ => return Err(malformed!("malformed composite type")),
                };
                types.push(Signature { kind, params, results, storage: empty.clone(), group: start..end,
                    is_final, parent, depth });
            }
            // Both storage classes and variance checks can depend on later
            // members of the group, including their declared supertypes.
            for i in start as usize..end as usize {
                let sig = &types[i];
                if let Some(parent) = sig.parent {
                    if !sig.extends(&types[parent as usize], &types) { return invalid("invalid sub type"); }
                }
                if !sig.params.is_empty() || !sig.results.is_empty() {
                    types[i].storage = Arc::new(FuncType {
                        params: sig.params.iter().map(|t| t.storage(&types)).collect(),
                        results: sig.results.iter().map(|t| t.storage(&types)).collect(),
                    });
                }
            }
        }
        Ok(types.into())
    }
    pub fn vector<T>(&mut self, mut read: impl FnMut(&mut Self) -> Result<T>) -> Result<Vec<T>> {
        let n = self.count()?;
        let mut values = Vec::new();
        values.try_reserve_exact(n as usize).map_err(|_| limit!("vector size"))?;
        for _ in 0..n { values.push(read(self)?); }
        Ok(values)
    }
    pub fn count(&mut self) -> Result<u32> {
        let count = self.u32()?;
        if count as usize > self.0.len() { return Err(malformed!("length out of bounds")); }
        Ok(count)
    }
    fn limits(&mut self, memory: bool) -> Result<(AddressLimits, bool)> {
        let flags = self.byte()?;
        let shared = flags & 2 != 0;
        if flags & !7 != 0 || shared && !memory { return Err(malformed!("malformed limits flags")); }
        let addr = if flags & 4 == 0 { ValType::I32 } else { ValType::I64 };
        let min = self.u64()?;
        let max = (flags & 1 != 0).then(|| self.u64()).transpose()?;
        let limits = AddressLimits { addr, min, max };
        limits.validate(memory)?;
        if shared && max.is_none() { return invalid("shared memory requires a maximum"); }
        Ok((limits, shared))
    }
    fn memory(&mut self, m: &mut CompiledModule) -> Result<AddressLimits> {
        let (limits, shared) = self.limits(true)?;
        if shared {
            m.declared.try_reserve(1).map_err(|_| limit!("memory count"))?;
            m.declared.insert(CompiledModule::shared_declaration(m.memories.len())?);
        }
        m.memories.push(limits);
        Ok(limits)
    }
    fn table(&mut self, m: &CompiledModule) -> Result<(TableType<AddressLimits>, Type)> {
        let ty = self.reference(m.types.len())?;
        Ok((TableType { element: ty.storage(&m.types), limits: self.limits(false)?.0 }, ty))
    }
    fn global(&mut self, m: &CompiledModule) -> Result<(GlobalType, Type)> {
        let value = self.ty(m.types.len())?;
        Ok((GlobalType { value: value.storage(&m.types), mutable: self.mutable()? }, value))
    }
    fn tag(&mut self, m: &mut CompiledModule) -> Result<()> {
        if self.byte()? != 0 { return Err(malformed!("malformed tag attribute")); }
        let ty = self.u32()?;
        let sig = m.function_type(ty)?;
        if !sig.results.is_empty() { return invalid("non-empty tag result type"); }
        m.tags.push(ty);
        Ok(())
    }
    /// Validate extended constant expressions using the same operand limit as
    /// function bodies. Each instruction produces one value at most.
    fn init(&mut self, m: &mut CompiledModule, expected: Type, limits: WasmLimits) -> Result<Init> {
        let mut items = Vec::new();
        let mut types = Vec::new();
        loop {
            let op = self.byte()?;
            let (item, ty) = match op {
                0x0b => break,
                0x41 => (Init::Value(Val::I32(self.signed(32)? as i32)), Type::I32),
                0x42 => (Init::Value(Val::I64(self.signed(64)?)), Type::I64),
                0x43 => (Init::Value(Val::F32(f32::from_le_bytes(self.array()?))), Type::F32),
                0x44 => (Init::Value(Val::F64(f64::from_le_bytes(self.array()?))), Type::F64),
                0xfd if self.u32()? == 12 => (Init::Value(Val::V128(self.array()?)), Type::V128),
                0xd0 => { let t = self.heap_type(true, m.types.len())?; (Init::Value(t.storage(&m.types).zero()), t) }
                0xd2 => {
                    let i = self.u32()?;
                    if i as usize >= m.funcs.len() { return invalid("unknown function"); }
                    m.declared.insert(i);
                    (Init::RefFunc(i), m.func_ref(i))
                }
                0x23 => {
                    let i = self.u32()?;
                    let g = m.globals.get(i as usize).ok_or(WasmError::CompileError("unknown global"))?;
                    if g.mutable { return invalid("constant expression required"); }
                    (Init::Global(i), m.global_values[i as usize])
                }
                0x6a..=0x6c | 0x7c..=0x7e => {
                    let t = if op < 0x70 { Type::I32 } else { Type::I64 };
                    if types.pop() != Some(t) || types.pop() != Some(t) { return invalid("type mismatch"); }
                    (Init::Op(op), t)
                }
                0xfb => {
                    let op = self.u32()?;
                    validate::gc_const(self, m, op, limits.max_value_stack, |expected| {
                        let actual = types.pop().ok_or(WasmError::CompileError("operand stack underflow"))?;
                        if !m.subtype(actual, expected) { return invalid("operand type mismatch"); }
                        Ok(actual)
                    })?
                }
                _ if validate::is_opcode(op) => return invalid("constant expression required"),
                _ => return Err(malformed!("illegal opcode")),
            };
            items.push(item);
            types.push(ty);
            if items.len() > limits.max_value_stack { return Err(limit!("constant expression size")); }
        }
        if types.len() != 1 || !m.subtype(types[0], expected) { return invalid("type mismatch"); }
        if let [item] = items[..] {
            if !matches!(item, Init::Gc(..)) { return Ok(item); }
        }
        m.const_exprs.push(items.into_boxed_slice());
        Ok(Init::Expr(m.const_exprs.len() as u32 - 1))
    }
}

fn abstract_heap(b: u8) -> Result<Heap> {
    Ok(match b {
        0x70 => Heap::Func, 0x6f => Heap::Extern, 0x73 => Heap::NoFunc, 0x72 => Heap::NoExtern,
        0x6e => Heap::Any, 0x6d => Heap::Eq, 0x6c => Heap::I31, 0x6b => Heap::Struct,
        0x6a => Heap::Array, 0x69 => Heap::Exn, 0x71 => Heap::None, 0x74 => Heap::NoExn,
        _ => return Err(malformed!("malformed heap type")),
    })
}

pub(crate) fn value_type(b: u8) -> Result<Type> {
    use Type::*;
    Ok(match b {
        0x7f => I32, 0x7e => I64, 0x7d => F32, 0x7c => F64, 0x7b => V128,
        _ => Ref { nullable: true, heap: abstract_heap(b)? },
    })
}

fn section_bytes(bytes: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    out.try_reserve_exact(bytes.len()).map_err(|_| limit!("section size"))?;
    out.extend_from_slice(bytes);
    Ok(out)
}

impl CompiledModule {
    // Declarations share a sparse index space. Functions count up, shared
    // memories count down. Never accept a memory declaration as ref.func.
    fn shared_declaration(index: usize) -> Result<u32> {
        u32::try_from(index).map(|i| !i).map_err(|_| limit!("memory count"))
    }
    pub fn memory_is_shared(&self, index: usize) -> bool {
        index < self.memories.len() && Self::shared_declaration(index).is_ok_and(|key| self.declared.contains(&key))
    }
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
        let order = match section {
            0..=5 => section, 13 => 6, 6..=9 => section + 1, 12 => 11, 10 | 11 => section + 2,
            _ => return Err(malformed!("malformed section id")),
        };
        if order != 0 {
            if order <= previous { return Err(malformed!("unexpected content after last section")); }
            previous = order;
        }
        match section {
            0 => { let name = s.name()?; m.customs.push((name, section_bytes(s.take(s.0.len())?)?)); }
            1 => m.types = s.signatures()?,
            2 => for _ in 0..s.count()? {
                let module = s.name()?;
                let name = s.name()?;
                let kind = s.byte()?;
                let ty = match kind {
                    0 => { let i = s.u32()?; declare_func(&mut m, i, limits)?; ExternType::Func(i) }
                    1 => { let (t, elem) = s.table(&m)?; m.table_refs.push(elem); m.tables.push(t); ExternType::Table(t) }
                    2 => ExternType::Memory(s.memory(&mut m)?),
                    3 => { let (t, value) = s.global(&m)?; m.global_values.push(value); m.globals.push(t); ExternType::Global(t) }
                    4 => { s.tag(&mut m)?; ExternType::Tag }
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
                let (t, elem) = s.table(&m)?;
                if !explicit && !elem.defaultable() { return invalid("table initializer required"); }
                m.table_refs.push(elem);
                let init = if explicit { s.init(&mut m, elem, limits)? } else { Init::Value(t.element.zero()) };
                m.tables.push(t);
                m.table_inits.push(init);
            },
            5 => {
                let count = s.count()?;
                m.memories.try_reserve_exact(count as usize).map_err(|_| limit!("memory count"))?;
                for _ in 0..count { s.memory(&mut m)?; }
            }
            13 => for _ in 0..s.count()? { s.tag(&mut m)?; },
            6 => for _ in 0..s.count()? {
                let (ty, value) = s.global(&m)?;
                let expr = s.init(&mut m, value, limits)?;
                m.global_values.push(value);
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
                        2 => m.memories.len(), 3 => m.globals.len(), 4 => m.tags.len(),
                        _ => return Err(malformed!("malformed export kind")),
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
                m.code.try_reserve_exact(count).map_err(|_| limit!("function count"))?;
                // Run-length encoded locals can be much larger than the wire
                // format. Apply the module budget to their expanded storage too.
                let mut local_bytes = limits.max_module_bytes;
                for i in 0..count {
                    let mut body = Reader(s.slice()?);
                    let ty = m.defined_signature(i);
                    let code = validate::function(&mut body, &m, ty, limits)?;
                    local_bytes = local_bytes.checked_sub(std::mem::size_of_val(&*code.local_types))
                        .ok_or(limit!("expanded locals"))?;
                    if !body.0.is_empty() { return Err(malformed!("section size mismatch")); }
                    m.code.push(Arc::new(code));
                }
            }
            11 => for _ in 0..s.count()? {
                let flag = s.u32()?;
                let mode = match flag {
                    0 | 2 => {
                        let mem = if flag == 0 { 0 } else { s.u32()? };
                        let addr = m.memories.get(mem as usize).ok_or(WasmError::CompileError("unknown memory"))?.addr;
                        Mode::Active(mem, s.init(&mut m, addr.into(), limits)?)
                    }
                    1 => Mode::Passive,
                    _ => return Err(malformed!("malformed data segment kind")),
                };
                m.data.push((mode, section_bytes(s.slice()?)?));
            },
            _ => unreachable!(),
        }
        if m.funcs.len() as u64 + m.memories.len() as u64 > u64::from(u32::MAX) + 1 {
            return Err(limit!("declaration count"));
        }
        if !s.0.is_empty() { return Err(malformed!("section size mismatch")); }
    }
    if m.code.len() != m.funcs.len() - m.imported[0] {
        return Err(malformed!("function and code section have inconsistent lengths"));
    }
    if m.data_count.is_some_and(|n| n as usize != m.data.len()) {
        return Err(malformed!("data count and data section have inconsistent lengths"));
    }
    Ok(m)
}

/// Declares a function of type `ty`; the type section precedes every declaration.
fn declare_func(m: &mut CompiledModule, ty: u32, limits: WasmLimits) -> Result<()> {
    if m.funcs.len() >= limits.max_funcs_per_module { return Err(limit!("function count")); }
    m.function_type(ty)?;
    m.funcs.try_reserve(1).map_err(|_| limit!("function count"))?;
    m.funcs.push(ty);
    Ok(())
}

fn read_element(s: &mut Reader<'_>, m: &mut CompiledModule, limits: WasmLimits) -> Result<()> {
    let flag = s.u32()?;
    if flag > 7 { return Err(malformed!("malformed elements segment kind")); }
    let mode = match flag & 3 {
        0 | 2 => {
            let table = if flag & 3 == 0 { 0 } else { s.u32()? };
            let addr = m.tables.get(table as usize).ok_or(WasmError::CompileError("unknown table"))?.limits.addr;
            Mode::Active(table, s.init(m, addr.into(), limits)?)
        }
        1 => Mode::Passive,
        _ => Mode::Declarative,
    };
    let ty = if flag < 4 {
        if flag != 0 && s.byte()? != 0 { return Err(malformed!("malformed element kind")); }
        Type::Ref { nullable: false, heap: Heap::Func }
    } else if flag == 4 { Type::FUNCREF } else { s.reference(m.types.len())? };
    if let Mode::Active(i, _) = mode {
        if !m.subtype(ty, m.table_refs[i as usize]) { return invalid("type mismatch"); }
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
