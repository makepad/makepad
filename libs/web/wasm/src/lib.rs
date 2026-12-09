#![forbid(unsafe_code)]
//! A validating interpreter for memory32 WebAssembly modules.

// Compile errors keep the public `WasmError::CompileError(&'static str)`. The message prefix
// says which rule failed (see `compile_fault`): `malformed: ` for the binary format and
// `limit: ` for an engine limit. A message without a prefix is a validation error.
macro_rules! malformed { ($m:literal) => { $crate::WasmError::CompileError(concat!("malformed: ", $m)) } }
macro_rules! limit { ($m:literal) => { $crate::WasmError::CompileError(concat!("limit: ", $m)) } }

mod decode;
mod exec;
mod ir;
pub mod jit;
mod simd;
mod store;
mod validate;
#[doc(hidden)]
pub mod wast;

pub use exec::{Invocation, Step};
pub use ir::{CompiledModule, Export, ExternType, FuncType, GlobalType, Import, Limits, TableType};
pub use store::{WasmInstance, WasmMemory, WasmStore};
pub const PAGE_SIZE: usize = 65_536;
pub type FuncAddr = usize;
pub type V128 = [u8; 16];

#[derive(Clone, Copy, Debug)]
pub struct WasmLimits {
    pub max_module_bytes: usize,
    pub max_memory_pages: u32,
    pub max_table_elements: u32,
    pub max_call_depth: usize,
    pub max_value_stack: usize,
    pub max_funcs_per_module: usize,
}

impl Default for WasmLimits {
    fn default() -> Self {
        Self {
            max_module_bytes: 64 << 20, max_memory_pages: 4096, max_table_elements: 100_000,
            max_call_depth: 1024, max_value_stack: 65_536, max_funcs_per_module: 65_536,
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
    IndirectCallTypeMismatch, CallStackExhausted,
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
