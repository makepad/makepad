use crate::ir::*;
use crate::jit::{WasmJitBackend, WasmJitModule};
use crate::{ExternVal, FuncAddr, Result, TrapKind, Val, WasmError, WasmLimits, PAGE_SIZE};
use std::sync::Arc;

/// Stable store addresses. A host releases a slot once all wrappers and Wasm references are dead.
pub struct Slots<T> { slots: Vec<Option<T>>, free: Vec<usize> }
impl<T> Default for Slots<T> {
    fn default() -> Self { Self { slots: vec![], free: vec![] } }
}
impl<T> Slots<T> {
    pub(crate) fn len(&self) -> usize { self.slots.len() }
    pub(crate) fn values_mut(&mut self) -> impl Iterator<Item=&mut T> { self.slots.iter_mut().flatten() }
    fn next(&self) -> usize { self.free.last().copied().unwrap_or(self.slots.len()) }
    fn put(&mut self, value: T) -> usize {
        if let Some(i) = self.free.pop() { self.slots[i] = Some(value); i }
        else { self.slots.push(Some(value)); self.slots.len()-1 }
    }
    pub fn get(&self, i:usize) -> Option<&T> { self.slots.get(i)?.as_ref() }
    pub fn get_mut(&mut self, i:usize) -> Option<&mut T> { self.slots.get_mut(i)?.as_mut() }
    fn remove(&mut self,i:usize) -> Option<T> {
        let v = self.slots.get_mut(i)?.take()?; self.free.push(i); Some(v)
    }
    pub(crate) fn pair(&mut self, to:usize, from:usize) -> (&mut T,&T) {
        let (left,right) = self.slots.split_at_mut(to.max(from));
        let (a,b) = if from<to { (&mut right[0],&left[from]) } else { (&mut left[to],&right[0]) };
        (a.as_mut().unwrap(),b.as_ref().unwrap())
    }
}
impl<T> std::ops::Index<usize> for Slots<T> {
    type Output=T;
    fn index(&self, i:usize) -> &T { self.get(i).expect("live store address") }
}
impl<T> std::ops::IndexMut<usize> for Slots<T> {
    fn index_mut(&mut self, i:usize) -> &mut T { self.get_mut(i).expect("live store address") }
}

pub struct WasmMemory { pub bytes: Vec<u8>, pub grown: bool, pub limits: Limits }
pub struct WasmTable { pub elements: Vec<Val>, pub ty: TableType }
pub struct WasmGlobal { pub value: Val, pub ty: GlobalType }
/// Immutable after linking. Direct-call reachability and native function indices use these bindings.
pub struct WasmFunctionBindings {
    pub module: Arc<CompiledModule>,
    pub funcs: Vec<FuncAddr>,
}

pub struct WasmInstance {
    functions: WasmFunctionBindings,
    pub tables: Vec<usize>,
    pub memories: Vec<usize>,
    pub globals: Vec<usize>,
    pub(crate) jit_module: Option<Arc<dyn WasmJitModule>>,
    pub(crate) wasm_only_reachable: Box<[bool]>,
    pub(crate) data: Vec<Option<Vec<u8>>>,
    pub(crate) elements: Vec<Option<Vec<Val>>>,
}

impl std::ops::Deref for WasmInstance {
    type Target = WasmFunctionBindings;
    fn deref(&self) -> &Self::Target { &self.functions }
}

impl WasmInstance {
    pub fn export(&self, name: &str) -> Option<ExternVal> {
        self.module.exports.iter().find(|e| e.name == name).map(|e| self.external(e.kind, e.index))
    }
    pub fn external(&self, kind: u8, index: u32) -> ExternVal {
        let i = index as usize;
        match kind { 0 => ExternVal::Func(self.funcs[i]), 1 => ExternVal::Table(self.tables[i]),
            2 => ExternVal::Memory(self.memories[i]), _ => ExternVal::Global(self.globals[i]) }
    }
    pub fn element_references(&self) -> impl Iterator<Item=Val> + '_ {
        self.elements.iter().flatten().flatten().copied()
    }
    pub fn start(&self) -> Option<FuncAddr> { self.module.start.map(|i| self.funcs[i as usize]) }
    fn eval(&self, init: Init, globals: &Slots<WasmGlobal>) -> Val {
        match init {
            Init::Value(v) => v, Init::RefFunc(i) => Val::FuncRef(Some(self.funcs[i as usize])),
            Init::Global(i) => globals[self.globals[i as usize]].value,
            // The decoder checked operand types and that exactly one value remains.
            Init::Expr(i) => {
                let mut stack = Vec::new();
                for &item in self.module.const_exprs[i as usize].iter() {
                    let Init::Op(op) = item else { stack.push(self.eval(item, globals)); continue };
                    let (b, a) = (stack.pop().unwrap(), stack.pop().unwrap());
                    stack.push(match (a, b) {
                        (Val::I32(x), Val::I32(y)) => Val::I32(match op {
                            0x6a => x.wrapping_add(y), 0x6b => x.wrapping_sub(y), _ => x.wrapping_mul(y) }),
                        (Val::I64(x), Val::I64(y)) => Val::I64(match op {
                            0x7c => x.wrapping_add(y), 0x7d => x.wrapping_sub(y), _ => x.wrapping_mul(y) }),
                        _ => unreachable!(),
                    });
                }
                stack.pop().unwrap()
            }
            Init::Op(_) => unreachable!(),
        }
    }
    fn offset(&self, expr: Init, globals: &Slots<WasmGlobal>) -> usize {
        let Val::I32(n) = self.eval(expr, globals) else { unreachable!() }; n as u32 as usize
    }
}

pub(crate) enum Body { Host(u64), Wasm(usize, usize, Arc<CompiledFunc>) }
pub(crate) struct Function { pub ty: Arc<FuncType>, pub body: Body }

pub struct WasmStore {
    pub(crate) jit_backend: Option<Arc<dyn WasmJitBackend>>,
    pub(crate) has_host_funcs: bool,
    pub limits: WasmLimits,
    pub instances: Slots<WasmInstance>,
    pub memories: Slots<WasmMemory>,
    pub tables: Slots<WasmTable>,
    pub globals: Slots<WasmGlobal>,
    pub(crate) functions: Slots<Function>,
}
impl Default for WasmStore {
    fn default() -> Self { Self::new(WasmLimits::default()) }
}

fn compatible(actual: Limits, len: usize, required: Limits) -> bool {
    len >= required.min as usize && required.max.is_none_or(|m| actual.max.is_some_and(|n| n <= m))
}

fn allocate<T: Clone>(size: usize, value: T) -> Result<Vec<T>> {
    let mut vec = Vec::new();
    vec.try_reserve_exact(size).map_err(|_| WasmError::LinkError("allocation failed"))?;
    vec.resize(size, value); Ok(vec)
}

pub(crate) fn region(offset: usize, count: usize, len: usize, trap: TrapKind) -> Result<std::ops::Range<usize>> {
    let end = offset.checked_add(count).filter(|&n| n <= len).ok_or(trap)?;
    Ok(offset..end)
}

impl WasmStore {
    pub fn new(limits: WasmLimits) -> Self {
        Self { limits, jit_backend: None, has_host_funcs: false, instances: Default::default(), functions: Default::default(), memories: Default::default(), tables: Default::default(), globals: Default::default() }
    }
    pub fn add_host_func(&mut self, ty: FuncType, host: u64) -> FuncAddr {
        self.has_host_funcs = true;
        self.functions.put(Function { ty: Arc::new(ty), body: Body::Host(host) })
    }
    pub fn signature(&self, addr: FuncAddr) -> Option<&FuncType> { self.functions.get(addr).map(|f| f.ty.as_ref()) }
    pub fn owner(&self, addr: FuncAddr) -> Option<usize> {
        match &self.functions.get(addr)?.body { Body::Wasm(owner, _, _) => Some(*owner), Body::Host(_) => None }
    }
    pub fn host_id(&self, addr: FuncAddr) -> Option<u64> {
        match self.functions.get(addr)?.body { Body::Host(id) => Some(id), _ => None }
    }
    pub fn new_memory(&mut self, limits: Limits) -> Result<usize> {
        if limits.min > self.limits.max_memory_pages.min(65536) || limits.max.is_some_and(|m| m < limits.min || m > 65536) {
            return Err(WasmError::LinkError("memory limit"));
        }
        let size = (limits.min as usize).checked_mul(PAGE_SIZE).ok_or(WasmError::LinkError("memory size"))?;
        Ok(self.memories.put(WasmMemory { bytes: allocate(size, 0)?, grown: false, limits }))
    }
    pub fn new_table(&mut self, ty: TableType, init: Val) -> Result<usize> {
        if !ty.element.is_ref() || init.ty() != ty.element || ty.limits.min > self.limits.max_table_elements
            || ty.limits.max.is_some_and(|n| n < ty.limits.min) { return Err(WasmError::LinkError("invalid table")); }
        Ok(self.tables.put(WasmTable { elements: allocate(ty.limits.min as usize, init)?, ty }))
    }
    pub fn new_global(&mut self, ty: GlobalType, value: Val) -> Result<usize> {
        if value.ty() != ty.value { return Err(WasmError::LinkError("invalid global")); }
        Ok(self.globals.put(WasmGlobal { value, ty }))
    }
    /// Called with the bytes in the store. A failed grow preserves the previous allocation and views.
    pub fn grow_memory(&mut self, addr: usize, delta: u32, allow: impl FnOnce(usize) -> bool) -> Option<u32> {
        let mem = self.memories.get_mut(addr)?;
        let old = (mem.bytes.len() / PAGE_SIZE) as u32;
        let new = old.checked_add(delta)?;
        if new > self.limits.max_memory_pages.min(mem.limits.max.unwrap_or(65536)) { return None; }
        let size = (new as usize).checked_mul(PAGE_SIZE)?;
        let extra = size.checked_sub(mem.bytes.len())?;
        if !allow(extra) { return None; }
        mem.bytes.try_reserve_exact(extra).ok()?; mem.bytes.resize(size, 0);
        mem.grown = true; Some(old)
    }
    pub fn grow_table(&mut self, addr: usize, delta: u32, init: Val) -> Option<u32> {
        let t = self.tables.get_mut(addr)?;
        let old = t.elements.len() as u32;
        let new = old.checked_add(delta)?;
        if init.ty() != t.ty.element || new > self.limits.max_table_elements.min(t.ty.limits.max.unwrap_or(u32::MAX)) { return None; }
        t.elements.try_reserve_exact(delta as usize).ok()?; t.elements.resize(new as usize, init); Some(old)
    }
    /// Links and initializes the instance. Its start function is returned by WasmInstance::start
    /// so the caller can run it on the ordinary metered interpreter, including import callouts.
    pub fn instantiate(&mut self, module: Arc<CompiledModule>, imports: &[ExternVal]) -> Result<usize> {
        let id = self.link(module, imports)?;
        self.initialize(id)?;
        Ok(id)
    }
    pub fn link(&mut self, module: Arc<CompiledModule>, imports: &[ExternVal]) -> Result<usize> {
        let m = &module;
        if imports.len() != m.imports.len() { return Err(WasmError::LinkError("import count")); }
        let mut inst = WasmInstance { functions: WasmFunctionBindings { module: module.clone(), funcs: vec![] }, tables: vec![],
            memories: vec![], globals: vec![], jit_module: None, wasm_only_reachable: Box::default(), data: vec![], elements: vec![] };
        for (def, &val) in m.imports.iter().zip(imports) {
            match (def.ty, val) {
                (ExternType::Func(i), ExternVal::Func(a)) if self.signature(a) == m.signature(i) => inst.functions.funcs.push(a),
                (ExternType::Memory(t), ExternVal::Memory(a)) if self.memories.get(a)
                    .is_some_and(|v| compatible(v.limits, v.bytes.len() / PAGE_SIZE, t)) => inst.memories.push(a),
                (ExternType::Table(t), ExternVal::Table(a)) if self.tables.get(a)
                    .is_some_and(|v| v.ty.element == t.element && compatible(v.ty.limits, v.elements.len(), t.limits)) => inst.tables.push(a),
                (ExternType::Global(t), ExternVal::Global(a)) if self.globals.get(a).is_some_and(|g| g.ty == t) => inst.globals.push(a),
                _ => return Err(WasmError::LinkError("incompatible import")),
            }
        }
        let id = self.instances.next();
        // Allocate definitions transactionally. No imported state changes until all definitions exist.
        let defined = (|| {
            for (defined_idx, (&ty, code)) in m.funcs[m.imported[0]..].iter().zip(&m.code).enumerate() {
                inst.functions.funcs.push(self.functions.put(Function { ty: m.types[ty as usize].clone(), body: Body::Wasm(id, defined_idx, code.clone()) }));
            }
            for (&t, &init) in m.tables[m.imported[1]..].iter().zip(&m.table_inits) {
                let value = inst.eval(init, &self.globals);
                inst.tables.push(self.new_table(t, value)?);
            }
            for &t in &m.memories[m.imported[2]..] { inst.memories.push(self.new_memory(t)?); }
            for (&ty, &init) in m.globals[m.imported[3]..].iter().zip(&m.initializers) {
                inst.globals.push(self.new_global(ty, inst.eval(init, &self.globals))?);
            }
            Ok(())
        })();
        if let Err(e) = defined {
            for &i in &inst.funcs[m.imported[0]..] { self.functions.remove(i); }
            for &i in &inst.tables[m.imported[1]..] { self.tables.remove(i); }
            for &i in &inst.memories[m.imported[2]..] { self.memories.remove(i); }
            for &i in &inst.globals[m.imported[3]..] { self.globals.remove(i); }
            return Err(e);
        }
        inst.elements = m.elements.iter().map(|e| Some(e.items.iter().map(|&v| inst.eval(v,&self.globals)).collect())).collect();
        inst.data = m.data.iter().map(|_| Some(Vec::new())).collect();
        if self.jit_backend.is_some() {
            inst.wasm_only_reachable = self.wasm_only_reachability(id, &inst, None);
        }
        inst.jit_module = self.jit_backend.as_ref().map(|backend| backend.compile_module(m));
        Ok(self.instances.put(inst))
    }
    pub fn initialize(&mut self, id:usize) -> Result<()> {
        let inst = &mut self.instances[id];
        let m = inst.module.clone();
        for (i,e) in m.elements.iter().enumerate() {
            match e.mode {
                Mode::Active(t, expr) => {
                    let off = inst.offset(expr, &self.globals);
                    let dest = &mut self.tables[inst.tables[t as usize]].elements;
                    let vals = inst.elements[i].as_deref().unwrap_or(&[]);
                    let range = region(off, vals.len(), dest.len(), TrapKind::TableOutOfBounds)?;
                    dest[range].copy_from_slice(vals); inst.elements[i]=None;
                }
                Mode::Declarative => inst.elements[i]=None,
                Mode::Passive => {},
            }
        }
        for (seg, (mode, bytes)) in m.data.iter().enumerate() {
            match *mode {
                Mode::Active(i, expr) => {
                    let off = inst.offset(expr, &self.globals);
                    let dest = &mut self.memories[inst.memories[i as usize]].bytes;
                    let range = region(off, bytes.len(), dest.len(), TrapKind::MemoryOutOfBounds)?;
                    dest[range].copy_from_slice(bytes); inst.data[seg]=None;
                }
                _ => inst.data[seg]=Some(bytes.clone()),
            }
        }
        Ok(())
    }
    pub fn release_instance(&mut self,id:usize) {
        if let Some(inst)=self.instances.remove(id) {
            for &f in &inst.funcs[inst.module.imported[0]..] { self.functions.remove(f); }
        }
    }
    pub fn release_external(&mut self,val:ExternVal) {
        match val {
            ExternVal::Func(f) => if self.host_id(f).is_some() {self.functions.remove(f);},
            ExternVal::Table(t) => { self.tables.remove(t); }
            ExternVal::Memory(m) => { self.memories.remove(m); }
            ExternVal::Global(g) => { self.globals.remove(g); }
        }
    }
}
