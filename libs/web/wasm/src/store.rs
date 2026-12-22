use crate::ir::*;
use crate::threads::{SharedAllocator, SharedBlock, SharedMemory};
use std::sync::atomic::{AtomicUsize, Ordering};
use crate::exec::gc::GcHeap;
use crate::types::{equivalent, subtype_index, Composite, Heap, Signature, Type};
use crate::jit::{WasmJitBackend, WasmJitModule};
use crate::{ExternVal, FuncAddr, Result, TrapKind, Val, WasmError, WasmLimits, PAGE_SIZE};
use std::sync::Arc;

/// Stable store addresses. A host releases a slot once all wrappers and Wasm references are dead.
pub struct Slots<T> { slots: Vec<Option<T>>, free: Vec<usize> }
impl<T> Default for Slots<T> {
    fn default() -> Self { Self { slots: vec![], free: vec![] } }
}
impl<T> Slots<T> {
    // Read-only snapshots need only live entries, never the underlying free list.
    pub(super) fn active_len(&self) -> usize { self.slots.len() - self.free.len() }
    pub(super) fn values(&self) -> impl Iterator<Item=&T> { self.slots.iter().flatten() }
    pub(crate) fn values_mut(&mut self) -> impl Iterator<Item=&mut T> { self.slots.iter_mut().flatten() }
    fn next(&self) -> usize { self.free.last().copied().unwrap_or(self.slots.len()) }
    fn reserve(&mut self, count: usize) -> Result<()> {
        let fresh = count.saturating_sub(self.free.len());
        self.slots.try_reserve(fresh).map_err(|_| WasmError::LinkError("store capacity"))?;
        // Rolling a failed link back must be allocation-free.
        self.free.try_reserve(self.slots.len() + fresh - self.free.len()).map_err(|_| WasmError::LinkError("store capacity"))
    }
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

/// Only an embedder which supplies *all* live references may opt into in-call GC.
/// A linear memory exposed to that embedder stays there until successful growth.
pub trait ExecutionHost {
    fn allow_growth(&mut self, extra: usize) -> bool;
    fn buffer(&mut self, _addr: usize) -> Option<&mut Vec<u8>> { None }
    fn detach(&mut self, _addr: usize) -> Option<Vec<u8>> { None }
    fn collect(&mut self, _store: &mut WasmStore, _active: &crate::Invocation) {}
}

impl<F: FnMut(usize) -> bool> ExecutionHost for F {
    fn allow_growth(&mut self, extra: usize) -> bool { self(extra) }
}

/// OS mappings live in the optional native backend. A rejected grow must
/// leave both length and contents unchanged.
pub trait GuardedMemory: Send + Sync {
    fn bytes(&self) -> &[u8];
    fn bytes_mut(&mut self) -> &mut [u8];
    fn grow(&mut self, new_len: usize) -> bool;
}

type GuardAllocator = fn(usize) -> Option<Box<dyn GuardedMemory>>;

/// Contiguous memory owned exclusively by the store. A shared or external
/// memory has no private slice and must be accessed through its owner.
pub enum MemoryBytes {
    Heap(Vec<u8>),
    Guarded(Box<dyn GuardedMemory>),
}
impl std::ops::Deref for MemoryBytes {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        match self { Self::Heap(v) => v, Self::Guarded(g) => g.bytes() }
    }
}
impl std::ops::DerefMut for MemoryBytes {
    fn deref_mut(&mut self) -> &mut [u8] {
        match self { Self::Heap(v) => v, Self::Guarded(g) => g.bytes_mut() }
    }
}
impl std::fmt::Debug for MemoryBytes {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { self[..].fmt(out) }
}
impl PartialEq for MemoryBytes {
    fn eq(&self, other: &Self) -> bool { self[..] == other[..] }
}
impl MemoryBytes {
    fn new(size: usize, guards: Option<GuardAllocator>) -> Result<Self> {
        if let Some(f) = guards {
            let map = f(size).filter(|map| map.bytes().len() == size).ok_or(WasmError::LinkError("memory mapping"))?;
            Ok(Self::Guarded(map))
        } else {
            Ok(Self::Heap(allocate(size, 0)?))
        }
    }
    pub(crate) fn grow(&mut self, size: usize) -> bool {
        match self {
            Self::Guarded(g) => g.grow(size),
            Self::Heap(v) => {
                if size < v.len() || v.try_reserve_exact(size - v.len()).is_err() { return false; }
                v.resize(size, 0);
                true
            }
        }
    }
    pub fn capacity(&self) -> usize {
        match self { Self::Heap(v) => v.capacity(), Self::Guarded(g) => g.bytes().len() }
    }
}

pub struct WasmMemory {
    pub bytes: MemoryBytes,
    pub limits: AddressLimits,
    shared: Option<SharedMemory>,
    pub(crate) external_len: Option<usize>,
}
impl WasmMemory {
    pub fn byte_len(&self) -> usize {
        self.shared.as_ref().map_or_else(|| self.external_len.unwrap_or(self.bytes.len()), |m| m.len())
    }
    pub fn shared(&self) -> Option<&SharedMemory> { self.shared.as_ref() }
    pub fn is_guarded(&self) -> bool {
        self.shared.as_ref().map_or_else(|| matches!(self.bytes, MemoryBytes::Guarded(_)), |m| m.bytes.is_guarded())
    }
    pub fn ensure_guarded(&mut self, allocate: GuardAllocator) -> bool {
        if self.external_len.is_some() || self.shared.is_some() { return false; }
        if self.is_guarded() { return true; }
        let Some(mut map) = allocate(self.bytes.len()) else { return false; };
        let dst = map.bytes_mut();
        if dst.len() != self.bytes.len() { return false; }
        dst.copy_from_slice(&self.bytes);
        self.bytes = MemoryBytes::Guarded(map);
        true
    }

    pub(crate) fn data<'a>(&'a mut self, host: &'a mut impl ExecutionHost, addr: usize) -> Result<&'a mut [u8]> {
        match self.external_len {
            None if self.shared.is_none() => Ok(&mut self.bytes),
            None => Err(TrapKind::HostException.into()),
            Some(len) => host.buffer(addr).filter(|v| v.len() == len).map(Vec::as_mut_slice)
                .ok_or(TrapKind::HostException.into()),
        }
    }

    /// Host-backed shared memory may stage each range in a scratch buffer.
    /// Keep a bulk operation's temporary memory independent of its length.
    pub(crate) fn write_chunks(&mut self, host: &mut impl ExecutionHost, addr: usize, range: std::ops::Range<usize>,
        mut f: impl FnMut(usize, &mut [u8])) -> Result<()> {
        if self.shared.is_none() {
            return self.access(host, addr, range, |out| { f(0, out); Ok(()) });
        }
        let mut start = range.start;
        while start < range.end {
            let end = start.saturating_add(4096).min(range.end);
            self.access(host, addr, start..end, |out| { f(start - range.start, out); Ok(()) })?;
            start = end;
        }
        Ok(())
    }

    pub(crate) fn access<T>(&mut self, host: &mut impl ExecutionHost, addr: usize, range: std::ops::Range<usize>,
        f: impl FnOnce(&mut [u8]) -> Result<T>) -> Result<T> {
        if let Some(shared) = &self.shared {
            let mut action = Some(f);
            let mut out = Err(TrapKind::HostException.into());
            let len = range.len();
            if !shared.bytes.access(range, &mut |bytes| {
                if bytes.len() == len {
                    if let Some(f) = action.take() { out = f(bytes); }
                }
            }) { return Err(TrapKind::HostException.into()); }
            out
        } else {
            f(self.data(host, addr)?.get_mut(range).ok_or(TrapKind::MemoryOutOfBounds)?)
        }
    }
}
pub struct WasmTable {
    pub elements: Vec<Val>,
    pub ty: TableType<AddressLimits>,
    pub(crate) ref_type: Type,
    pub(crate) types: Arc<[Signature]>,
}
pub struct WasmGlobal {
    pub value: Val,
    pub ty: GlobalType,
    pub(crate) value_type: Type,
    types: Arc<[Signature]>,
}
/// Each definition creates a fresh identity, including on repeated instantiation.
#[derive(Debug)]
pub struct WasmTag {
    types: Arc<[Signature]>,
    ty: u32,
}
impl WasmTag {
    /// An embedder-defined tag has the same type as a standalone function with no results.
    pub fn new(params: Vec<crate::ValType>) -> Self {
        let signature = Signature {
            kind: Composite::Func, params: params.iter().copied().map(Type::from).collect(), results: vec![],
            storage: Arc::new(FuncType { params, results: vec![] }),
            group: 0..1, is_final: true, parent: None, depth: 0,
        };
        Self { types: Arc::new([signature]), ty: 0 }
    }
    pub fn params(&self) -> &[crate::ValType] { &self.types[self.ty as usize].storage.params }
}
/// Immutable after linking. Native function indices use these bindings.
pub struct WasmFunctionBindings {
    pub module: Arc<CompiledModule>,
    pub funcs: Vec<FuncAddr>,
}

pub struct WasmInstance {
    functions: WasmFunctionBindings,
    pub tables: Vec<usize>,
    pub memories: Vec<usize>,
    pub globals: Vec<usize>,
    pub(crate) tags: Vec<Arc<WasmTag>>,
    pub(crate) jit_module: Option<Arc<dyn WasmJitModule>>,
    // Segment contents are immutable and shared by every instance of the module.
    pub(crate) live_data: Vec<bool>,
    pub(crate) elements: Vec<Option<Vec<Val>>>,
}

impl std::ops::Deref for WasmInstance {
    type Target = WasmFunctionBindings;
    fn deref(&self) -> &Self::Target { &self.functions }
}

impl WasmInstance {
    pub fn export(&self, name: &str) -> Option<ExternVal> {
        self.module.exports.iter().find(|e| e.kind != 4 && e.name == name).map(|e| self.external(e.kind, e.index))
    }
    pub fn export_tag(&self, name: &str) -> Option<Arc<WasmTag>> {
        let e = self.module.exports.iter().find(|e| e.kind == 4 && e.name == name)?;
        Some(self.tag(e.index))
    }
    pub fn tag(&self, index: u32) -> Arc<WasmTag> { self.tags[index as usize].clone() }
    pub fn external(&self, kind: u8, index: u32) -> ExternVal {
        let i = index as usize;
        match kind { 0 => ExternVal::Func(self.funcs[i]), 1 => ExternVal::Table(self.tables[i]),
            2 => ExternVal::Memory(self.memories[i]), 3 => ExternVal::Global(self.globals[i]),
            _ => unreachable!("tags have separate identities") }
    }
    pub fn element_references(&self) -> impl Iterator<Item=Val> + '_ {
        self.elements.iter().flatten().flatten().copied()
    }
    pub(crate) fn data_segment(&self, index: usize) -> &[u8] {
        if self.live_data[index] { &self.module.data[index].1 } else { &[] }
    }
    pub fn start(&self) -> Option<FuncAddr> { self.module.start.map(|i| self.funcs[i as usize]) }
    fn eval(&self, init: Init, globals: &Slots<WasmGlobal>, gc: &mut GcHeap, limits: WasmLimits) -> Result<Val> {
        Ok(match init {
            Init::Value(v) => v, Init::RefFunc(i) => Val::FuncRef(Some(self.funcs[i as usize])),
            Init::Global(i) => globals[self.globals[i as usize]].value,
            // The decoder checked operand types and that exactly one value remains.
            Init::Expr(i) => {
                let mut stack = Vec::new();
                let mut fuel = u64::MAX;
                for &item in self.module.const_exprs[i as usize].iter() {
                    if let Init::Gc(op, index, count) = item {
                        let value = gc.construct(&self.module, |_| stack.pop().unwrap(), op, index, count, limits, &mut fuel)?;
                        stack.push(value);
                        continue;
                    }
                    let Init::Op(op) = item else { stack.push(self.eval(item, globals, gc, limits)?); continue };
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
            Init::Op(_) | Init::Gc(..) => unreachable!(),
        })
    }
    fn offset(&self, expr: Init, globals: &Slots<WasmGlobal>, gc: &mut GcHeap, limits: WasmLimits) -> Result<usize> {
        Ok(match self.eval(expr, globals, gc, limits)? {
            Val::I32(n) => n as u32 as usize,
            Val::I64(n) => usize::try_from(n as u64).unwrap_or(usize::MAX),
            _ => unreachable!(),
        })
    }
}

pub(crate) enum Body { Host(u64), Wasm(usize, usize, Arc<CompiledFunc>) }
pub(crate) struct Function { pub ty: Arc<FuncType>, pub body: Body }

pub struct WasmStore {
    pub(crate) gc: GcHeap,
    table_bytes: usize,
    native_memory_bytes: usize,
    shared_bytes: Arc<AtomicUsize>,
    shared_allocator: Option<SharedAllocator>,
    guard_allocator: Option<GuardAllocator>,
    pub(crate) external_memories: usize,
    pub(crate) jit_backend: Option<Arc<dyn WasmJitBackend>>,
    pub(crate) has_resumable_calls: bool,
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

fn compatible(actual: AddressLimits, len: usize, required: AddressLimits) -> bool {
    actual.addr == required.addr && len as u64 >= required.min
        && required.max.is_none_or(|m| actual.max.is_some_and(|n| n <= m))
}

fn reserved<T>(size: usize) -> Result<Vec<T>> {
    let mut vec = Vec::new();
    vec.try_reserve_exact(size).map_err(|_| WasmError::LinkError("allocation failed"))?;
    Ok(vec)
}

fn allocate<T: Clone>(size: usize, value: T) -> Result<Vec<T>> {
    let mut vec = reserved(size)?;
    vec.resize(size, value); Ok(vec)
}

#[inline(always)]
#[cfg_attr(relax, relax::no_panic, relax::no_alloc)]
#[cfg_attr(relax, relax::ensures(Ok(r) => r.start <= r.end && r.end <= len && r.end - r.start == count))]
pub(crate) fn region(offset: usize, count: usize, len: usize, trap: TrapKind) -> Result<std::ops::Range<usize>> {
    match offset.checked_add(count) {
        Some(end) if end <= len => Ok(offset..end),
        _ => Err(trap.into()),
    }
}

impl CompiledModule {
    fn needs_managed_host(&self) -> bool {
        let mut managed = false;
        for item in self.const_exprs.iter().flatten() {
            match item {
                Init::Gc(26 | 27, ..) => return true,
                Init::Gc(..) => managed = true,
                _ => {}
            }
        }
        for func in &self.code {
            managed |= func.handlers.iter().any(|h| h.catches.iter().any(|c| c.2));
            for instr in &func.code {
                match instr {
                    Instr::Gc(26 | 27, ..) => return true,
                    Instr::Gc(..) => managed = true,
                    _ => {}
                }
            }
        }
        if !managed { return false; }
        let opaque = |ty: &Type| matches!(ty, Type::Ref { heap, .. }
            if matches!(heap.top(&self.types), Heap::Any | Heap::Exn));
        let host = |ty: Type| matches!(ty, Type::Ref { heap, .. }
            if matches!(heap.top(&self.types), Heap::Extern | Heap::Func));
        // A host can also obtain a function via ref.func, or see a private
        // table/global while tracing the instance. Heap edges back to host
        // objects require a tracer that understands aggregates and payloads.
        self.global_values.iter().chain(&self.table_refs).any(opaque)
            || self.declared.iter().filter(|&&i| (i as usize) < self.funcs.len()).any(|&i| {
                let sig = &self.types[self.funcs[i as usize] as usize];
                sig.params.iter().chain(&sig.results).any(opaque)
            })
            || self.tags.iter().any(|&i| self.types[i as usize].params.iter().copied().any(host))
            || self.types.iter().any(|sig| match &sig.kind {
                Composite::Array(f) => host(f.ty),
                Composite::Struct(fields) => fields.iter().any(|f| host(f.ty)),
                Composite::Func => false,
            })
    }
}

impl WasmStore {
    pub fn new(limits: WasmLimits) -> Self {
        Self { limits, gc: GcHeap::default(), table_bytes: 0, native_memory_bytes: 0,
            shared_bytes: Arc::default(), shared_allocator: None, guard_allocator: None,
            external_memories: 0, jit_backend: None, has_resumable_calls: false, instances: Default::default(), functions: Default::default(), memories: Default::default(), tables: Default::default(), globals: Default::default() }
    }
    pub fn add_host_func(&mut self, ty: FuncType, host: u64) -> FuncAddr {
        self.has_resumable_calls = true;
        self.functions.put(Function { ty: Arc::new(ty), body: Body::Host(host) })
    }
    /// Construct a host exception only after checking the full parameter types of its tag.
    pub fn new_exception(&mut self, tag: Arc<WasmTag>, payload: Vec<Val>) -> Result<Val> {
        let params = &tag.types[tag.ty as usize].params;
        if payload.len() != params.len() || !payload.iter().zip(params)
            .all(|(&v, &ty)| self.matches_value(v, &tag.types, ty)) {
            return Err(TrapKind::HostException.into());
        }
        self.gc.exception(tag, payload, self.limits)
    }
    pub fn exception(&self, value: Val) -> Option<(&Arc<WasmTag>, &[Val])> { self.gc.thrown(value).ok() }
    pub fn signature(&self, addr: FuncAddr) -> Option<&FuncType> { self.functions.get(addr).map(|f| f.ty.as_ref()) }
    pub fn matches_signature(&self, addr: FuncAddr, owner: usize, ty: u32) -> bool {
        self.instances.get(owner).is_some_and(|inst| self.matches_function(addr, &inst.module.types, ty))
    }
    fn matches_function(&self, addr: FuncAddr, types: &[Signature], ty: u32) -> bool {
        let Some(expected) = types.get(ty as usize) else { return false };
        let Some(func) = self.functions.get(addr) else { return false };
        match &func.body {
            Body::Host(_) => expected.matches_host(&func.ty),
            Body::Wasm(owner, index, _) => {
                let Some(inst) = self.instances.get(*owner) else { return false };
                let actual = inst.module.funcs[inst.module.imported[0] + index];
                subtype_index(&inst.module.types, actual, types, ty)
            }
        }
    }
    /// The public value type gives the storage class only. Check the reference
    /// hierarchy before arguments enter either engine.
    pub fn matches_arguments(&self, owner: usize, index: usize, args: &[Val]) -> bool {
        let Some(inst) = self.instances.get(owner) else { return false };
        if index >= inst.module.code.len() { return false; }
        let params = &inst.module.defined_signature(index).params;
        args.len() == params.len() && args.iter().zip(params)
            .all(|(&v, &t)| self.matches_value(v, &inst.module.types, t))
    }
    pub(crate) fn matches_value(&self, value: Val, types: &[Signature], ty: Type) -> bool {
        if value.ty() != ty.storage(types) { return false; }
        match (value, ty) {
            (Val::FuncRef(None) | Val::ExternRef(None), _) => ty.defaultable(),
            (Val::FuncRef(Some(addr)), Type::Ref { heap: Heap::Index(i), .. }) => self.matches_function(addr, types, i),
            (Val::FuncRef(Some(_)), _) => matches!(ty, Type::Ref { heap: Heap::Func, .. }),
            (Val::ExternRef(Some(id)), _) => matches!(ty, Type::Ref { heap: Heap::Extern, .. })
                || self.gc.matches(id, types, ty),
            _ => true,
        }
    }
    pub fn owner(&self, addr: FuncAddr) -> Option<usize> {
        match &self.functions.get(addr)?.body { Body::Wasm(owner, _, _) => Some(*owner), Body::Host(_) => None }
    }
    pub fn host_id(&self, addr: FuncAddr) -> Option<u64> {
        match self.functions.get(addr)?.body { Body::Host(id) => Some(id), _ => None }
    }
    pub fn set_guard_allocator(&mut self, f: GuardAllocator) { self.guard_allocator = Some(f); }
    pub fn set_shared_allocator(&mut self, f: SharedAllocator) { self.shared_allocator = Some(f); }

    pub fn new_memory(&mut self, limits: impl Into<AddressLimits>) -> Result<usize> {
        let limits = limits.into();
        if limits.min > self.limits.max_memory_pages { return Err(WasmError::LinkError("memory limit")); }
        let size = limits.initial_memory_bytes().ok_or(WasmError::LinkError("memory size"))?;
        self.memories.reserve(1)?;
        let bytes = MemoryBytes::new(size, self.guard_allocator)?;
        self.native_memory_bytes += size;
        Ok(self.memories.put(WasmMemory { bytes, shared: None, external_len: None, limits }))
    }

    pub fn new_shared_memory(&mut self, limits: impl Into<AddressLimits>) -> Result<usize> {
        let limits = limits.into();
        if limits.min > self.limits.max_memory_pages { return Err(WasmError::LinkError("memory limit")); }
        let size = limits.initial_memory_bytes().ok_or(WasmError::LinkError("memory size"))?;
        let max = limits.max.ok_or(WasmError::LinkError("shared memory requires a maximum"))?;
        let bound = usize::try_from(max.min(self.limits.max_memory_pages)).unwrap_or(usize::MAX).saturating_mul(PAGE_SIZE);
        let shared = if let Some(alloc) = &self.shared_allocator {
            alloc(size, bound).filter(|m| m.len() == size).ok_or(WasmError::LinkError("shared memory allocation"))?
        } else {
            SharedBlock::allocate(MemoryBytes::new(size, self.guard_allocator)?, bound)
        };
        self.add_shared_memory(limits, SharedMemory::new(shared, self.shared_bytes.clone()))
    }

    /// Retain the same byte storage and waiter list in another agent's store.
    pub fn import_shared_memory(&mut self, memory: &WasmMemory) -> Result<usize> {
        let shared = memory.shared().ok_or(WasmError::LinkError("unshared memory"))?;
        let binding = shared.import(self.shared_bytes.clone(), self.limits.max_memory_pages)?;
        self.add_shared_memory(memory.limits, binding)
    }

    fn add_shared_memory(&mut self, limits: AddressLimits, shared: SharedMemory) -> Result<usize> {
        self.memories.reserve(1)?;
        Ok(self.memories.put(WasmMemory { bytes: MemoryBytes::Heap(Vec::new()), shared: Some(shared),
            external_len: None, limits }))
    }

    pub(crate) fn native_allocation(&self) -> (usize, usize) {
        let shared = self.shared_bytes.load(Ordering::Acquire);
        (self.native_memory_bytes.saturating_add(shared), shared)
    }
    pub fn native_memory_bytes(&self) -> usize { self.native_allocation().0 }
    pub fn expose_memory(&mut self, addr: usize) -> Option<Vec<u8>> {
        let mem = self.memories.get_mut(addr)?;
        if mem.external_len.is_some() || mem.shared.is_some() { return None; }
        let bytes = match &mut mem.bytes {
            MemoryBytes::Heap(v) => std::mem::take(v),
            MemoryBytes::Guarded(g) => {
                let mut v = reserved(g.bytes().len()).ok()?;
                v.extend_from_slice(g.bytes());
                mem.bytes = MemoryBytes::Heap(Vec::new());
                v
            }
        };
        mem.external_len = Some(bytes.len());
        self.external_memories += 1;
        self.native_memory_bytes -= bytes.len();
        Some(bytes)
    }
    pub fn table_bytes(&self) -> usize { self.table_bytes }
    pub fn new_table(&mut self, ty: TableType<impl Into<AddressLimits>>, init: Val) -> Result<usize> {
        let ty = TableType { element: ty.element, limits: ty.limits.into() };
        self.allocate_table(ty, init, ty.element.into(), Arc::default())
    }
    fn allocate_table(&mut self, ty: TableType<AddressLimits>, init: Val, ref_type: Type,
        types: Arc<[Signature]>) -> Result<usize> {
        if !ty.element.is_ref() || init.ty() != ty.element || ty.limits.min > u64::from(self.limits.max_table_elements)
            || ty.limits.validate(false).is_err() { return Err(WasmError::LinkError("invalid table")); }
        self.tables.reserve(1)?;
        let elements = allocate(ty.limits.min as usize, init)?;
        self.table_bytes += std::mem::size_of_val(elements.as_slice());
        Ok(self.tables.put(WasmTable { elements, ty, ref_type, types }))
    }
    pub fn new_global(&mut self, ty: GlobalType, value: Val) -> Result<usize> {
        if value.ty() != ty.value { return Err(WasmError::LinkError("invalid global")); }
        self.globals.reserve(1)?;
        Ok(self.globals.put(WasmGlobal { value, ty, value_type: ty.value.into(), types: Arc::default() }))
    }
    /// Called with the bytes in the store. A failed grow preserves the previous allocation and views.
    pub fn grow_memory(&mut self, addr: usize, delta: impl TryInto<u64>, allow: impl FnOnce(usize) -> bool) -> Option<u64> {
        let mut allow = Some(allow);
        self.grow_with_host(addr, delta.try_into().ok()?, &mut |extra| allow.take().unwrap()(extra))
    }
    pub fn grow_with_host(&mut self, addr: usize, delta: u64, host: &mut impl ExecutionHost) -> Option<u64> {
        let mem = self.memories.get_mut(addr)?;
        let extra = usize::try_from(delta).ok()?.checked_mul(PAGE_SIZE)?;
        let mut approved = false;
        loop {
            let bytes = mem.byte_len();
            let old = (bytes / PAGE_SIZE) as u64;
            let new = old.checked_add(delta)?;
            if new > self.limits.max_memory_pages || new > mem.limits.max.unwrap_or_else(|| mem.limits.memory_bound()) { return None; }
            let size = bytes.checked_add(extra)?;
            if !approved && !host.allow_growth(extra) { return None; }
            approved = true;
            if let Some(shared) = mem.shared() {
                if shared.grow(bytes, size) { return Some(old); }
                if shared.len() == bytes { return None; }
                continue;
            }
            // Reserve before detaching, even when delta is zero. Failure preserves all views.
            if let Some(len) = mem.external_len {
                host.buffer(addr).filter(|v| v.len() == len)?.try_reserve_exact(extra).ok()?;
                mem.bytes = MemoryBytes::Heap(host.detach(addr)?);
                mem.external_len = None;
                self.external_memories -= 1;
                self.native_memory_bytes += len;
            }
            if !mem.bytes.grow(size) { return None; }
            self.native_memory_bytes += extra;
            return Some(old);
        }
    }
    pub fn accepts_global_value(&self, addr: usize, value: Val) -> bool {
        self.globals.get(addr).is_some_and(|g| self.matches_value(value, &g.types, g.value_type))
    }
    pub fn accepts_table_value(&self, addr: usize, value: Val) -> bool {
        self.tables.get(addr).is_some_and(|t| self.matches_value(value, &t.types, t.ref_type))
    }
    pub fn grow_table(&mut self, addr: usize, delta: u32, init: Val) -> Option<u32> {
        self.grow_table_with_host(addr, delta, init, &mut |_| true)
    }
    pub(crate) fn grow_table_with_host(&mut self, addr: usize, delta: u32, init: Val, host: &mut impl ExecutionHost) -> Option<u32> {
        if !self.accepts_table_value(addr, init) { return None; }
        let t = self.tables.get_mut(addr)?;
        let old = t.elements.len() as u32;
        let new = old.checked_add(delta)?;
        if new > self.limits.max_table_elements
            || t.ty.limits.max.is_some_and(|max| u64::from(new) > max) { return None; }
        let extra = (delta as usize).checked_mul(std::mem::size_of::<Val>())?;
        if !host.allow_growth(extra) { return None; }
        t.elements.try_reserve_exact(delta as usize).ok()?;
        t.elements.resize(new as usize, init);
        self.table_bytes += extra;
        Some(old)
    }
    /// Links and initializes the instance. Its start function is returned by WasmInstance::start
    /// so the caller can run it on the ordinary metered interpreter, including import callouts.
    pub fn instantiate(&mut self, module: Arc<CompiledModule>, imports: &[ExternVal]) -> Result<usize> {
        let id = self.link_with_tags(module, imports, vec![])?;
        self.initialize(id)?;
        Ok(id)
    }
    /// Two-phase linking for hosts that interpret every non-null ExternRef as
    /// their own object ID. Such a host cannot trace or expose managed handles.
    /// Native clients that handle those values can use link_with_tags or instantiate.
    pub fn link(&mut self, module: Arc<CompiledModule>, imports: &[ExternVal]) -> Result<usize> {
        if module.needs_managed_host() {
            return Err(WasmError::LinkError("managed references require a reference-aware host"));
        }
        self.link_with_tags(module, imports, vec![])
    }
    /// Links ordinary imports and exception tags in their respective declaration orders.
    /// GC references and exceptions use opaque, store-local ExternRef handles.
    /// In this mode host IDs must be disjoint from the arena range 2^30..2^31.
    pub fn link_with_tags(&mut self, module: Arc<CompiledModule>, imports: &[ExternVal],
        mut tags: Vec<Arc<WasmTag>>) -> Result<usize> {
        let m = &module;
        if imports.len() != m.imports.len() - m.imported[4] || tags.len() != m.imported[4] {
            return Err(WasmError::LinkError("import count"));
        }
        for (tag, &ty) in tags.iter().zip(&m.tags) {
            if !equivalent(&tag.types, tag.ty, &m.types, ty) { return Err(WasmError::LinkError("incompatible import")); }
        }
        tags.try_reserve_exact(m.tags.len() - tags.len()).map_err(|_| WasmError::LinkError("tag count"))?;
        tags.extend(m.tags[m.imported[4]..].iter().map(|&ty| Arc::new(WasmTag { types: m.types.clone(), ty })));
        let mut inst = WasmInstance {
            functions: WasmFunctionBindings { module: module.clone(), funcs: reserved(m.funcs.len())? },
            tables: reserved(m.tables.len())?, memories: reserved(m.memories.len())?, globals: reserved(m.globals.len())?,
            tags, jit_module: None, live_data: allocate(m.data.len(), false)?, elements: reserved(m.elements.len())?,
        };
        for (def, &val) in m.imports.iter().filter(|d| !matches!(d.ty, ExternType::Tag)).zip(imports) {
            match (def.ty, val) {
                (ExternType::Func(i), ExternVal::Func(a)) if self.matches_function(a, &m.types, i) => inst.functions.funcs.push(a),
                (ExternType::Memory(t), ExternVal::Memory(a)) if self.memories.get(a)
                    .is_some_and(|v| v.shared.is_some() == m.memory_is_shared(inst.memories.len())
                        && compatible(v.limits, v.byte_len() / PAGE_SIZE, t)) => inst.memories.push(a),
                (ExternType::Table(t), ExternVal::Table(a)) if self.tables.get(a).is_some_and(|v| {
                    let elem = m.table_refs[inst.tables.len()];
                    compatible(v.ty.limits, v.elements.len(), t.limits)
                        && v.ref_type.matches(&v.types, elem, &m.types) && elem.matches(&m.types, v.ref_type, &v.types)
                }) => inst.tables.push(a),
                (ExternType::Global(t), ExternVal::Global(a)) if self.globals.get(a).is_some_and(|g| {
                    let value = m.global_values[inst.globals.len()];
                    g.ty.mutable == t.mutable && g.value_type.matches(&g.types, value, &m.types)
                        && (!t.mutable || value.matches(&m.types, g.value_type, &g.types))
                }) => inst.globals.push(a),
                _ => return Err(WasmError::LinkError("incompatible import")),
            }
        }
        self.instances.reserve(1)?;
        self.functions.reserve(m.code.len())?;
        self.globals.reserve(m.globals.len() - m.imported[3])?;
        let id = self.instances.next();
        // Allocate definitions transactionally. No imported state changes until all definitions exist.
        let checkpoint = self.gc.checkpoint();
        let defined = (|| {
            for (defined_idx, (&ty, code)) in m.funcs[m.imported[0]..].iter().zip(&m.code).enumerate() {
                inst.functions.funcs.push(self.functions.put(Function { ty: m.types[ty as usize].storage.clone(), body: Body::Wasm(id, defined_idx, code.clone()) }));
            }
            for (&t, &init) in m.tables[m.imported[1]..].iter().zip(&m.table_inits) {
                let value = inst.eval(init, &self.globals, &mut self.gc, self.limits)?;
                inst.tables.push(self.allocate_table(t, value, m.table_refs[inst.tables.len()], m.types.clone())?);
            }
            for &t in &m.memories[m.imported[2]..] {
                let addr = if m.memory_is_shared(inst.memories.len()) { self.new_shared_memory(t)? } else { self.new_memory(t)? };
                inst.memories.push(addr);
            }
            for (&ty, &init) in m.globals[m.imported[3]..].iter().zip(&m.initializers) {
                let value_type = m.global_values[inst.globals.len()];
                let value = inst.eval(init, &self.globals, &mut self.gc, self.limits)?;
                inst.globals.push(self.globals.put(WasmGlobal { ty, value, value_type, types: m.types.clone() }));
            }
            for e in &m.elements {
                let mut items = reserved(e.items.len())?;
                for &v in &e.items { items.push(inst.eval(v, &self.globals, &mut self.gc, self.limits)?); }
                inst.elements.push(Some(items));
            }
            Ok(())
        })();
        if let Err(e) = defined {
            self.gc.rollback(checkpoint);
            for &i in &inst.funcs[m.imported[0]..] { self.functions.remove(i); }
            for &i in &inst.tables[m.imported[1]..] { self.release_external(ExternVal::Table(i)); }
            for &i in &inst.memories[m.imported[2]..] { self.release_external(ExternVal::Memory(i)); }
            for &i in &inst.globals[m.imported[3]..] { self.globals.remove(i); }
            return Err(e);
        }
        // A later-linked function reached via a table or reference may unwind
        // through its caller. Such chains must keep interpreter frames.
        self.has_resumable_calls |= m.code.iter()
            .any(|f| f.code.iter().any(|op| matches!(op, Instr::Throw(_) | Instr::ThrowRef)));
        inst.jit_module = self.jit_backend.as_ref().map(|backend| backend.compile_module(m));
        Ok(self.instances.put(inst))
    }
    pub fn initialize(&mut self, id:usize) -> Result<()> {
        self.initialize_with_host(id, &mut |_| true)
    }
    pub fn initialize_with_host(&mut self, id: usize, host: &mut impl ExecutionHost) -> Result<()> {
        let inst = &mut self.instances[id];
        let m = inst.module.clone();
        for (i,e) in m.elements.iter().enumerate() {
            match e.mode {
                Mode::Active(t, expr) => {
                    let off = inst.offset(expr, &self.globals, &mut self.gc, self.limits)?;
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
                    let off = inst.offset(expr, &self.globals, &mut self.gc, self.limits)?;
                    let addr = inst.memories[i as usize];
                    let dest = &mut self.memories[addr];
                    let range = region(off, bytes.len(), dest.byte_len(), TrapKind::MemoryOutOfBounds)?;
                    dest.write_chunks(host, addr, range, |off, out| out.copy_from_slice(&bytes[off..off+out.len()]))?;
                }
                _ => inst.live_data[seg] = true,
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
            ExternVal::Table(t) => if let Some(table) = self.tables.remove(t) {
                self.table_bytes -= std::mem::size_of_val(table.elements.as_slice());
            }
            ExternVal::Memory(m) => if let Some(mem) = self.memories.remove(m) {
                if mem.external_len.is_some() { self.external_memories -= 1; }
                else if mem.shared.is_none() { self.native_memory_bytes -= mem.bytes.len(); }
            }
            ExternVal::Global(g) => { self.globals.remove(g); }
        }
    }
}
