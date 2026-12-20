//! Opt-in native baseline execution for Makepad JavaScript.
mod cache;
mod lower;
mod runtime;
mod stack;
mod verify;

pub use stack::{emitted_frame_bytes, MAX_JIT_FRAME_BYTES};

use makepad_js::bytecode::FunctionBytecode;
use makepad_js::error::JsResult;
use makepad_js::jit::{FuncId, JitInstallation, JitPool, JitProfile, JsJitBackend, JsJitFunc};
use makepad_js::{JsContext, JsValue};
use relax_backend::exec::{Code, CodePool, CodeSlice};
use relax_session::Options;
use lower::tier2;
use makepad_js::jit::{Tier2Data, Tier2Profile};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

// Keep each diagnostic counter and its public snapshot field together.
// Counters after `;` exist only in unit tests and stay out of the snapshot.
macro_rules! counters {
    ($( $(#[$doc:meta])* $name:ident, )* $(; $test:ident)*) => {
        #[derive(Default)]
        struct Stats {
            $($name: AtomicU64,)*
            $(#[cfg(test)] $test: AtomicU64,)*
        }

        #[derive(Clone, Copy, Debug, Default)]
        pub struct JsJitStatsSnapshot {
            $($(#[$doc])* pub $name: u64,)*
        }

        impl Stats {
            fn snapshot(&self) -> JsJitStatsSnapshot {
                JsJitStatsSnapshot {
                    $($name: self.$name.load(Relaxed),)*
                }
            }
        }
    };
}

counters! {
    tier2_installs,
    tier2_hits,
    tier2_compile_ns,
    tier2_reuse_ns,
    tier2_deopts,
    /// Total number of specialized call arms in installed images.
    tier2_inlined,
    /// Side exits that materialized at least one virtual frame.
    tier2_inline_deopts,
    tier2_declines,
    tier2_entries,
    /// Successful installations (including imports).
    compiled_funcs,
    /// Successful imports.
    cache_hits,
    /// Imports that also reused the executable pages of a live installation.
    shared_entries,
    /// Time spent compiling and installing misses, including declines.
    compile_ns,
    /// Time spent looking up and installing hits.
    reuse_ns,
    /// Non-executable metadata and machine code held for reuse.
    cache_bytes,
    declined_funcs,
    /// Entries from Rust. Native functions call each other without one.
    jit_calls,
    interpreter_fallbacks,
    helper_stack_bailouts,
    code_mappings_created,
    live_code_mappings,
    mapped_bytes,
    ; data_chains
    ; prefetched_chains
    ; inline_initializers
}

/// Counts per native entry without a locked read-modify-write. Runtimes that
/// share one backend across threads can lose an increment; the counts are
/// diagnostics only.
#[inline]
fn bump(counter: &AtomicU64) {
    counter.store(counter.load(Relaxed).wrapping_add(1), Relaxed);
}

pub struct RelaxJsJit {
    threshold: Option<u32>,
    cache: Arc<Mutex<cache::Cache>>,
    stats: Arc<Stats>,
}

impl Default for RelaxJsJit {
    fn default() -> Self {
        Self { threshold: None, cache: Arc::default(), stats: Arc::default() }
    }
}

impl RelaxJsJit {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn with_threshold(threshold: u32) -> Self {
        Self { threshold: Some(threshold), ..Self::default() }
    }

    pub fn stats(&self) -> JsJitStatsSnapshot {
        self.stats.snapshot()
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

/// Pool ownership never crosses a VM boundary. Only the diagnostic counters
/// and immutable compilation handles are shared by runtimes.
struct NativePool {
    code: RefCell<CodePool>,
    cache: Arc<Mutex<cache::Cache>>,
    mappings: RefCell<std::collections::HashMap<*const verify::Layout, std::rc::Weak<Mapping>>>,
    executing: Cell<u32>,
    requested_threshold: Option<u32>,
    callees: runtime::Callees,
    stats: Arc<Stats>,
}

struct Allocation {
    mapping: Rc<Mapping>,
    owner: std::sync::Weak<Compiled>,
}

/// One slab registration per live image in this heap, even if several
/// realms have installed it. Only the last release retires its slice.
struct Mapping {
    pool: Rc<NativePool>,
    layout: Arc<verify::Layout>,
    slice: CodeSlice,
}

impl Drop for Mapping {
    fn drop(&mut self) {
        self.pool.mappings.borrow_mut().remove(&Arc::as_ptr(&self.layout));
        self.pool.code.borrow_mut().release_func(self.slice.slab_id);
    }
}

impl NativePool {
    fn install(self: &Rc<Self>, image: &cache::Image, active: bool, budget: usize) -> Option<Rc<Mapping>> {
        let key = Arc::as_ptr(&image.layout);
        if let Some(mapping) = self.mappings.borrow().get(&key).and_then(std::rc::Weak::upgrade) {
            self.stats.shared_entries.fetch_add(1, Relaxed);
            return Some(mapping);
        }
        let mut pool = self.code.borrow_mut();
        let before = pool.mapped_bytes();
        let slice = pool.alloc(&image.bytes, active || self.executing.get() != 0, budget)?;
        let added = pool.mapped_bytes() - before;
        if added != 0 {
            self.stats.code_mappings_created.fetch_add(1, Relaxed);
            self.stats.live_code_mappings.fetch_add(1, Relaxed);
            self.stats.mapped_bytes.fetch_add(added as u64, Relaxed);
        }
        drop(pool);
        let mapping = Rc::new(Mapping { pool: self.clone(), layout: image.layout.clone(), slice });
        self.mappings.borrow_mut().insert(key, Rc::downgrade(&mapping));
        Some(mapping)
    }

    /// Charge each installation for its own metadata and only cache an image
    /// after the VM has successfully acquired its executable mapping.
    fn publish(self: &Rc<Self>, func: FuncId, image: Arc<cache::Image>, active: bool,
        remaining: usize, data: Option<Tier2Data>, cache_key: Option<u64>) -> Option<JitInstallation>
    {
        let max_slots = u16::try_from(image.layout.frame_size).ok()?;
        let compiled = Arc::new(Compiled::new(func, &image, &self.stats));
        let budget = remaining.checked_sub(compiled.estimated_bytes())?
            .checked_sub(data.as_ref().map_or(0, Tier2Data::bytes))?;
        let mapping = self.install(&image, active, budget)?;
        let ptr = mapping.slice.ptr;
        let storage = Allocation { mapping, owner: Arc::downgrade(&compiled) };
        let mut native = JitInstallation::new(compiled, Some(Box::new(storage)), ptr, max_slots);
        if let Some(data) = data {
            let arms = image.spec.as_ref()?.arms();
            self.stats.tier2_inlined.fetch_add(arms as u64, Relaxed);
            native.tier2 = Some(Box::new(data));
        } else if self.requested_threshold.is_none() && image.layout.ops.len() <= lower::SHORT_BODY {
            // A backedge or a chain of direct calls can amortize the cost
            // of publishing the interpreter window and binding a new activation.
            use makepad_js::reg_bytecode::Opcode::*;
            native.prefer_window = makepad_js::reg_bytecode::insns(&image.layout.ops).all(|(_, i)|
                !verify::is_back_edge(i.op) && !matches!(i.op, Call | TailCall | ForwardCall | Construct));
        }
        if let Some(hash) = cache_key {
            if let Ok(mut cache) = self.cache.try_lock() {
                cache.insert(hash, image);
                self.stats.cache_bytes.store(cache.bytes as u64, Relaxed);
            }
        }
        Some(native)
    }
}

impl Drop for NativePool {
    fn drop(&mut self) {
        let pool = self.code.get_mut();
        self.stats.live_code_mappings.fetch_sub(pool.mapped_slabs() as u64, Relaxed);
        self.stats.mapped_bytes.fetch_sub(pool.mapped_bytes() as u64, Relaxed);
    }
}

impl JitPool for NativePool {
    fn retry_compile(&self, code: &FunctionBytecode) -> bool {
        verify::eligible(code) && makepad_js::reg_bytecode::sites(&code.ops).all(|s| verify::effects(&s.insn).is_some())
    }

    fn tier2_threshold(&self) -> u16 { if self.requested_threshold == Some(1) { 1 } else { 4 } }

    fn tier2_retry_factor(&self) -> u32 { if self.requested_threshold.is_none() { 8 } else { 2 } }

    fn compile_tier2(self: Rc<Self>, func: FuncId, code: &FunctionBytecode, active: bool, remaining: usize,
        profile: Tier2Profile<'_>) -> Option<JitInstallation>
    {
        let start = Instant::now();
        let mut hit = false;
        let result = (|| {
            if stack::current_native_stack_budget() < stack::MIN_COMPILE_STACK_BYTES { return None; }
            let (layout, flow) = verify::Layout::specialize(code, profile.vm)?;
            let (spec, data, bodies) = tier2::Spec::sample(code, profile, &flow)?;
            let hash = spec.digest(verify::fingerprint(code));
            let cached = self.cache.try_lock().ok().and_then(|mut c| c.get_specialized(hash, code, Some(&spec)));
            hit = cached.is_some();
            let image = match cached {
                Some(image) => image,
                None => Arc::new(tier2::compile(code, layout, flow, spec, bodies, self.tier2_threshold() == 1, profile.vm)?),
            };
            self.publish(func, image, active, remaining, Some(data), (!hit).then_some(hash))
        })();
        let elapsed = start.elapsed().as_nanos() as u64;
        if hit {
            if result.is_some() { self.stats.tier2_hits.fetch_add(1, Relaxed); }
            self.stats.tier2_reuse_ns.fetch_add(elapsed, Relaxed);
        } else {
            self.stats.tier2_compile_ns.fetch_add(elapsed, Relaxed);
        }
        let count = if result.is_some() { &self.stats.tier2_installs } else { &self.stats.tier2_declines };
        count.fetch_add(1, Relaxed);
        result
    }

    fn mapped_bytes(&self) -> usize {
        self.code.borrow().mapped_bytes()
    }

    fn reclaim_retired(&self) {
        if self.executing.get() != 0 { return; }
        let mut pool = self.code.borrow_mut();
        let before = pool.mapped_slabs();
        let bytes = pool.reclaim_retired();
        if bytes != 0 {
            self.stats.live_code_mappings.fetch_sub((before - pool.mapped_slabs()) as u64, Relaxed);
            self.stats.mapped_bytes.fetch_sub(bytes as u64, Relaxed);
        }
    }

    fn compile(self: Rc<Self>, func: FuncId, code: &FunctionBytecode, active: bool, remaining: usize)
        -> Option<JitInstallation>
    {
        self.install_code(func, code, active, remaining, None)
    }

    fn compile_profiled(self: Rc<Self>, func: FuncId, code: &FunctionBytecode, active: bool, remaining: usize,
        profile: JitProfile<'_>) -> Option<JitInstallation>
    {
        self.install_code(func, code, active, remaining, Some(profile))
    }
}

impl NativePool {
    fn install_code(self: Rc<Self>, func: FuncId, code: &FunctionBytecode, active: bool, remaining: usize,
        profile: Option<JitProfile<'_>>) -> Option<JitInstallation>
    {
        let start = Instant::now();
        let mut hit = false;
        let mut compile = || {
            // A busy cache never stalls the page thread. Code generation and
            // executable allocations always run outside the cache lock.
            let hash = verify::fingerprint(code);
            let captured = profile.and_then(JitProfile::captured_locals);
            let cached = self.cache.try_lock().ok().and_then(|mut cache| cache.get(hash, code))
                .filter(|image| image.layout.captured_locals == captured);
            hit = cached.is_some();
            let image = match cached {
                Some(image) => image,
                None => Arc::new(Compiled::lower(code, remaining, profile, captured)?),
            };
            self.publish(func, image, active, remaining, None, (!hit).then_some(hash))
        };
        let result = compile();
        let elapsed = start.elapsed().as_nanos() as u64;
        if hit {
            if result.is_some() { self.stats.cache_hits.fetch_add(1, Relaxed); }
            self.stats.reuse_ns.fetch_add(elapsed, Relaxed);
        } else {
            self.stats.compile_ns.fetch_add(elapsed, Relaxed);
        }
        self.stats.record_compile(result.is_some());
        result
    }
}

impl Stats {
    fn record_compile(&self, compiled: bool) {
        if compiled { &self.compiled_funcs } else { &self.declined_funcs }.fetch_add(1, Relaxed);
    }
}

struct Compiled {
    func: FuncId,
    // Standalone compile_func clients own a mapping. VM installations always
    // use their heap's pool and acquire the matching registration at entry.
    standalone: Option<Code>,
    layout: Arc<verify::Layout>,
    frame_bytes: u32,
    stats: Arc<Stats>,
}

impl Compiled {
    fn new(func: FuncId, image: &cache::Image, stats: &Arc<Stats>) -> Self {
        Self { func, standalone: None, layout: image.layout.clone(), frame_bytes: image.frame_bytes, stats: stats.clone() }
    }

    fn lower(code: &FunctionBytecode, remaining: usize, profile: Option<JitProfile<'_>>, captured: Option<u64>) -> Option<cache::Image> {
        if !cfg!(all(target_pointer_width = "64", any(target_arch = "aarch64", target_arch = "x86_64")))
            || stack::current_native_stack_budget() < stack::MIN_COMPILE_STACK_BYTES {
            return None;
        }
        let (layout, flow) = verify::Layout::analyze(code, captured)?;
        let layout = Arc::new(layout);
        if layout.retained_bytes() > remaining { return None; }
        let lowered = |cells| lower::compile(code, &layout, &flow, cells, profile);
        // Register cells can spill past the frame limit; VM storage cannot.
        let cells = lower::wants_cells(&layout, &flow);
        let (bytes, frame_bytes) = lowered(cells).or_else(|| if cells { lowered(false) } else { None })?;
        Some(cache::Image { spec: None, layout, bytes, frame_bytes })
    }

    fn mapping_size(len: usize) -> usize {
        len.max(1).next_multiple_of(if cfg!(windows) { 65536 } else { 16384 })
    }
}

impl Drop for Compiled {
    fn drop(&mut self) {
        if let Some(code) = &self.standalone {
            self.stats.live_code_mappings.fetch_sub(1, Relaxed);
            self.stats.mapped_bytes.fetch_sub(Self::mapping_size(code.len()) as u64, Relaxed);
        }
    }
}

impl JsJitBackend for RelaxJsJit {
    fn hot_threshold(&self) -> u32 {
        self.threshold.unwrap_or(64)
    }

    fn compile_threshold(&self, code: &FunctionBytecode) -> u32 {
        if let Some(threshold) = self.threshold { return threshold; }
        // Reloads pay only for installation. Cold pages defer compilation
        // until repeated execution can pay for lowering the whole body.
        let hash = verify::fingerprint(code);
        if self.cache.try_lock().is_ok_and(|cache| cache.contains(hash, code)) {
            return self.hot_threshold();
        }
        let words = code.ops.len() as u32;
        // Each call site can save another VM entry once this caller links
        // to native code. A loop can pay for lowering within one invocation.
        use makepad_js::reg_bytecode::Opcode::*;
        let (mut loops, mut calls) = (false, 0u32);
        for (_, i) in makepad_js::reg_bytecode::insns(&code.ops) {
            loops |= verify::is_back_edge(i.op);
            calls += u32::from(matches!(i.op, Call | TailCall | Construct | ForwardCall));
        }
        // Short callbacks can spend more time entering the interpreter
        // from linked callers than running their body. Keep cold setup
        // and functions needing argument snapshots on the longer schedule.
        let minimum = if loops {
            128
        } else if code.calls_inline() && !code.keeps_args() && !code.uses_arguments() {
            words.saturating_mul(32).clamp(512, 2048)
        } else {
            2048
        };
        minimum.max(words.saturating_mul(words) / (1 + calls))
    }

    fn new_pool(&self) -> Option<Rc<dyn JitPool>> {
        Some(Rc::new(NativePool {
            code: RefCell::default(),
            mappings: RefCell::default(),
            cache: self.cache.clone(),
            executing: Cell::new(0),
            requested_threshold: self.threshold,
            callees: Default::default(),
            stats: self.stats.clone(),
        }))
    }

    fn compile_func_with_budget(
        &self,
        func: FuncId,
        code: &FunctionBytecode,
        remaining_bytes: usize,
    ) -> Option<Arc<dyn JsJitFunc>> {
        let compile = || {
            let image = Compiled::lower(code, remaining_bytes, None, None)?;
            let mut compiled = Compiled::new(func, &image, &self.stats);
            let mapped = Compiled::mapping_size(image.bytes.len());
            if compiled.estimated_bytes().checked_add(mapped)? > remaining_bytes { return None; }
            compiled.standalone = Some(Code::new(&image.bytes)?);
            self.stats.code_mappings_created.fetch_add(1, Relaxed);
            self.stats.live_code_mappings.fetch_add(1, Relaxed);
            self.stats.mapped_bytes.fetch_add(mapped as u64, Relaxed);
            Some(Arc::new(compiled) as Arc<dyn JsJitFunc>)
        };
        let result = compile();
        self.stats.record_compile(result.is_some());
        result
    }
}

impl JsJitFunc for Compiled {
    fn estimated_bytes(&self) -> usize {
        use std::mem::size_of;
        self.layout.retained_bytes() + size_of::<verify::Layout>() + size_of::<Self>()
            + size_of::<JitInstallation>() + 4 * size_of::<usize>()
            + self.standalone.as_ref().map_or(size_of::<Allocation>() + size_of::<Mapping>(), |code| Self::mapping_size(code.len()))
    }

    fn matches_bytecode(&self, code: &FunctionBytecode) -> bool {
        self.layout.matches(code)
    }

    fn call(&self, cx: &mut JsContext<'_>, fi: usize, entry_pc: u32) -> JsResult<Option<JsValue>> {
        self.call_with_bounds(cx, fi, entry_pc, stack::current_stack_bounds())
    }

    fn call_with_bounds(
        &self,
        cx: &mut JsContext<'_>,
        fi: usize,
        entry_pc: u32,
        stack_bounds: Option<(usize, usize)>,
    ) -> JsResult<Option<JsValue>> {
        let outcome = runtime::enter_with_bounds(self, cx, fi, entry_pc, stack_bounds);
        if matches!(outcome, Ok(None)) {
            bump(&self.stats.interpreter_fallbacks);
        }
        outcome
    }
}
