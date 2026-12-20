#![forbid(unsafe_code)]
//! A validating interpreter for WebAssembly modules with 32-bit and 64-bit addressing.

// Compile errors keep the public `WasmError::CompileError(&'static str)`. The message prefix
// says which rule failed (see `compile_fault`): `malformed: ` for the binary format and
// `limit: ` for an engine limit. A message without a prefix is a validation error.
macro_rules! malformed { ($m:literal) => { $crate::WasmError::CompileError(concat!("malformed: ", $m)) } }
macro_rules! limit { ($m:literal) => { $crate::WasmError::CompileError(concat!("limit: ", $m)) } }

mod decode;
mod exec;
mod ir;
/// Native execution and the shared interpreter/JIT operation signatures.
pub mod jit;
mod simd;
mod store;
pub mod threads;
mod types;
mod validate;
#[doc(hidden)]
pub mod wast;

pub use exec::{Invocation, Step, SuspendedInvocation};
pub use exec::gc::{GcStats, HOST_REF_LIMIT, I31_TAG};
pub use ir::{AddressLimits, CompiledModule, Export, ExternType, FuncType, GlobalType, Import, Limits, TableType};
pub use store::{ExecutionHost, GuardedMemory, MemoryBytes, WasmInstance, WasmMemory, WasmStore, WasmTag};
pub const PAGE_SIZE: usize = 65_536;
pub type FuncAddr = usize;
pub type V128 = [u8; 16];

/// Current Wasm resources. Lengths and capacities describe the same allocations
/// and must not be added together.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WasmMemoryUsage {
    /// Committed linear memory, including buffers exposed to the embedder.
    pub linear_memory_bytes: usize,
    /// Subset of linear memory whose allocation is charged to the embedder.
    pub external_memory_bytes: usize,
    /// Capacity of the linear memory vectors still owned by the store.
    pub native_reserved_bytes: usize,
    /// Initialized table entries, in bytes.
    pub table_bytes: usize,
    /// Capacity of the store's table vectors, in bytes.
    pub table_reserved_bytes: usize,
    /// Live managed objects and their retained payload capacities.
    pub gc_bytes: usize,
    pub active_instances: usize,
}

impl WasmStore {
    /// Sample the store without charging execution or allocating. Only memory
    /// and table slots are scanned, independent of their payload sizes.
    pub fn memory_usage(&self) -> WasmMemoryUsage {
        let mut usage = WasmMemoryUsage {
            table_bytes: self.table_bytes(),
            gc_bytes: self.gc_stats().bytes,
            active_instances: self.instances.active_len(),
            ..Default::default()
        };
        for memory in self.memories.values() {
            usage.external_memory_bytes = usage.external_memory_bytes.saturating_add(memory.external_len.unwrap_or(0));
            usage.native_reserved_bytes = usage.native_reserved_bytes.saturating_add(memory.bytes.capacity());
        }
        let (native, shared) = self.native_allocation();
        usage.native_reserved_bytes = usage.native_reserved_bytes.saturating_add(shared);
        usage.linear_memory_bytes = native.saturating_add(usage.external_memory_bytes);
        for table in self.tables.values() {
            usage.table_reserved_bytes += table.elements.capacity() * std::mem::size_of::<Val>();
        }
        usage
    }
}

#[derive(Clone, Copy, Debug)]
pub struct WasmLimits {
    pub max_module_bytes: usize,
    /// Committed pages per memory. Declared maxima follow the address type.
    pub max_memory_pages: u64,
    pub max_gc_bytes: usize,
    pub max_table_elements: u32,
    pub max_call_depth: usize,
    pub max_value_stack: usize,
    pub max_locals_per_function: usize,
    pub max_funcs_per_module: usize,
}

impl Default for WasmLimits {
    fn default() -> Self {
        Self {
            max_module_bytes: 1 << 30, max_memory_pages: 65_536, max_gc_bytes: u32::MAX as usize,
            max_table_elements: 10_000_000, max_call_depth: 16_384, max_value_stack: 1 << 20,
            max_locals_per_function: 65_536, max_funcs_per_module: 1_000_000,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ValType { I32, I64, F32, F64, V128, FuncRef, ExternRef }

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Val {
    I32(i32), I64(i64), F32(f32), F64(f64), V128(V128),
    FuncRef(Option<FuncAddr>), ExternRef(Option<u32>),
}

impl ValType {
    pub fn zero(self) -> Val {
        match self {
            Self::I32 => Val::I32(0), Self::I64 => Val::I64(0),
            Self::F32 => Val::F32(0.), Self::F64 => Val::F64(0.),
            Self::V128 => Val::V128([0; 16]), Self::FuncRef => Val::FuncRef(None),
            Self::ExternRef => Val::ExternRef(None),
        }
    }
    pub fn is_ref(self) -> bool { matches!(self, Self::FuncRef | Self::ExternRef) }
}

impl Val {
    pub fn ty(self) -> ValType {
        match self {
            Self::I32(_) => ValType::I32, Self::I64(_) => ValType::I64,
            Self::F32(_) => ValType::F32, Self::F64(_) => ValType::F64,
            Self::V128(_) => ValType::V128, Self::FuncRef(_) => ValType::FuncRef,
            Self::ExternRef(_) => ValType::ExternRef,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ExternVal { Func(FuncAddr), Memory(usize), Global(usize), Table(usize) }

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TrapKind {
    Unreachable, IntDivideByZero, IntOverflow, InvalidConversionToInt, MemoryOutOfBounds, TableOutOfBounds,
    /// call_indirect past the table end, or a call to a released function address.
    UndefinedElement,
    /// call_indirect on a null table entry.
    UninitializedElement,
    IndirectCallTypeMismatch, NullFunction, NullReference, UncaughtException, CallStackExhausted,
    NullStruct, NullArray, NullI31, ArrayOutOfBounds, CastFailure,
    BudgetExceeded, HostException,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WasmError { CompileError(&'static str), LinkError(&'static str), Trap(TrapKind) }

impl std::fmt::Display for WasmError {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::CompileError(s) | Self::LinkError(s) => out.write_str(s),
            Self::Trap(kind) => write!(out, "{kind:?}"),
        }
    }
}
impl std::error::Error for WasmError {}
impl From<TrapKind> for WasmError {
    fn from(kind: TrapKind) -> Self { Self::Trap(kind) }
}
type Result<T> = std::result::Result<T, WasmError>;
fn invalid<T>(message: &'static str) -> Result<T> { Err(WasmError::CompileError(message)) }

/// Which rule a compile error broke: the binary format, validation, or an engine limit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompileFault { Malformed, Invalid, Limit }

pub fn compile_fault(e: &WasmError) -> Option<CompileFault> {
    let WasmError::CompileError(m) = e else { return None };
    Some(if m.starts_with("malformed: ") { CompileFault::Malformed }
        else if m.starts_with("limit: ") { CompileFault::Limit } else { CompileFault::Invalid })
}

pub fn compile(bytes: &[u8], limits: WasmLimits) -> Result<CompiledModule> {
    decode::module(bytes, limits)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn memory_usage_tracks_growth_exposure_and_release() {
        let mut store = WasmStore::default();
        let limits = Limits { min: 1, max: Some(2) };
        let mem = store.new_memory(limits).unwrap();
        let ty = TableType { element: ValType::FuncRef, limits };
        let table = store.new_table(ty, Val::FuncRef(None)).unwrap();
        assert_eq!(store.grow_memory(mem, 1, |_| true), Some(1));
        assert_eq!(store.grow_table(table, 1, Val::FuncRef(None)), Some(1));
        let MemoryBytes::Heap(bytes) = &mut store.memories[mem].bytes else { panic!("expected heap allocation"); };
        bytes.reserve(1);
        store.tables[table].elements.reserve(1);
        let before = store.memory_usage();
        assert_eq!(before.linear_memory_bytes, 2 * PAGE_SIZE);
        assert_eq!(before.external_memory_bytes, 0);
        assert_eq!(before.table_bytes, 2 * std::mem::size_of::<Val>());
        assert!(before.native_reserved_bytes > before.linear_memory_bytes);
        assert!(before.table_reserved_bytes > before.table_bytes);
        assert_eq!(store.grow_memory(mem, 1, |_| true), None);
        assert_eq!(store.grow_table(table, 1, Val::FuncRef(None)), None);
        assert_eq!(store.memory_usage(), before);

        let exposed = store.expose_memory(mem).unwrap();
        assert_eq!(store.memory_usage(), WasmMemoryUsage {
            native_reserved_bytes: 0, external_memory_bytes: exposed.len(), ..before
        });
        store.release_external(ExternVal::Memory(mem));
        store.release_external(ExternVal::Table(table));
        assert_eq!(store.memory_usage(), WasmMemoryUsage::default());
    }

    #[test]
    fn memory_usage_counts_live_instances_and_gc_roots() {
        let mut store = WasmStore::default();
        let module = Arc::new(CompiledModule::default());
        let first = store.instantiate(module.clone(), &[]).unwrap();
        let second = store.instantiate(module.clone(), &[]).unwrap();
        store.release_instance(first);
        assert_eq!(store.memory_usage().active_instances, 1);
        let reused = store.instantiate(module, &[]).unwrap();
        assert_eq!(reused, first);
        let tag = Arc::new(WasmTag::new(vec![ValType::I32]));
        let value = store.new_exception(tag, vec![Val::I32(42)]).unwrap();
        let before = store.memory_usage();
        assert_eq!(before.active_instances, 2);
        assert!(before.gc_bytes > 0);
        store.collect_garbage(&[value]);
        assert_eq!(store.memory_usage(), before);
        store.collect_garbage(&[]);
        assert_eq!(store.memory_usage(), WasmMemoryUsage { gc_bytes: 0, ..before });
        store.release_instance(second);
        store.release_instance(reused);
        assert_eq!(store.memory_usage(), WasmMemoryUsage::default());
    }
}
