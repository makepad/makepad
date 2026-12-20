#![forbid(unsafe_code)]
//! Optional native execution of validated Wasm functions with resumable host calls.
use crate::ir::{CompiledFunc, CompiledModule, Instr};
use crate::store::Body;
use crate::{FuncAddr, Result, Val, WasmInstance, WasmStore};
use std::sync::Arc;

pub use crate::exec::jit_operation;

/// Scalar, bulk, table, atomic and SIMD helpers all take at most three operands.
pub struct HelperSignature {
    params: [crate::ValType; 3],
    count: usize,
    pub result: Option<crate::ValType>,
}

impl HelperSignature {
    pub(crate) fn new(params: &[crate::ValType], result: Option<crate::ValType>) -> Self {
        let mut signature = Self { params: [crate::ValType::I32; 3], count: params.len(), result };
        signature.params[..params.len()].copy_from_slice(params);
        signature
    }
    pub fn params(&self) -> &[crate::ValType] {
        &self.params[..self.count]
    }
}

pub fn helper_signature(module: &CompiledModule, ins: Instr) -> Option<HelperSignature> {
    use crate::ValType::{F32, F64, I32, I64};
    use HelperSignature as Sig;
    Some(match ins {
        Instr::Numeric(op @ 0x45..=0xc4) => {
            let (a, r, binary) = crate::validate::numeric_type(op);
            Sig::new(&[a, a][..1 + usize::from(binary)], Some(r))
        }
        Instr::Global(op, i) => {
            let t = module.globals.get(i as usize)?.value;
            if op == 0x23 {
                Sig::new(&[], Some(t))
            } else {
                Sig::new(&[t], None)
            }
        }
        Instr::Table(op, i) => {
            let t = module.tables.get(i as usize)?;
            if op == 0x25 {
                Sig::new(&[t.limits.addr], Some(t.element))
            } else {
                Sig::new(&[t.limits.addr, t.element], None)
            }
        }
        Instr::Memory(0x3f, i) => Sig::new(&[], Some(module.memories.get(i as usize)?.addr)),
        Instr::Memory(0x40, i) => {
            let addr = module.memories.get(i as usize)?.addr;
            Sig::new(&[addr], Some(addr))
        }
        Instr::MemoryAt(crate::threads::ATOMIC.., ..) => return crate::threads::atomic_signature(module, ins),
        Instr::MemoryAt(op, i, _) => {
            let addr = module.memories.get(i as usize)?.addr;
            let t = crate::validate::memory_type(op).0;
            if op < 0x36 {
                Sig::new(&[addr], Some(t))
            } else {
                Sig::new(&[addr, t], None)
            }
        }
        Instr::Bulk(n @ 0..=7, _, _) => {
            Sig::new(&[if n & 2 == 0 { F32 } else { F64 }], Some(if n < 4 { I32 } else { I64 }))
        }
        Instr::Bulk(8, _, i) => Sig::new(&[module.memories.get(i as usize)?.addr, I32, I32], None),
        Instr::Bulk(9 | 13, _, _) => Sig::new(&[], None),
        Instr::Bulk(op @ (10 | 14), a, b) => {
            let limits = |i: u32| if op == 10 { module.memories.get(i as usize).copied() }
                else { module.tables.get(i as usize).map(|t| t.limits) };
            let (dst, src) = (limits(a)?, limits(b)?);
            Sig::new(&[dst.addr, src.addr, dst.copy_length(src)], None)
        }
        Instr::Bulk(11, i, _) => {
            let addr = module.memories.get(i as usize)?.addr;
            Sig::new(&[addr, I32, addr], None)
        }
        Instr::Bulk(12, _, i) => Sig::new(&[module.tables.get(i as usize)?.limits.addr, I32, I32], None),
        Instr::Bulk(op @ 15..=17, i, _) => {
            let t = module.tables.get(i as usize)?;
            let addr = t.limits.addr;
            match op {
                15 => Sig::new(&[t.element, addr], Some(addr)),
                16 => Sig::new(&[], Some(addr)),
                _ => Sig::new(&[addr, t.element, addr], None),
            }
        }
        Instr::SimdImm(op, _) => {
            let (params, results) = crate::simd::signature_for(op.opcode, matches!(op.form, crate::ir::SimdForm::Memory64))?;
            Sig::new(params, results.first().copied())
        }
        _ => return None,
    })
}

pub mod jit_ir {
    pub use crate::exec::gc::I31_TAG;
    pub use crate::ir::{BrTarget, CompiledFunc, CompiledModule, Instr, SimdForm, SimdOp};
    pub use crate::simd::{alignment, lane_count, signature};
    pub use crate::store::{Slots, WasmGlobal, WasmInstance, WasmMemory, WasmStore, WasmTable};
    pub use crate::validate::{memory_type, numeric_type};
    pub use crate::{compile_fault, CompileFault, FuncAddr, TrapKind, Val, ValType, WasmError, PAGE_SIZE, V128};
}

pub trait WasmJitBackend: Send + Sync {
    fn compile_module(&self, module: &Arc<CompiledModule>) -> Arc<dyn WasmJitModule>;
}

pub trait WasmJitModule: std::any::Any + Send + Sync {
    fn has_func(&self, defined_idx: usize) -> bool;

    /// Resume after the callee has delivered its results, without paying for entry twice.
    fn resume_func(&self, _store: &mut WasmStore, _owner: usize, _idx: usize, _pc: usize,
        _values: &[Val], _fuel: &mut u64, _depth: usize, _limit: usize,
        _growth: &mut dyn FnMut(usize) -> bool) -> Result<JitCallOutcome> {
        Ok(JitCallOutcome::FallbackToInterpreter)
    }

    /// The caller already paid entry fuel. A fallback must preserve arguments, fuel and store state.
    fn call_func(
        &self,
        store: &mut WasmStore,
        owner: usize,
        defined_idx: usize,
        args: &[Val],
        fuel: &mut u64,
        depth_left: usize,
        value_stack_left: usize,
        allow_growth: &mut dyn FnMut(usize) -> bool,
    ) -> Result<JitCallOutcome>;
}

pub enum JitCallOutcome {
    Done(Vec<Val>),
    /// Frames are captured from innermost to outermost. The interpreter owns all
    /// references and call state before control returns to a host or exception handler.
    Suspend { addr: FuncAddr, args: Vec<Val>, frames: Vec<JitFrame> },
    FallbackToInterpreter,
}

pub struct JitFrame {
    pub owner: usize,
    pub index: usize,
    pub pc: usize,
    pub live: Vec<Val>,
    pub resume_types: Arc<[crate::ValType]>,
}

impl CompiledModule {
    pub fn constant_global(&self, index: usize) -> Option<Val> {
        if self.globals.get(index)?.mutable { return None; }
        match self.initializers.get(index.checked_sub(self.imported[3])?)? {
            crate::ir::Init::Value(v) => Some(*v),
            _ => None,
        }
    }

    pub fn max_io_words(&self) -> usize {
        self.types.iter().flat_map(|ty| [&ty.storage.params, &ty.storage.results])
            .map(|types| types.len() + types.iter().filter(|&&t| t == crate::ValType::V128).count())
            .max().unwrap_or(0)
    }

    pub fn defined_funcs(&self) -> &[Arc<CompiledFunc>] {
        &self.code
    }
    pub fn imported_funcs(&self) -> usize {
        self.imported[0]
    }
    pub fn imported_globals(&self) -> usize { self.imported[3] }
    pub fn global_types(&self) -> &[crate::GlobalType] {
        &self.globals
    }
    pub fn memory_types(&self) -> &[crate::AddressLimits] {
        &self.memories
    }
    pub fn table_types(&self) -> &[crate::TableType<crate::AddressLimits>] {
        &self.tables
    }
}

impl WasmStore {
    pub fn set_jit_backend(&mut self, backend: Option<Arc<dyn WasmJitBackend>>) {
        // Drop the previous backend's module references (and executable pages) when switching.
        for instance in self.instances.values_mut() {
            instance.jit_module = backend.as_ref().map(|b| b.compile_module(&instance.module));
        }
        self.jit_backend = backend;
    }
    pub fn jit_backend(&self) -> Option<&Arc<dyn WasmJitBackend>> {
        self.jit_backend.as_ref()
    }
    pub fn jit_eligible(&self, owner: usize, defined_idx: usize) -> bool {
        // The native memory.grow helper currently accepts a u32 delta.
        if self.limits.max_memory_pages > u64::from(u32::MAX) { return false; }
        // Native code addresses store-owned vectors. A cross-instance call to a
        // host-backed memory must suspend and continue on the borrowing interpreter.
        self.instances.get(owner).is_some_and(|inst| inst.jit_module.is_some() && defined_idx < inst.module.code.len()
            && (self.external_memories == 0 || match inst.memories.as_slice() {
                [] => true,
                &[addr] => self.memories[addr].external_len.is_none(),
                _ => false,
            }))
    }
    pub fn has_resumable_calls(&self) -> bool { self.has_resumable_calls || self.external_memories != 0 }
    pub fn wasm_body(&self, addr: FuncAddr) -> Option<(usize, usize, &Arc<CompiledFunc>)> {
        match &self.functions.get(addr)?.body {
            Body::Wasm(owner, index, function) => Some((*owner, *index, function)),
            Body::Host(_) => None,
        }
    }
}

impl WasmInstance {
    pub fn jit_module(&self) -> Option<&Arc<dyn WasmJitModule>> {
        self.jit_module.as_ref()
    }
}
