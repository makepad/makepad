#![forbid(unsafe_code)]
//! Optional native execution of validated, host-call-free Wasm functions.
use crate::ir::{CompiledFunc, CompiledModule, Instr};
use crate::store::Body;
use crate::{FuncAddr, Result, Val, WasmInstance, WasmStore};
use std::sync::Arc;

pub use crate::exec::jit_operation;

/// Scalar, bulk, table, and SIMD helper operations all take at most three operands.
pub struct HelperSignature {
    params: [crate::ValType; 3],
    count: usize,
    pub result: Option<crate::ValType>,
}

impl HelperSignature {
    fn new(params: &[crate::ValType], result: Option<crate::ValType>) -> Self {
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
            let t = module.tables.get(i as usize)?.element;
            if op == 0x25 {
                Sig::new(&[I32], Some(t))
            } else {
                Sig::new(&[I32, t], None)
            }
        }
        Instr::Memory(0x3f, _) => Sig::new(&[], Some(I32)),
        Instr::Memory(0x40, _) => Sig::new(&[I32], Some(I32)),
        Instr::MemoryAt(op, _, _) => {
            let t = crate::validate::memory_type(op).0;
            if op < 0x36 {
                Sig::new(&[I32], Some(t))
            } else {
                Sig::new(&[I32, t], None)
            }
        }
        Instr::Bulk(n @ 0..=7, _, _) => {
            Sig::new(&[if n & 2 == 0 { F32 } else { F64 }], Some(if n < 4 { I32 } else { I64 }))
        }
        Instr::Bulk(8 | 10..=12 | 14, _, _) => Sig::new(&[I32; 3], None),
        Instr::Bulk(9 | 13, _, _) => Sig::new(&[], None),
        Instr::Bulk(15, i, _) => Sig::new(&[module.tables.get(i as usize)?.element, I32], Some(I32)),
        Instr::Bulk(16, _, _) => Sig::new(&[], Some(I32)),
        Instr::Bulk(17, i, _) => Sig::new(&[I32, module.tables.get(i as usize)?.element, I32], None),
        Instr::SimdImm(op, _) => {
            let (params, results) = crate::simd::signature(op.opcode)?;
            Sig::new(params, results.first().copied())
        }
        _ => return None,
    })
}

pub mod jit_ir {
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
    FallbackToInterpreter,
}

impl CompiledModule {
    pub fn defined_funcs(&self) -> &[Arc<CompiledFunc>] {
        &self.code
    }
    pub fn imported_funcs(&self) -> usize {
        self.imported[0]
    }
    pub fn global_types(&self) -> &[crate::GlobalType] {
        &self.globals
    }
    pub fn table_types(&self) -> &[crate::TableType] {
        &self.tables
    }
}

impl WasmStore {
    pub fn set_jit_backend(&mut self, backend: Option<Arc<dyn WasmJitBackend>>) {
        // Populate reachability lazily when JIT is enabled so interpreter-only links pay zero cost.
        if backend.is_some() {
            let n = self.instances.len();
            let mut computed: Vec<Option<Box<[bool]>>> = vec![None; n];
            fn ensure(store: &WasmStore, id: usize, computed: &mut [Option<Box<[bool]>>]) {
                if computed[id].is_some() {
                    return;
                }
                let Some(inst) = store.instances.get(id) else { return };
                if !inst.wasm_only_reachable.is_empty() || inst.module.code.is_empty() {
                    computed[id] = Some(inst.wasm_only_reachable.clone());
                    return;
                }
                for &addr in &inst.funcs[..inst.module.imported_funcs()] {
                    if let Some((other, _, _)) = store.wasm_body(addr) {
                        if other != id {
                            ensure(store, other, computed);
                        }
                    }
                }
                computed[id] = Some(store.wasm_only_reachability(id, inst, Some(computed)));
            }
            for id in 0..n {
                ensure(self, id, &mut computed);
            }
            for (id, reach) in computed.into_iter().enumerate() {
                if let (Some(inst), Some(reach)) = (self.instances.get_mut(id), reach) {
                    if inst.wasm_only_reachable.is_empty() && !reach.is_empty() {
                        inst.wasm_only_reachable = reach;
                    }
                }
            }
        }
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
        self.instances.get(owner).is_some_and(|instance| {
            instance.wasm_only_reachable.get(defined_idx).is_some_and(|&closed| !self.has_host_funcs || closed)
        })
    }
    pub fn wasm_body(&self, addr: FuncAddr) -> Option<(usize, usize, &Arc<CompiledFunc>)> {
        match &self.functions.get(addr)?.body {
            Body::Wasm(owner, index, function) => Some((*owner, *index, function)),
            Body::Host(_) => None,
        }
    }

    /// Propagate from possible host calls to their callers. A closed recursive component stays
    /// eligible. A newly linked instance can only import functions from already linked instances.
    pub(crate) fn wasm_only_reachability(
        &self,
        owner: usize,
        inst: &WasmInstance,
        staged: Option<&[Option<Box<[bool]>>]>,
    ) -> Box<[bool]> {
        let n = inst.module.code.len();
        let mut closed = vec![true; n];
        let mut callers = vec![Vec::new(); n];
        let mut queue = Vec::new();
        for (i, body) in inst.module.code.iter().enumerate() {
            for op in body.code.iter() {
                match *op {
                    Instr::Indirect(..) | Instr::TailIndirect(..) => closed[i] = false,
                    Instr::Call(target) | Instr::TailCall(target) => {
                        match self.wasm_body(inst.funcs[target as usize]) {
                            Some((o, j, _)) if o == owner => callers[j].push(i),
                            Some((o, j, _)) => {
                                let other_closed = staged
                                    .and_then(|s| s.get(o).and_then(|x| x.as_deref()))
                                    .unwrap_or(&self.instances[o].wasm_only_reachable);
                                closed[i] &= other_closed.get(j).copied().unwrap_or(false);
                            }
                            None => closed[i] = false,
                        }
                    }
                    _ => {}
                }
            }
            if !closed[i] {
                queue.push(i);
            }
        }
        while let Some(callee) = queue.pop() {
            for &caller in &callers[callee] {
                if closed[caller] {
                    closed[caller] = false;
                    queue.push(caller);
                }
            }
        }
        closed.into_boxed_slice()
    }
}

impl WasmInstance {
    pub fn jit_module(&self) -> Option<&Arc<dyn WasmJitModule>> {
        self.jit_module.as_ref()
    }
}
