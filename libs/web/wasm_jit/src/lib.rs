//! Optional native execution of validated Makepad WebAssembly modules.
mod lower;
mod runtime;
mod stack;
pub use stack::{emitted_frame_bytes, MAX_JIT_FRAME_BYTES, MAX_JIT_SLOTS};

use makepad_web_wasm::jit::{JitCallOutcome, WasmJitBackend, WasmJitModule};
use makepad_web_wasm::{CompiledModule, Val, WasmError, WasmStore};
use relax_backend::standalone::Emitted;
use relax_session::Options;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

#[derive(Default)]
pub struct WasmJitStats {
    pub code_mappings_created: AtomicU64,
    pub live_code_mappings: AtomicU64,
    pub compiled_funcs: AtomicU64,
    pub declined_funcs: AtomicU64,
    /// Rust-to-native entries, including helper dispatch. Register-to-register native calls stay uninstrumented.
    pub jit_calls: AtomicU64,
    /// Handoffs after JIT dispatch. Host-reachable calls stay in the resumable interpreter.
    pub interpreter_fallbacks: AtomicU64,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct WasmJitStatsSnapshot {
    pub code_mappings_created: u64,
    pub live_code_mappings: u64,
    pub compiled_funcs: u64,
    pub declined_funcs: u64,
    pub jit_calls: u64,
    pub interpreter_fallbacks: u64,
}

#[derive(Default)]
pub struct RelaxWasmJit {
    stats: Arc<WasmJitStats>,
}

impl RelaxWasmJit {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn stats(&self) -> WasmJitStatsSnapshot {
        WasmJitStatsSnapshot {
            code_mappings_created: self.stats.code_mappings_created.load(Ordering::Relaxed),
            live_code_mappings: self.stats.live_code_mappings.load(Ordering::Relaxed),
            compiled_funcs: self.stats.compiled_funcs.load(Ordering::Relaxed),
            declined_funcs: self.stats.declined_funcs.load(Ordering::Relaxed),
            jit_calls: self.stats.jit_calls.load(Ordering::Relaxed),
            interpreter_fallbacks: self.stats.interpreter_fallbacks.load(Ordering::Relaxed),
        }
    }
}

fn options() -> &'static Options {
    static OPTIONS: OnceLock<Options> = OnceLock::new();
    OPTIONS.get_or_init(|| {
        let mut o = Options::from_env();
        o.nan_exact = true;
        o.ra_quick_coalesce = cfg!(target_arch = "aarch64");
        #[cfg(target_arch = "x86_64")]
        {
            o.cpu = relax_backend::x64::detect_cpu(&o);
        }
        o
    })
}

struct Compiled {
    entry: Emitted,
    fast: Option<Emitted>,
    fast_frame_bytes: u32,
    entry_frame_bytes: u32,
    mappings: u64,
    stats: Arc<WasmJitStats>,
}

impl Drop for Compiled {
    fn drop(&mut self) {
        self.stats.live_code_mappings.fetch_sub(self.mappings, Ordering::Relaxed);
    }
}

struct RelaxWasmJitModule {
    module: Arc<CompiledModule>,
    stats: Arc<WasmJitStats>,
    cache: Box<[OnceLock<Option<Compiled>>]>,
    slots: Box<[runtime::JitFuncSlot]>,
}

impl WasmJitBackend for RelaxWasmJit {
    fn compile_module(&self, module: &Arc<CompiledModule>) -> Arc<dyn WasmJitModule> {
        let n = module.defined_funcs().len();
        Arc::new(RelaxWasmJitModule {
            module: module.clone(),
            stats: self.stats.clone(),
            cache: (0..n).map(|_| OnceLock::new()).collect(),
            slots: (0..n).map(|_| runtime::JitFuncSlot::default()).collect(),
        })
    }
}

impl RelaxWasmJitModule {
    fn is_cached(&self, idx: usize) -> bool {
        self.cache.get(idx).and_then(OnceLock::get).is_some()
    }
    fn compiled(&self, idx: usize) -> Option<&Compiled> {
        self.cache
            .get(idx)?
            .get_or_init(|| {
                let code = lower::compile(&self.module, idx, &self.stats);
                if let Some(compiled) = &code {
                    if let Some(fast) = &compiled.fast {
                        self.slots[idx].fast_ptr.store(fast.code.ptr() as usize, Ordering::Relaxed);
                        self.slots[idx].frame_bytes.store(compiled.fast_frame_bytes, Ordering::Release);
                    }
                    self.stats.compiled_funcs.fetch_add(1, Ordering::Relaxed);
                } else {
                    self.stats.declined_funcs.fetch_add(1, Ordering::Relaxed);
                }
                code
            })
            .as_ref()
    }
}

impl WasmJitModule for RelaxWasmJitModule {
    fn has_func(&self, idx: usize) -> bool {
        self.compiled(idx).is_some()
    }
    fn call_func(
        &self,
        store: &mut WasmStore,
        owner: usize,
        idx: usize,
        args: &[Val],
        fuel: &mut u64,
        depth_left: usize,
        value_stack_left: usize,
        allow_growth: &mut dyn FnMut(usize) -> bool,
    ) -> Result<JitCallOutcome, WasmError> {
        let result = runtime::enter(self, store, owner, idx, args, fuel, depth_left, value_stack_left, allow_growth);
        if matches!(result, Ok(JitCallOutcome::FallbackToInterpreter)) {
            self.stats.interpreter_fallbacks.fetch_add(1, Ordering::Relaxed);
        }
        result
    }
}
