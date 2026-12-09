//! Opt-in native baseline execution for Makepad JavaScript.
mod lower;
mod runtime;
mod stack;
mod verify;

pub use stack::{emitted_frame_bytes, MAX_JIT_FRAME_BYTES};

use makepad_js::bytecode::FunctionBytecode;
use makepad_js::error::JsResult;
use makepad_js::jit::{FuncId, JsJitBackend, JsJitFunc};
use makepad_js::{JsContext, JsValue};
use relax_backend::exec::Code;
use relax_session::Options;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, OnceLock};

#[derive(Default)]
struct Stats {
    compiled_funcs: AtomicU64,
    declined_funcs: AtomicU64,
    jit_calls: AtomicU64,
    interpreter_fallbacks: AtomicU64,
    helper_stack_bailouts: AtomicU64,
    code_mappings_created: AtomicU64,
    live_code_mappings: AtomicU64,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct JsJitStatsSnapshot {
    pub compiled_funcs: u64,
    pub declined_funcs: u64,
    pub jit_calls: u64,
    pub interpreter_fallbacks: u64,
    pub helper_stack_bailouts: u64,
    pub code_mappings_created: u64,
    pub live_code_mappings: u64,
}

pub struct RelaxJsJit {
    threshold: u32,
    stats: Arc<Stats>,
}

impl Default for RelaxJsJit {
    fn default() -> Self {
        Self::with_threshold(32)
    }
}

impl RelaxJsJit {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn with_threshold(threshold: u32) -> Self {
        Self { threshold, stats: Arc::default() }
    }

    pub fn stats(&self) -> JsJitStatsSnapshot {
        JsJitStatsSnapshot {
            compiled_funcs: self.stats.compiled_funcs.load(Relaxed),
            declined_funcs: self.stats.declined_funcs.load(Relaxed),
            jit_calls: self.stats.jit_calls.load(Relaxed),
            interpreter_fallbacks: self.stats.interpreter_fallbacks.load(Relaxed),
            helper_stack_bailouts: self.stats.helper_stack_bailouts.load(Relaxed),
            code_mappings_created: self.stats.code_mappings_created.load(Relaxed),
            live_code_mappings: self.stats.live_code_mappings.load(Relaxed),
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
    func: FuncId,
    entry: Code,
    layout: verify::Layout,
    frame_bytes: u32,
    stats: Arc<Stats>,
}

impl Compiled {
    fn retained_bytes(layout: &verify::Layout, code_len: usize) -> usize {
        // Match the mapping granularity in relax_backend::exec::Code::new.
        let unit = if cfg!(windows) { 65536 } else { 16384 };
        code_len.max(1).next_multiple_of(unit)
            + layout.retained_bytes()
            + std::mem::size_of::<Self>()
            + 2 * std::mem::size_of::<usize>()
    }
}

impl Drop for Compiled {
    fn drop(&mut self) {
        self.stats.live_code_mappings.fetch_sub(1, Relaxed);
    }
}

impl JsJitBackend for RelaxJsJit {
    fn hot_threshold(&self) -> u32 {
        self.threshold
    }
    fn compile_func_with_budget(
        &self,
        func: FuncId,
        code: &FunctionBytecode,
        remaining_bytes: usize,
    ) -> Option<Arc<dyn JsJitFunc>> {
        let compile = || {
            if !cfg!(all(target_pointer_width = "64", any(target_arch = "aarch64", target_arch = "x86_64"))) {
                return None;
            }
            if stack::current_native_stack_budget() < stack::MIN_COMPILE_STACK_BYTES {
                return None;
            }
            let layout = verify::Layout::verify(code)?;
            if Compiled::retained_bytes(&layout, 1) > remaining_bytes {
                return None;
            }
            let bytes = lower::compile(code, &layout)?;
            let frame_bytes = stack::frame_bytes(&bytes)?;
            if frame_bytes > MAX_JIT_FRAME_BYTES || Compiled::retained_bytes(&layout, bytes.len()) > remaining_bytes {
                return None;
            }
            let entry = Code::new(&bytes)?;
            self.stats.code_mappings_created.fetch_add(1, Relaxed);
            self.stats.live_code_mappings.fetch_add(1, Relaxed);
            Some(Arc::new(Compiled { func, entry, frame_bytes, layout, stats: self.stats.clone() })
                as Arc<dyn JsJitFunc>)
        };
        let f = compile();
        if f.is_some() { &self.stats.compiled_funcs } else { &self.stats.declined_funcs }.fetch_add(1, Relaxed);
        f
    }
}

impl JsJitFunc for Compiled {
    fn estimated_bytes(&self) -> usize {
        Self::retained_bytes(&self.layout, self.entry.len())
    }

    fn matches_bytecode(&self, code: &FunctionBytecode) -> bool {
        self.layout.matches(code)
    }

    fn call(&self, cx: &mut JsContext<'_>, fi: usize, entry_pc: u32) -> JsResult<Option<JsValue>> {
        let outcome = runtime::enter(self, cx, fi, entry_pc);
        if matches!(outcome, Ok(None)) {
            self.stats.interpreter_fallbacks.fetch_add(1, Relaxed);
        }
        outcome
    }
}
