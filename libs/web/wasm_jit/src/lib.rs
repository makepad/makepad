//! Optional native execution of validated Makepad WebAssembly modules.
#[cfg(all(target_pointer_width = "64", any(target_os = "linux", target_os = "macos")))]
mod guard;
mod lower;
mod runtime;
mod stack;
pub use stack::{emitted_frame_bytes, MAX_JIT_FRAME_BYTES, MAX_JIT_SLOTS};

use makepad_web_wasm::jit::{JitCallOutcome, WasmJitBackend, WasmJitModule};
use makepad_web_wasm::{CompiledModule, Val, WasmError, WasmStore};
use relax_backend::exec::{CodePool, SLAB_SIZE};
use relax_session::Options;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock, RwLockReadGuard};

/// Protect private linear memories from allocation, including stores running
/// exclusively under the interpreter. This never enables native execution.
#[cfg(all(target_pointer_width = "64", any(target_os = "linux", target_os = "macos")))]
pub fn enable_guard_pages(store: &mut WasmStore) {
    store.set_guard_allocator(guard::allocate);
}

#[derive(Default)]
pub struct WasmJitStats {
    pub code_mappings_created: AtomicU64,
    pub live_code_mappings: AtomicU64,
    pub retired_code_mappings: AtomicU64,
    pub compiled_funcs: AtomicU64,
    pub optimized_funcs: AtomicU64,
    pub declined_funcs: AtomicU64,
    /// Rust-to-native entries, including helper dispatch. Register-to-register native calls stay uninstrumented.
    pub jit_calls: AtomicU64,
    /// Handoffs to interpreted Wasm after JIT dispatch, excluding host suspension.
    pub interpreter_fallbacks: AtomicU64,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct WasmJitStatsSnapshot {
    pub code_mappings_created: u64,
    pub live_code_mappings: u64,
    pub retired_code_mappings: u64,
    pub compiled_funcs: u64,
    pub optimized_funcs: u64,
    pub declined_funcs: u64,
    pub jit_calls: u64,
    pub interpreter_fallbacks: u64,
}

pub struct RelaxWasmJit {
    stats: Arc<WasmJitStats>,
    code_budget: Arc<AtomicUsize>,
}

impl Default for RelaxWasmJit {
    fn default() -> Self {
        Self::with_code_budget(64 * 1024 * 1024)
    }
}

impl RelaxWasmJit {
    pub fn new() -> Self {
        Self::default()
    }
    /// Resident executable bytes per module. A miss can always run in the
    /// interpreter while an earlier native activation pins the cache.
    pub fn with_code_budget(bytes_per_module: usize) -> Self {
        Self { stats: Arc::default(), code_budget: Arc::new(AtomicUsize::new(bytes_per_module)) }
    }
    /// Apply memory pressure to existing modules at their next quiescent
    /// entry. A zero budget releases all mappings without unlinking modules.
    pub fn set_code_budget(&self, bytes_per_module: usize) {
        self.code_budget.store(bytes_per_module, Ordering::Release);
    }
    pub fn stats(&self) -> WasmJitStatsSnapshot {
        WasmJitStatsSnapshot {
            code_mappings_created: self.stats.code_mappings_created.load(Ordering::Relaxed),
            live_code_mappings: self.stats.live_code_mappings.load(Ordering::Relaxed),
            retired_code_mappings: self.stats.retired_code_mappings.load(Ordering::Relaxed),
            compiled_funcs: self.stats.compiled_funcs.load(Ordering::Relaxed),
            optimized_funcs: self.stats.optimized_funcs.load(Ordering::Relaxed),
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

// A body and its optional thunk share one allocation in a pinned epoch.
struct Compiled {
    entry: usize,
    fast: Option<usize>,
    fast_frame_bytes: u32,
    entry_frame_bytes: u32,
    resumes: Vec<ResumePoint>,
}

struct ResumePoint {
    pc: usize,
    live: usize,
    types: Arc<[makepad_web_wasm::ValType]>,
}

#[derive(Default)]
struct Tiers {
    baseline: OnceLock<Option<Compiled>>,
    kernel: OnceLock<Option<Compiled>>,
    heat: AtomicU64,
    last_used: AtomicU64,
}

impl Tiers {
    fn take(&mut self, baseline: bool) {
        if baseline { self.baseline.take(); } else { self.kernel.take(); }
    }
}

#[derive(Default)]
struct Pool {
    code: CodePool,
    // Reverse index of published bodies, avoiding a scan of all module functions.
    members: HashMap<u32, Vec<(usize, bool)>>,
    retry: Vec<(usize, bool)>,
    requested: usize,
}

// SAFETY: CodePool owns OS mappings with no thread affinity. Only their
// immutable executable ranges escape the mutex. Allocations during any
// possible activation skip previously published pages on W^X hosts.
unsafe impl Send for Pool {}

struct RelaxWasmJitModule {
    epoch: RwLock<Epoch>,
    code_budget: Arc<AtomicUsize>,
    stats: Arc<WasmJitStats>,
}

struct Epoch {
    module: Arc<CompiledModule>,
    stats: Arc<WasmJitStats>,
    cache: Box<[Tiers]>,
    slots: Box<[runtime::JitFuncSlot]>,
    pool: Mutex<Pool>,
    entered: AtomicBool,
    pressure: AtomicBool,
    clock: AtomicU64,
    code_budget: usize,
    io_words: usize,
}

impl Drop for Epoch {
    fn drop(&mut self) {
        let pool = self.pool.get_mut().unwrap_or_else(|e| e.into_inner());
        self.stats.live_code_mappings.fetch_sub(pool.code.mapped_slabs() as u64, Ordering::Relaxed);
    }
}

impl WasmJitBackend for RelaxWasmJit {
    fn compile_module(&self, module: &Arc<CompiledModule>) -> Arc<dyn WasmJitModule> {
        let n = module.defined_funcs().len();
        let epoch = Epoch {
            module: module.clone(),
            stats: self.stats.clone(),
            cache: (0..n).map(|_| Tiers::default()).collect(),
            slots: (0..n).map(|_| runtime::JitFuncSlot::default()).collect(),
            pool: Mutex::new(Pool::default()),
            entered: AtomicBool::new(false),
            pressure: AtomicBool::new(false),
            clock: AtomicU64::new(0),
            code_budget: self.code_budget.load(Ordering::Acquire),
            io_words: module.max_io_words(),
        };
        Arc::new(RelaxWasmJitModule {
            epoch: RwLock::new(epoch), code_budget: self.code_budget.clone(), stats: self.stats.clone(),
        })
    }
}

impl RelaxWasmJitModule {
    // Readers include compilation, every native frame (including fast calls),
    // and nested/indirect calls into this module. Never wait for a recursive
    // reader or for an agent blocked in memory.atomic.wait.
    fn pin(&self) -> Option<RwLockReadGuard<'_, Epoch>> {
        let epoch = self.epoch.try_read().ok()?;
        if !epoch.pressure.load(Ordering::Acquire) && self.code_budget.load(Ordering::Acquire) == epoch.code_budget {
            return Some(epoch);
        }
        drop(epoch);
        if let Ok(mut epoch) = self.epoch.try_write() {
            epoch.retire_cold(self.code_budget.load(Ordering::Acquire));
        }
        self.epoch.try_read().ok()
    }
}

impl Epoch {
    fn retire_cold(&mut self, budget: usize) {
        if !self.pressure.swap(false, Ordering::AcqRel) && self.code_budget == budget { return; }
        self.code_budget = budget;
        let pool = self.pool.get_mut().unwrap_or_else(|e| e.into_inner());
        let requested = std::mem::take(&mut pool.requested);
        for (i, baseline) in pool.retry.drain(..) { self.cache[i].take(baseline); }
        let mut slabs = pool.members.iter().map(|(&id, bodies)| {
            let last = bodies.iter().map(|&(i, _)| self.cache[i].last_used.load(Ordering::Relaxed)).max();
            (last, id)
        }).collect::<Vec<_>>();
        slabs.sort_unstable();
        for (_, id) in slabs {
            if pool.code.mapped_bytes() <= self.code_budget.saturating_sub(requested) { break; }
            for (i, baseline) in pool.members.remove(&id).unwrap() {
                self.cache[i].take(baseline);
                if !baseline {
                    self.slots[i] = runtime::JitFuncSlot::default();
                    self.cache[i].heat.store(0, Ordering::Relaxed);
                }
                pool.code.release_func(id);
            }
            // Exclusive access guarantees no thread can return into retired
            // code or have observed a fast pointer before its invalidation.
            pool.code.reclaim_retired();
            self.stats.live_code_mappings.fetch_sub(1, Ordering::Relaxed);
            self.stats.retired_code_mappings.fetch_add(1, Ordering::Relaxed);
        }
    }
    fn is_cached(&self, idx: usize) -> bool {
        self.cache.get(idx).is_some_and(|t| t.baseline.get().is_some() || matches!(t.kernel.get(), Some(Some(_))))
    }
    fn before_entry(&self) {
        // Ahead-of-time queries may pack the last partial page until the
        // first call. Serialize that transition with any in-flight publish.
        if !self.entered.load(Ordering::Acquire) {
            let _guard = self.pool.lock().unwrap_or_else(|e| e.into_inner());
            self.entered.store(true, Ordering::Release);
        }
    }
    fn install(&self, idx: usize, baseline: bool, bytes: &[u8]) -> Option<usize> {
        let mut pool = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        let before = pool.code.mapped_slabs();
        let remaining = self.code_budget.saturating_sub(pool.code.mapped_bytes());
        let may_execute = self.entered.load(Ordering::Relaxed);
        let Some(slice) = pool.code.alloc(bytes, may_execute, remaining) else {
            let requested = bytes.len().max(SLAB_SIZE);
            pool.retry.push((idx, baseline));
            if requested <= self.code_budget {
                // A new mapping also needs page rounding, which can vary by host.
                pool.requested = pool.requested.max(requested.max(remaining.saturating_add(1)));
                self.pressure.store(true, Ordering::Release);
            }
            return None;
        };
        pool.members.entry(slice.slab_id).or_default().push((idx, baseline));
        if pool.code.mapped_slabs() != before {
            self.stats.code_mappings_created.fetch_add(1, Ordering::Relaxed);
            self.stats.live_code_mappings.fetch_add(1, Ordering::Relaxed);
        }
        Some(slice.ptr as usize)
    }
    fn compiled(&self, idx: usize, can_promote: bool) -> Option<&Compiled> {
        if self.code_budget < SLAB_SIZE { return None; }
        let tiers = self.cache.get(idx)?;
        tiers.last_used.store(self.clock.fetch_add(1, Ordering::Relaxed), Ordering::Relaxed);
        if let Some(Some(kernel)) = tiers.kernel.get() { return Some(kernel); }
        let base = tiers.baseline.get_or_init(|| {
            let code = lower::compile(self, idx, true);
            let counter = if code.is_some() { &self.stats.compiled_funcs } else { &self.stats.declined_funcs };
            counter.fetch_add(1, Ordering::Relaxed);
            code
        }).as_ref()?;
        // Until promotion calls enter via dispatch, which also accounts for
        // backedges using the fuel already billed by the baseline body.
        if let Some(kernel) = tiers.kernel.get() { return Some(kernel.as_ref().unwrap_or(base)); }
        if !can_promote || tiers.heat.fetch_add(1, Ordering::Relaxed) < 31 { return Some(base); }
        let kernel = tiers.kernel.get_or_init(|| {
            let code = lower::compile(self, idx, false)?;
            // Generated code calls through a slot without `sync_published`: only the thread that
            // runs the module's one store promotes, and one that gets the store later comes in
            // through `call_entry`.
            if let Some(ptr) = code.fast {
                self.slots[idx].fast_ptr.store(ptr, Ordering::Relaxed);
                self.slots[idx].frame_bytes.store(code.fast_frame_bytes, Ordering::Release);
            }
            self.stats.optimized_funcs.fetch_add(1, Ordering::Relaxed);
            Some(code)
        });
        Some(kernel.as_ref().unwrap_or(base))
    }
}

impl WasmJitModule for RelaxWasmJitModule {
    fn has_func(&self, idx: usize) -> bool {
        self.pin().is_some_and(|epoch| epoch.compiled(idx, false).is_some())
    }
    fn resume_func(&self, store: &mut WasmStore, owner: usize, idx: usize, pc: usize, values: &[Val],
        fuel: &mut u64, depth: usize, limit: usize, growth: &mut dyn FnMut(usize) -> bool) -> Result<JitCallOutcome, WasmError> {
        runtime::enter(self, store, owner, idx, pc, values, fuel, depth, limit, growth)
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
        let result = runtime::enter(self, store, owner, idx, 0, args, fuel, depth_left, value_stack_left, allow_growth);
        if matches!(result, Ok(JitCallOutcome::FallbackToInterpreter)) {
            self.stats.interpreter_fallbacks.fetch_add(1, Ordering::Relaxed);
        }
        result
    }
}
