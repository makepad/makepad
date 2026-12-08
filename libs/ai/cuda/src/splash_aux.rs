//! Sequence, sampling, RoFormer, Whisper encoder, Kokoro, RIFE, TripoSplat
//! and Pixal3D kernels compiled from Splash into the CUDA primary context.
//!
//! The kernels keep the arithmetic order of the CUDA C++ kernels they
//! replace, so results agree bit for bit wherever those used rounded
//! intrinsics. Every entry point returns the same CUDA status codes for the
//! same invalid or empty arguments.
use crate::ptx_driver::{current_device_ordinal, stream_is_capturing, PtxArgs, PtxDevice, PtxModule};
use crate::ptx_library::Library;
use crate::{cudaError_t, cudaStream_t};
use std::cell::RefCell;
use std::collections::{hash_map::Entry, HashMap};
use std::ffi::c_void;
use std::sync::{Arc, Mutex, OnceLock};

pub const AUX_SPLASH_SOURCES: &[(&str, &str)] = &[
    ("kernels/splash/sequence_sampling.splash", include_str!("../kernels/splash/sequence_sampling.splash")),
    ("kernels/splash/roformer.splash", include_str!("../kernels/splash/roformer.splash")),
    ("kernels/splash/model_ops.splash", include_str!("../kernels/splash/model_ops.splash")),
];

pub(crate) type Constants = &'static [(&'static str, u32)];
type Sources = &'static [(&'static str, &'static str)];
type ModuleKey = (&'static str, Constants);

thread_local! {
    // One compiler per source set and thread; the script VM is not Send.
    static COMPILERS: RefCell<HashMap<usize, Library>> = RefCell::new(HashMap::new());
}

/// The PTX modules of one set of Splash documents, per device.
pub(crate) struct Kernels {
    label: &'static str,
    sources: Sources,
    devices: OnceLock<Mutex<HashMap<i32, Arc<DeviceCache>>>>,
}

pub(crate) struct DeviceCache {
    pub(crate) device: Arc<PtxDevice>,
    sources: Sources,
    modules: Mutex<HashMap<ModuleKey, Arc<PtxModule>>>,
}

impl Kernels {
    pub(crate) const fn new(label: &'static str, sources: Sources) -> Self {
        Self { label, sources, devices: OnceLock::new() }
    }

    pub(crate) fn device(&self, ordinal: i32) -> Result<Arc<DeviceCache>, String> {
        let mut devices = self.devices.get_or_init(Mutex::default).lock().unwrap_or_else(|e| e.into_inner());
        Ok(match devices.entry(ordinal) {
            Entry::Occupied(entry) => entry.get().clone(),
            Entry::Vacant(entry) => entry
                .insert(Arc::new(DeviceCache {
                    device: PtxDevice::primary(ordinal)?,
                    sources: self.sources,
                    modules: Mutex::default(),
                }))
                .clone(),
        })
    }

    pub(crate) fn current(&self) -> Result<Arc<DeviceCache>, String> {
        self.device(current_device_ordinal()?)
    }

    /// Maps a result to a CUDA status: the code a driver error names, else
    /// 999 (`cudaErrorUnknown`).
    pub(crate) fn status(&self, result: Result<(), String>) -> cudaError_t {
        match result {
            Ok(()) => 0,
            Err(error) => {
                eprintln!("Splash CUDA {}: {error}", self.label);
                error
                    .split_once("CUDA ")
                    .and_then(|(_, s)| s.split_whitespace().next()?.parse().ok())
                    .unwrap_or(999)
            }
        }
    }

    /// Runs `body` on the current device's cache and maps its result.
    pub(crate) fn run(&self, body: impl FnOnce(&DeviceCache) -> Result<(), String>) -> cudaError_t {
        self.status(self.current().and_then(|cache| body(&cache)))
    }
}

impl DeviceCache {
    /// The module of `name` with `constants`, compiled and loaded on first use.
    /// A first use while `stream` is capturing a graph is CUDA error 900:
    /// compiling there would break the capture, so callers preload first.
    pub(crate) fn module(&self, name: &'static str, constants: Constants, stream: cudaStream_t)
        -> Result<Arc<PtxModule>, String>
    {
        let key = (name, constants);
        let cache = || self.modules.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(module) = cache().get(&key).cloned() {
            return Ok(module);
        }
        let capturing = match stream_is_capturing(stream) {
            Err(error) if error.starts_with("cuStreamIsCapturing: CUDA 201 ") => {
                self.device.make_current()?;
                stream_is_capturing(stream)?
            }
            other => other?,
        };
        if capturing {
            return Err(format!("CUDA 900 {name}: missing PTX module during CUDA graph capture; preload the kernel before capture"));
        }
        let sources = self.sources;
        let compiled = COMPILERS.with_borrow_mut(|compilers| {
            let compiler = match compilers.entry(sources.as_ptr() as usize) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(entry) => entry.insert(Library::new(sources)?),
            };
            compiler.compile_constants(name, self.device.arch, constants)
        })?;
        let module = Arc::new(self.device.load_ptx(name, &compiled)?);
        Ok(cache().entry(key).or_insert(module).clone())
    }

    /// Launches `module` with the arguments `args` writes.
    pub(crate) fn launch(&self, module: &PtxModule, grid: [u32; 3], stream: cudaStream_t,
        args: impl for<'m> FnOnce(PtxArgs<'m>) -> PtxArgs<'m>) -> Result<(), String>
    {
        if grid.contains(&0) {
            return Ok(());
        }
        let args = args(module.args());
        unsafe { module.launch(&args, grid, stream) }
    }

    /// Resolves and launches `name` with `constants`.
    pub(crate) fn dispatch(&self, name: &'static str, constants: Constants, grid: [u32; 3], stream: cudaStream_t,
        args: impl for<'m> FnOnce(PtxArgs<'m>) -> PtxArgs<'m>) -> Result<(), String>
    {
        let module = self.module(name, constants, stream)?;
        self.launch(&module, grid, stream, args)
    }
}

pub(crate) static AUX: Kernels = Kernels::new("aux", AUX_SPLASH_SOURCES);

use crate::launch_profile::Guard as ProfileGuard;

macro_rules! flag {
    ($name:literal) => {
        [&[($name, 0)], &[($name, 1)]]
    };
}
const HAS_UPDATE: [Constants; 2] = flag!("has_update");
const CACHE_BF16: [Constants; 2] = flag!("cache_bf16");
const HAS_UNCOND: [Constants; 2] = flag!("has_uncond");
const HAS_PREV: [Constants; 2] = flag!("has_prev");
const HAS_BIAS_STRIDE2: [[Constants; 2]; 2] = [
    [&[("has_bias", 0), ("stride2", 0)], &[("has_bias", 0), ("stride2", 1)]],
    [&[("has_bias", 1), ("stride2", 0)], &[("has_bias", 1), ("stride2", 1)]],
];

fn aligned16(pointers: &[*const c_void]) -> bool {
    pointers.iter().all(|p| *p as usize & 15 == 0)
}

/// Every kernel of this module and each of its specialisations.
pub fn aux_kernel_variants() -> Vec<(&'static str, Constants)> {
    let mut all: Vec<(&'static str, Constants)> = Vec::new();
    for name in ["seq_add_rms_norm_256", "seq_add_rms_norm_1024"] {
        all.extend(HAS_UPDATE.map(|c| (name, c)));
    }
    for name in ["seq_qk_rms_norm_rope_cache_256", "seq_qk_rms_norm_rope_cache_1024"] {
        all.extend(CACHE_BF16.map(|c| (name, c)));
    }
    all.extend(HAS_UNCOND.map(|c| ("sample_prepare", c)));
    all.extend(HAS_PREV.map(|c| ("mkko_lstm_step", c)));
    all.extend(HAS_BIAS_STRIDE2.iter().flatten().map(|&c| ("rife_conv_transpose2d", c)));
    for name in [
        "seq_qkv_rms_rope_bf16_256", "seq_qkv_rms_rope_bf16_1024", "seq_increment_u32",
        "seq_add_row_position", "seq_scaled_sub_bf16", "seq_conv1d_im2col_f16", "gather_rows_bf16_f32",
        "sample_merge", "sample_greedy", "sample_finish", "sample_history_push",
        "roformer_attn_f32_32", "roformer_attn_f32_64", "roformer_attn_f32_72",
        "roformer_attn_f32_tiled_32", "roformer_attn_f32_tiled_64", "roformer_attn_f32_tiled_72",
        "roformer_rope_normal_f32",
        "mkwe_layer_norm", "mkwe_bias", "mkwe_bias_gelu", "mkwe_residual_add", "mkwe_softmax",
        "mkko_conv1d", "mkko_lstm_input",
        "rife_warp", "rife_res_conv", "rife_scale", "rife_fill", "rife_merge_rgb8", "rife_merge_rgb8_vec4",
        "splat_repo3d_tables_32", "splat_repo3d_tables_64",
        "splat_rope_pairs_per_head_32", "splat_rope_pairs_per_head_64",
        "pixal_naf_sample", "pixal_naf_sample_large", "pixal_pool", "pixal_rope",
    ] {
        all.push((name, &[]));
    }
    all
}

/// Compiles and loads every variant, so a graph capture never meets a first
/// compile.
pub fn preload_aux_kernels(ordinal: i32) -> Result<(), String> {
    let cache = AUX.device(ordinal)?;
    for (name, constants) in aux_kernel_variants() {
        cache.module(name, constants, std::ptr::null_mut())?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Sequence operations and row gathers.

/// `residual = x + update` (or `x`), `normed = rms_norm(residual) * weight`.
/// `update` may be null.
pub unsafe fn add_rms_norm_into_f32(
    x: *const f32, update: *const f32, weight: *const f32, residual: *mut f32, normed: *mut f32,
    rows: u32, cols: u32, eps: f32, stream: cudaStream_t,
) -> cudaError_t {
    if rows == 0 || cols == 0 { return 1 }
    let has_update = !update.is_null();
    let name = if cols < 1024 { "seq_add_rms_norm_256" } else { "seq_add_rms_norm_1024" };
    AUX.run(|cache| {
        let module = cache.module(name, HAS_UPDATE[usize::from(has_update)], stream)?;
        let _profile = ProfileGuard::start(c"add_rms_norm", stream, rows, cols);
        cache.launch(&module, [rows, 1, 1], stream, |a| {
            a.buffer("x", x as u64).buffer("update", if has_update { update as u64 } else { x as u64 })
                .buffer("weight", weight as u64).buffer("residual", residual as u64)
                .buffer("normed", normed as u64).u32("cols", cols).f32("eps", eps)
        })
    })
}

#[allow(clippy::too_many_arguments)]
unsafe fn qk_rms_norm_rope_cache(
    bf16: bool, qkv: *const f32, q_weight: *const f32, k_weight: *const f32, cos: *const f32, sin: *const f32,
    position: *const u32, query: *mut f32, key_cache: *mut c_void, value_cache: *mut c_void,
    heads: u32, kv_heads: u32, head_dim: u32, capacity: u32, table_rows: u32, eps: f32, stream: cudaStream_t,
) -> cudaError_t {
    if heads == 0 || kv_heads == 0 || head_dim == 0 || head_dim % 2 != 0 || capacity == 0 || table_rows == 0 {
        return 1
    }
    let Some(groups) = heads.checked_add(kv_heads) else { return 1 };
    let name = if head_dim < 1024 { "seq_qk_rms_norm_rope_cache_256" } else { "seq_qk_rms_norm_rope_cache_1024" };
    let label = if bf16 { c"qk_norm_rope_cache_bf16" } else { c"qk_norm_rope_cache" };
    AUX.run(|cache| {
        let module = cache.module(name, CACHE_BF16[usize::from(bf16)], stream)?;
        let _profile = ProfileGuard::start(label, stream, groups, head_dim);
        cache.launch(&module, [groups, 1, 1], stream, |a| {
            a.buffer("qkv", qkv as u64).buffer("q_weight", q_weight as u64).buffer("k_weight", k_weight as u64)
                .buffer("cos_table", cos as u64).buffer("sin_table", sin as u64)
                .buffer("position", position as u64).buffer("query", query as u64)
                .buffer("key_cache", key_cache as u64).buffer("value_cache", value_cache as u64)
                .buffer("key_bf16", key_cache as u64).buffer("value_bf16", value_cache as u64)
                .u32("heads", heads).u32("kv_heads", kv_heads).u32("head_dim", head_dim)
                .u32("capacity", capacity).u32("table_rows", table_rows).f32("eps", eps)
        })
    })
}

/// One token's packed [q | k | v]: RMS-normed, rotated Q into `query` and
/// K/V into the f32 caches at the device `position`.
#[allow(clippy::too_many_arguments)]
pub unsafe fn qk_rms_norm_rope_cache_f32(
    qkv: *const f32, q_weight: *const f32, k_weight: *const f32, cos: *const f32, sin: *const f32,
    position: *const u32, query: *mut f32, key_cache: *mut f32, value_cache: *mut f32,
    heads: u32, kv_heads: u32, head_dim: u32, capacity: u32, table_rows: u32, eps: f32, stream: cudaStream_t,
) -> cudaError_t {
    unsafe {
        qk_rms_norm_rope_cache(false, qkv, q_weight, k_weight, cos, sin, position, query, key_cache.cast(),
            value_cache.cast(), heads, kv_heads, head_dim, capacity, table_rows, eps, stream)
    }
}

/// [`qk_rms_norm_rope_cache_f32`] with bf16 K/V caches.
#[allow(clippy::too_many_arguments)]
pub unsafe fn qk_rms_norm_rope_cache_bf16(
    qkv: *const f32, q_weight: *const f32, k_weight: *const f32, cos: *const f32, sin: *const f32,
    position: *const u32, query: *mut f32, key_cache: *mut u16, value_cache: *mut u16,
    heads: u32, kv_heads: u32, head_dim: u32, capacity: u32, table_rows: u32, eps: f32, stream: cudaStream_t,
) -> cudaError_t {
    unsafe {
        qk_rms_norm_rope_cache(true, qkv, q_weight, k_weight, cos, sin, position, query, key_cache.cast(),
            value_cache.cast(), heads, kv_heads, head_dim, capacity, table_rows, eps, stream)
    }
}

/// `values[i] += amount` on device.
pub unsafe fn increment_u32(values: *mut u32, count: u32, amount: u32, stream: cudaStream_t) -> cudaError_t {
    if count == 0 { return 1 }
    AUX.run(|cache| {
        let module = cache.module("seq_increment_u32", &[], stream)?;
        let _profile = ProfileGuard::start(c"increment", stream, count, 1);
        cache.launch(&module, [count.div_ceil(256), 1, 1], stream, |a| {
            a.buffer("values", values as u64).u32("count", count).u32("amount", amount)
        })
    })
}

/// Packed Q|K|V rows to RMS-normed, rotated bf16 Q/K and bf16 V; key rows
/// land `kv_offset` rows into the caches.
#[allow(clippy::too_many_arguments)]
pub unsafe fn qkv_rms_rope_into_bf16(
    qkv: *const f32, qw: *const f32, kw: *const f32, cos: *const f32, sin: *const f32,
    q: *mut u16, k: *mut u16, v: *mut u16, rows: u32, heads: u32, kv_heads: u32, dim: u32, kv_offset: u32,
    eps: f32, stream: cudaStream_t,
) -> cudaError_t {
    if rows == 0 || heads == 0 || kv_heads == 0 || dim == 0 || dim % 2 != 0 { return 1 }
    let Some(groups) = heads.checked_add(kv_heads).filter(|&g| g <= 65535) else { return 1 };
    let name = if dim < 1024 { "seq_qkv_rms_rope_bf16_256" } else { "seq_qkv_rms_rope_bf16_1024" };
    AUX.run(|cache| {
        cache.dispatch(name, &[], [rows, groups, 1], stream, |a| {
            a.buffer("qkv", qkv as u64).buffer("qw", qw as u64).buffer("kw", kw as u64)
                .buffer("cos_table", cos as u64).buffer("sin_table", sin as u64)
                .buffer("q", q as u64).buffer("k", k as u64).buffer("v", v as u64)
                .u32("heads", heads).u32("kv_heads", kv_heads).u32("dim", dim)
                .u32("kv_offset", kv_offset).f32("eps", eps)
        })
    })
}

/// `out = x + row[col] + position`, element by element.
pub unsafe fn add_row_position_into_f32(
    x: *const f32, row: *const f32, position: *const f32, out: *mut f32, rows: u32, cols: u32,
    stream: cudaStream_t,
) -> cudaError_t {
    if rows == 0 || cols == 0 { return 1 }
    let aligned = cols % 4 == 0 && aligned16(&[x.cast(), row.cast(), position.cast(), out.cast_const().cast()]);
    let per_group = if aligned { 1024 } else { 256 };
    AUX.run(|cache| {
        cache.dispatch("seq_add_row_position", &[], [cols.div_ceil(per_group), rows.min(65535), 1], stream, |a| {
            a.buffer("x", x as u64).buffer("x4", x as u64).buffer("row", row as u64).buffer("row4", row as u64)
                .buffer("position", position as u64).buffer("position4", position as u64)
                .buffer("out", out as u64).buffer("out4", out as u64)
                .u32("rows", rows).u32("cols", cols).u32("aligned4", u32::from(aligned))
        })
    })
}

/// `out = bf16(state - bf16(bf16(velocity) * step))`, keeping non-finite values.
pub unsafe fn scaled_sub_into_bf16_f32(
    state: *const f32, velocity: *const f32, out: *mut f32, n: u32, step: f32, stream: cudaStream_t,
) -> cudaError_t {
    if n == 0 { return 1 }
    let aligned = aligned16(&[state.cast(), velocity.cast(), out.cast_const().cast()]);
    AUX.run(|cache| {
        cache.dispatch("seq_scaled_sub_bf16", &[], [n.div_ceil(1024), 1, 1], stream, |a| {
            a.buffer("state", state as u64).buffer("state4", state as u64)
                .buffer("velocity", velocity as u64).buffer("velocity4", velocity as u64)
                .buffer("out", out as u64).buffer("out4", out as u64)
                .u32("n", n).f32("step", step).u32("aligned4", u32::from(aligned))
        })
    })
}

/// Time-major f16 im2col, `[time, tap, channel]`, zero padded.
#[allow(clippy::too_many_arguments)]
pub unsafe fn conv1d_im2col_f16(
    x: *const f32, col: *mut u16, len: u32, out_len: u32, channels: u32, taps: u32, dilation: u32,
    padding: u32, stream: cudaStream_t,
) -> cudaError_t {
    if out_len == 0 || channels == 0 || len == 0 || taps == 0 || dilation == 0 { return 1 }
    let groups = channels.div_ceil(256);
    if groups > 65535 { return 1 }
    AUX.run(|cache| {
        cache.dispatch("seq_conv1d_im2col_f16", &[], [out_len, groups, 1], stream, |a| {
            a.buffer("x", x as u64).buffer("col", col as u64).u32("len", len).u32("channels", channels)
                .u32("taps", taps).u32("dilation", dilation).u32("padding", padding)
        })
    })
}

/// Rows of a bf16 table, gathered to f32 by device indices. An index out of
/// range yields a NaN row.
pub unsafe fn gather_rows_bf16_f32(
    table: *const u16, indices: *const u32, out: *mut f32, table_rows: u32, cols: u32, count: u32,
    stream: cudaStream_t,
) -> cudaError_t {
    if table.is_null() || indices.is_null() || out.is_null() || table_rows == 0 || cols == 0 || count == 0 {
        return 1
    }
    let aligned = cols % 8 == 0 && table as usize & 15 == 0 && out as usize & 15 == 0;
    AUX.run(|cache| {
        let module = cache.module("gather_rows_bf16_f32", &[], stream)?;
        let _profile = ProfileGuard::start(c"gather_bf16", stream, count, cols);
        cache.launch(&module, [count, 1, 1], stream, |a| {
            a.buffer("table", table as u64).buffer("table4", table as u64).buffer("indices", indices as u64)
                .buffer("out", out as u64).buffer("out4", out as u64)
                .u32("table_rows", table_rows).u32("cols", cols).u32("aligned", u32::from(aligned))
        })
    })
}

// ---------------------------------------------------------------------------
// Sampling.

/// Generic windowed categorical sampler parameters; the layout is shared
/// with every caller of [`sample_top_k_top_p_f32`].
pub use crate::launch::GpuSamplingParams;

/// Accepts the previous draw into the repetition window.
#[allow(clippy::too_many_arguments)]
pub unsafe fn sample_history_push(
    counts: *mut u32, history: *mut u32, state: *mut u32, token: *const u32, n: u32, vocab_start: u32,
    window: u32, stream: cudaStream_t,
) -> cudaError_t {
    if window == 0 { return 0 }
    AUX.run(|cache| {
        let module = cache.module("sample_history_push", &[], stream)?;
        let _profile = ProfileGuard::start(c"sampler.history", stream, 1, window);
        cache.launch(&module, [1, 1, 1], stream, |a| {
            a.buffer("counts", counts as u64).buffer("history", history as u64).buffer("state", state as u64)
                .buffer("token", token as u64).u32("n", n).u32("vocab_start", vocab_start).u32("window", window)
        })
    })
}

/// Device top-k / top-p sampling over `n` logits. `workspace` holds five
/// `n`-word planes; `params` is a host pointer.
#[allow(clippy::too_many_arguments)]
pub unsafe fn sample_top_k_top_p_f32(
    logits: *const f32, unconditional: *const f32, allowed: *const u32, counts: *const u32,
    state: *mut u32, out: *mut u32, workspace: *mut f32, n: u32, params: *const GpuSamplingParams,
    stream: cudaStream_t,
) -> cudaError_t {
    if n == 0 || params.is_null() { return 1 }
    let p = unsafe { *params };
    let has_uncond = !unconditional.is_null();
    let plane = u64::from(n) * 4;
    let original = workspace as u64;
    let (mut a, mut b) = (original + plane, original + 2 * plane);
    let (mut ai, mut bi) = (original + 3 * plane, original + 4 * plane);
    let blocks = n.div_ceil(256);
    AUX.run(|cache| {
        // Resolve every module before the first enqueue.
        let prepare = cache.module("sample_prepare", HAS_UNCOND[usize::from(has_uncond)], stream)?;
        let greedy = cache.module("sample_greedy", &[], stream)?;
        let merge = cache.module("sample_merge", &[], stream)?;
        let finish = cache.module("sample_finish", &[], stream)?;
        {
            let _profile = ProfileGuard::start(c"sampler.prepare", stream, 1, n);
            cache.launch(&prepare, [blocks, 1, 1], stream, |x| {
                x.buffer("logits", logits as u64)
                    .buffer("unconditional", if has_uncond { unconditional as u64 } else { logits as u64 })
                    .buffer("allowed", allowed as u64).buffer("counts", counts as u64)
                    .buffer("state", state as u64).buffer("original", original).buffer("sorted", a)
                    .buffer("ids", ai).u32("n", n).u32("vocab_start", p.vocab_start)
                    .u32("end_token", p.end_token).u32("min_tokens", p.min_tokens)
                    .u32("round_bf16", p.round_logits_bf16).f32("temperature", p.temperature)
                    .f32("repetition_penalty", p.repetition_penalty).f32("guidance", p.guidance)
            })?;
        }
        if p.temperature == 0.0 {
            let _profile = ProfileGuard::start(c"sampler.greedy", stream, 1, n);
            return cache.launch(&greedy, [1, 1, 1], stream, |x| {
                x.buffer("tiles", a).buffer("ids", ai).buffer("state", state as u64).buffer("out", out as u64)
                    .u32("n", n).u32("vocab_start", p.vocab_start)
            });
        }
        let mut run = 256u32;
        while run < n {
            let _profile = ProfileGuard::start(c"sampler.merge", stream, 1, n);
            cache.launch(&merge, [blocks, 1, 1], stream, |x| {
                x.buffer("input", a).buffer("ids", ai).buffer("output", b).buffer("out_ids", bi)
                    .u32("n", n).u32("run", run).u32("run_shift", run.trailing_zeros())
            })?;
            std::mem::swap(&mut a, &mut b);
            std::mem::swap(&mut ai, &mut bi);
            run = match run.checked_mul(2) { Some(r) => r, None => break };
        }
        let _profile = ProfileGuard::start(c"sampler.finish", stream, 1, n);
        cache.launch(&finish, [1, 1, 1], stream, |x| {
            x.buffer("sorted", a).buffer("ids", ai).buffer("weights", original).buffer("state", state as u64)
                .buffer("out", out as u64).u32("n", n).u32("vocab_start", p.vocab_start)
                .u32("top_k", p.top_k).u32("keep_first", p.keep_first).f32("top_p", p.top_p)
                .u32("seed_lo", p.seed as u32).u32("seed_hi", (p.seed >> 32) as u32)
        })
    })
}

// ---------------------------------------------------------------------------
// RoFormer attention and interleaved RoPE (ggml layouts, byte strides).

/// Converts byte strides to f32 element strides; every stride and base
/// pointer must be 4-byte aligned.
fn words(strides: &[usize]) -> Option<Vec<u64>> {
    strides.iter().map(|&s| (s % 4 == 0).then_some((s / 4) as u64)).collect()
}

#[allow(clippy::too_many_arguments)]
unsafe fn roformer_attn(
    tiled: bool, q: *const c_void, k: *const c_void, v: *const c_void, dst: *mut c_void, d: i32, n_q: i32,
    kc: i32, heads: i32, kv_heads: i32, batch: i32, scale: f32, strides: [usize; 12], stream: cudaStream_t,
) -> cudaError_t {
    if n_q <= 0 || kc <= 0 || heads <= 0 || kv_heads <= 0 || batch <= 0 { return 1 }
    if kv_heads > heads || heads % kv_heads != 0 { return 1 }
    let name = match (tiled, d) {
        (false, 32) => "roformer_attn_f32_32",
        (false, 64) => "roformer_attn_f32_64",
        (false, 72) => "roformer_attn_f32_72",
        (true, 32) => "roformer_attn_f32_tiled_32",
        (true, 64) => "roformer_attn_f32_tiled_64",
        (true, 72) => "roformer_attn_f32_tiled_72",
        _ => return 1,
    };
    let Some(s) = words(&strides) else { return 1 };
    if [q, k, v, dst.cast_const()].iter().any(|p| *p as usize & 3 != 0) { return 1 }
    let rows = if tiled { 64 } else { 32 };
    let grid = [(n_q as u32).div_ceil(rows), heads as u32, batch as u32];
    // The tiled kernel reads V rows as 16-byte quads when V and its strides allow.
    let v_aligned4 = v as usize & 15 == 0 && strides[6..=8].iter().all(|s| s % 16 == 0);
    AUX.run(|cache| {
        cache.dispatch(name, &[], grid, stream, |a| {
            let a = a.buffer("q", q as u64).buffer("k", k as u64).buffer("v", v as u64).buffer("dst", dst as u64)
                .u32("n_q", n_q as u32).u32("kc", kc as u32).u32("gqa", (heads / kv_heads) as u32)
                .f32("scale", scale)
                .u64("q_s1", s[0]).u64("q_s2", s[1]).u64("q_s3", s[2])
                .u64("k_s1", s[3]).u64("k_s2", s[4]).u64("k_s3", s[5])
                .u64("v_s1", s[6]).u64("v_s2", s[7]).u64("v_s3", s[8])
                .u64("d_s1", s[9]).u64("d_s2", s[10]).u64("d_s3", s[11]);
            if tiled { a.buffer("v4", v as u64).u32("v_aligned4", u32::from(v_aligned4)) } else { a }
        })
    })
}

/// Batched, maskless, non-causal f32 attention in ggml's `flash_attn_ext`
/// layout; `dst` is `[d, heads, n_q, batch]`. All strides are bytes.
#[allow(clippy::too_many_arguments)]
pub unsafe fn roformer_attn_f32(
    q: *const c_void, k: *const c_void, v: *const c_void, dst: *mut c_void, d: i32, n_q: i32, kc: i32,
    heads: i32, kv_heads: i32, batch: i32, scale: f32, q_nb1: usize, q_nb2: usize, q_nb3: usize,
    k_nb1: usize, k_nb2: usize, k_nb3: usize, v_nb1: usize, v_nb2: usize, v_nb3: usize, d_nb1: usize,
    d_nb2: usize, d_nb3: usize, stream: cudaStream_t,
) -> cudaError_t {
    unsafe {
        roformer_attn(false, q, k, v, dst, d, n_q, kc, heads, kv_heads, batch, scale,
            [q_nb1, q_nb2, q_nb3, k_nb1, k_nb2, k_nb3, v_nb1, v_nb2, v_nb3, d_nb1, d_nb2, d_nb3], stream)
    }
}

/// [`roformer_attn_f32`], register-tiled for long key axes; bit-identical.
#[allow(clippy::too_many_arguments)]
pub unsafe fn roformer_attn_f32_tiled(
    q: *const c_void, k: *const c_void, v: *const c_void, dst: *mut c_void, d: i32, n_q: i32, kc: i32,
    heads: i32, kv_heads: i32, batch: i32, scale: f32, q_nb1: usize, q_nb2: usize, q_nb3: usize,
    k_nb1: usize, k_nb2: usize, k_nb3: usize, v_nb1: usize, v_nb2: usize, v_nb3: usize, d_nb1: usize,
    d_nb2: usize, d_nb3: usize, stream: cudaStream_t,
) -> cudaError_t {
    unsafe {
        roformer_attn(true, q, k, v, dst, d, n_q, kc, heads, kv_heads, batch, scale,
            [q_nb1, q_nb2, q_nb3, k_nb1, k_nb2, k_nb3, v_nb1, v_nb2, v_nb3, d_nb1, d_nb2, d_nb3], stream)
    }
}

/// ggml NORMAL RoPE: rotation of interleaved adjacent pairs below `n_dims`.
/// `pos` holds one i32 per `ne2` entry; all strides are bytes.
#[allow(clippy::too_many_arguments)]
pub unsafe fn roformer_rope_normal_f32(
    src: *const c_void, pos: *const i32, dst: *mut c_void, ne0: i32, ne1: i32, ne2: i32, ne3: i32, n_dims: i32,
    freq_base: f32, freq_scale: f32, s_nb0: usize, s_nb1: usize, s_nb2: usize, s_nb3: usize, d_nb0: usize,
    d_nb1: usize, d_nb2: usize, d_nb3: usize, stream: cudaStream_t,
) -> cudaError_t {
    if ne0 <= 0 || ne1 <= 0 || ne2 <= 0 || ne3 <= 0 || ne0 & 1 != 0 { return 1 }
    let Some(s) = words(&[s_nb0, s_nb1, s_nb2, s_nb3, d_nb0, d_nb1, d_nb2, d_nb3]) else { return 1 };
    if src as usize & 3 != 0 || dst as usize & 3 != 0 { return 1 }
    // freq_base^e as 2^(e * log2(freq_base)), with log2 in two f32 words.
    let log2 = f64::from(freq_base).log2();
    let hi = log2 as f32;
    let lo = (log2 - f64::from(hi)) as f32;
    let inv_ndims = -1.0f32 / n_dims as f32;
    AUX.run(|cache| {
        cache.dispatch("roformer_rope_normal_f32", &[], [ne1 as u32, ne2 as u32, ne3 as u32], stream, |a| {
            a.buffer("src", src as u64).buffer("pos", pos as u64).buffer("dst", dst as u64)
                .u32("ne0", ne0 as u32).i32("n_dims", n_dims).f32("inv_ndims", inv_ndims)
                .f32("log2_base_hi", hi).f32("log2_base_lo", lo).f32("freq_scale", freq_scale)
                .u64("s_s0", s[0]).u64("s_s1", s[1]).u64("s_s2", s[2]).u64("s_s3", s[3])
                .u64("d_s0", s[4]).u64("d_s1", s[5]).u64("d_s2", s[6]).u64("d_s3", s[7])
        })
    })
}

// ---------------------------------------------------------------------------
// Whisper encoder rows.

fn mkwe_rows(rows: i32, cols: i32) -> Option<u32> {
    if rows < 0 || cols <= 0 { None } else { Some(rows as u32) }
}

/// Row LayerNorm with eps 1e-5, `y = (x - mean) / std * weight + bias`.
pub unsafe fn mkwe_layer_norm(
    x: *const f32, weight: *const f32, bias: *const f32, y: *mut f32, rows: i32, cols: i32, stream: cudaStream_t,
) -> cudaError_t {
    let Some(rows) = mkwe_rows(rows, cols) else { return 1 };
    AUX.run(|cache| {
        cache.dispatch("mkwe_layer_norm", &[], [rows, 1, 1], stream, |a| {
            a.buffer("x", x as u64).buffer("weight", weight as u64).buffer("bias", bias as u64)
                .buffer("y", y as u64).u32("cols", cols as u32)
        })
    })
}

unsafe fn mkwe_bias(name: &'static str, y: *mut f32, bias: *const f32, rows: i32, cols: i32, stream: cudaStream_t)
    -> cudaError_t
{
    let Some(rows) = mkwe_rows(rows, cols) else { return 1 };
    let aligned = cols % 4 == 0 && aligned16(&[y.cast_const().cast(), bias.cast()]);
    AUX.run(|cache| {
        cache.dispatch(name, &[], [rows, 1, 1], stream, |a| {
            a.buffer("y", y as u64).buffer("y4", y as u64).buffer("bias", bias as u64).buffer("bias4", bias as u64)
                .u32("cols", cols as u32).u32("aligned4", u32::from(aligned))
        })
    })
}

/// `y[r][c] += bias[c]`.
pub unsafe fn mkwe_bias_add(y: *mut f32, bias: *const f32, rows: i32, cols: i32, stream: cudaStream_t) -> cudaError_t {
    unsafe { mkwe_bias("mkwe_bias", y, bias, rows, cols, stream) }
}

/// `y[r][c] = gelu_tanh(y[r][c] + bias[c])`.
pub unsafe fn mkwe_bias_gelu_tanh(y: *mut f32, bias: *const f32, rows: i32, cols: i32, stream: cudaStream_t)
    -> cudaError_t
{
    unsafe { mkwe_bias("mkwe_bias_gelu", y, bias, rows, cols, stream) }
}

/// `y += x`.
pub unsafe fn mkwe_residual_add(y: *mut f32, x: *const f32, rows: i32, cols: i32, stream: cudaStream_t) -> cudaError_t {
    let Some(rows) = mkwe_rows(rows, cols) else { return 1 };
    let aligned = cols % 4 == 0 && aligned16(&[y.cast_const().cast(), x.cast()]);
    AUX.run(|cache| {
        cache.dispatch("mkwe_residual_add", &[], [rows, 1, 1], stream, |a| {
            a.buffer("y", y as u64).buffer("y4", y as u64).buffer("x", x as u64).buffer("x4", x as u64)
                .u32("cols", cols as u32).u32("aligned4", u32::from(aligned))
        })
    })
}

/// In-place row softmax.
pub unsafe fn mkwe_softmax(scores: *mut f32, rows: i32, cols: i32, stream: cudaStream_t) -> cudaError_t {
    let Some(rows) = mkwe_rows(rows, cols) else { return 1 };
    AUX.run(|cache| {
        cache.dispatch("mkwe_softmax", &[], [rows, 1, 1], stream, |a| {
            a.buffer("scores", scores as u64).u32("cols", cols as u32)
        })
    })
}

// ---------------------------------------------------------------------------
// Kokoro.

/// Direct 1D convolution, weights `[out_ch, in_ch, kernel]`.
#[allow(clippy::too_many_arguments)]
pub unsafe fn mkko_conv1d(
    x: *const f32, w: *const f32, bias: *const f32, y: *mut f32, in_ch: i32, time: i32, out_ch: i32, kernel: i32,
    out_time: i32, pad: i32, stride: i32, dilation: i32, stream: cudaStream_t,
) -> cudaError_t {
    if in_ch <= 0 || time < 0 || out_ch <= 0 || kernel <= 0 || out_time <= 0 || pad < 0 || stride <= 0 || dilation <= 0 {
        return 1
    }
    let Some(width) = (in_ch as u32).checked_mul(kernel as u32) else { return 1 };
    let oc_tiles = (out_ch as u32).div_ceil(32);
    if oc_tiles > 65535 || width > u32::MAX - 64 { return 1 }
    let aligned = out_time % 4 == 0 && y as usize & 15 == 0;
    AUX.run(|cache| {
        cache.dispatch("mkko_conv1d", &[], [(out_time as u32).div_ceil(64), oc_tiles, 1], stream, |a| {
            a.buffer("x", x as u64).buffer("w", w as u64).buffer("bias", bias as u64).buffer("y", y as u64)
                .buffer("y4", y as u64).u32("in_ch", in_ch as u32).u32("time", time as u32)
                .u32("out_ch", out_ch as u32).u32("kernel", kernel as u32).u32("out_time", out_time as u32)
                .u32("pad", pad as u32).u32("stride", stride as u32).u32("dilation", dilation as u32)
                .u32("aligned4", u32::from(aligned))
        })
    })
}

/// LSTM input projection for every timestep, both biases folded in.
#[allow(clippy::too_many_arguments)]
pub unsafe fn mkko_lstm_input(
    x: *const f32, w: *const f32, bias_ih: *const f32, bias_hh: *const f32, gates: *mut f32, time: i32,
    input: i32, hidden: i32, stream: cudaStream_t,
) -> cudaError_t {
    if time < 0 || input <= 0 || hidden <= 0 || hidden > i32::MAX / 4 { return 1 }
    if time == 0 { return 0 }
    let gate_count = 4 * hidden as u32;
    let g_tiles = gate_count.div_ceil(64);
    if g_tiles > 65535 { return 1 }
    let aligned = gate_count % 4 == 0 && gates as usize & 15 == 0;
    AUX.run(|cache| {
        cache.dispatch("mkko_lstm_input", &[], [(time as u32).div_ceil(64), g_tiles, 1], stream, |a| {
            a.buffer("x", x as u64).buffer("w", w as u64).buffer("bias_ih", bias_ih as u64)
                .buffer("bias_hh", bias_hh as u64).buffer("y", gates as u64).buffer("y4", gates as u64)
                .u32("time", time as u32).u32("input", input as u32).u32("gate_count", gate_count)
                .u32("aligned4", u32::from(aligned))
        })
    })
}

/// The LSTM recurrence, one launch per timestep; `reverse` walks time
/// backwards. Step 0 starts from zero hidden and cell state.
#[allow(clippy::too_many_arguments)]
pub unsafe fn mkko_lstm_recurrent(
    gates: *const f32, w: *const f32, c: *mut f32, y: *mut f32, time: i32, hidden: i32, reverse: i32,
    stream: cudaStream_t,
) -> cudaError_t {
    if time < 0 || hidden <= 0 || hidden > i32::MAX / 4 { return 1 }
    if time == 0 { return 0 }
    let hidden_u = hidden as u32;
    AUX.run(|cache| {
        let first = cache.module("mkko_lstm_step", HAS_PREV[0], stream)?;
        let next = cache.module("mkko_lstm_step", HAS_PREV[1], stream)?;
        let mut previous: Option<u64> = None;
        for step in 0..time {
            let t = if reverse != 0 { time - 1 - step } else { step };
            let row = y as u64 + t as u64 * u64::from(hidden_u) * 4;
            let module = if previous.is_some() { &next } else { &first };
            cache.launch(module, [hidden_u.div_ceil(4), 1, 1], stream, |a| {
                a.buffer("gates", gates as u64 + t as u64 * 16 * u64::from(hidden_u)).buffer("w", w as u64)
                    .buffer("previous", previous.unwrap_or(row)).buffer("c", c as u64).buffer("y", row)
                    .u32("hidden", hidden_u)
            })?;
            previous = Some(row);
        }
        Ok(())
    })
}

// ---------------------------------------------------------------------------
// RIFE (planar [C, H*W] f32, batch 1).

/// Height-major tiles for 32 x 8 thread blocks; taller images loop in-kernel.
fn tile_grid(width: u32, height: u32) -> [u32; 3] {
    [width.div_ceil(32), height.div_ceil(8).min(65535), 1]
}

/// Backward warp: bilinear sample at `pixel + flow`, border clamped.
pub unsafe fn rife_warp_f32(
    input: *const f32, flow: *const f32, output: *mut f32, width: u32, height: u32, channels: u32,
    stream: cudaStream_t,
) -> cudaError_t {
    if width == 0 || height == 0 || channels == 0 { return 1 }
    AUX.run(|cache| {
        cache.dispatch("rife_warp", &[], tile_grid(width, height), stream, |a| {
            a.buffer("input", input as u64).buffer("flow", flow as u64).buffer("output", output as u64)
                .u32("width", width).u32("height", height).u32("channels", channels)
        })
    })
}

/// ConvTranspose2d, weight `[in, out, kh, kw]`, no output padding; `bias`
/// may be null.
#[allow(clippy::too_many_arguments)]
pub unsafe fn rife_conv_transpose2d_f32(
    input: *const f32, weight: *const f32, bias: *const f32, output: *mut f32, in_width: u32, in_height: u32,
    out_width: u32, out_height: u32, in_channels: u32, out_channels: u32, kw: u32, kh: u32, pad: u32,
    stride: u32, stream: cudaStream_t,
) -> cudaError_t {
    if in_width == 0 || in_height == 0 || out_width == 0 || out_height == 0 || in_channels == 0
        || out_channels == 0 || kw == 0 || kh == 0 || stride == 0 {
        return 1
    }
    let (Some(_), Some(_)) = (out_width.checked_add(pad), out_height.checked_add(pad)) else { return 1 };
    let y_tiles = out_height.div_ceil(8);
    if y_tiles > 65535 { return 1 }
    let has_bias = !bias.is_null();
    let flags = HAS_BIAS_STRIDE2[usize::from(has_bias)][usize::from(stride == 2)];
    AUX.run(|cache| {
        cache.dispatch("rife_conv_transpose2d", flags, [out_width.div_ceil(32), y_tiles, out_channels.min(65535)], stream, |a| {
            a.buffer("input", input as u64).buffer("weight", weight as u64)
                .buffer("bias", if has_bias { bias as u64 } else { weight as u64 }).buffer("output", output as u64)
                .u32("in_width", in_width).u32("in_height", in_height).u32("out_width", out_width)
                .u32("out_height", out_height).u32("in_channels", in_channels).u32("out_channels", out_channels)
                .u32("kw", kw).u32("kh", kh).u32("pad", pad).u32("stride", stride)
        })
    })
}

/// ResConv epilogue: `LeakyReLU(conv * beta[c] + residual, slope)` with
/// `c = i / plane`.
#[allow(clippy::too_many_arguments)]
pub unsafe fn rife_res_conv_f32(
    conv: *const f32, residual: *const f32, beta: *const f32, output: *mut f32, plane: usize, n: usize, slope: f32,
    stream: cudaStream_t,
) -> cudaError_t {
    if plane == 0 || n == 0 { return 1 }
    let channels = n.div_ceil(plane) as u64;
    let aligned = plane % 4 == 0 && n % 4 == 0 && aligned16(&[conv.cast(), residual.cast(), output.cast_const().cast()]);
    let per_group = if aligned { 1024 } else { 256 };
    let Ok(groups) = u32::try_from(plane.div_ceil(per_group)) else { return 1 };
    let Ok(z) = u32::try_from(channels.div_ceil(65535)) else { return 1 };
    if z > 65535 { return 1 }
    AUX.run(|cache| {
        cache.dispatch("rife_res_conv", &[], [groups, channels.min(65535) as u32, z], stream, |a| {
            a.buffer("conv", conv as u64).buffer("conv4", conv as u64).buffer("residual", residual as u64)
                .buffer("residual4", residual as u64).buffer("beta", beta as u64).buffer("output", output as u64)
                .buffer("output4", output as u64).u64("plane", plane as u64).u64("n", n as u64)
                .f32("slope", slope).u32("aligned4", u32::from(aligned))
        })
    })
}

fn flat_groups(n: usize) -> Option<u32> {
    u32::try_from(n.div_ceil(1024)).ok()
}

/// `output = input * scale`.
pub unsafe fn rife_scale_f32(input: *const f32, output: *mut f32, n: usize, scale: f32, stream: cudaStream_t) -> cudaError_t {
    if n == 0 { return 1 }
    let Some(groups) = flat_groups(n) else { return 1 };
    let aligned = aligned16(&[input.cast(), output.cast_const().cast()]);
    AUX.run(|cache| {
        cache.dispatch("rife_scale", &[], [groups, 1, 1], stream, |a| {
            a.buffer("input", input as u64).buffer("input4", input as u64).buffer("output", output as u64)
                .buffer("output4", output as u64).u64("n", n as u64).f32("scale", scale)
                .u32("aligned4", u32::from(aligned))
        })
    })
}

/// `output = value`.
pub unsafe fn rife_fill_f32(output: *mut f32, n: usize, value: f32, stream: cudaStream_t) -> cudaError_t {
    if n == 0 { return 1 }
    let Some(groups) = flat_groups(n) else { return 1 };
    let aligned = output as usize & 15 == 0;
    AUX.run(|cache| {
        cache.dispatch("rife_fill", &[], [groups, 1, 1], stream, |a| {
            a.buffer("output", output as u64).buffer("output4", output as u64).u64("n", n as u64)
                .f32("value", value).u32("aligned4", u32::from(aligned))
        })
    })
}

/// Sigmoid merge of two warped frames, crop to `width x height`, RGB8 out.
#[allow(clippy::too_many_arguments)]
pub unsafe fn rife_merge_rgb8_f32(
    warped0: *const f32, warped1: *const f32, mask: *const f32, output: *mut u8, padded_width: u32,
    padded_height: u32, width: u32, height: u32, stream: cudaStream_t,
) -> cudaError_t {
    if padded_width == 0 || padded_height == 0 || width == 0 || height == 0 || width > padded_width
        || height > padded_height {
        return 1
    }
    // Four pixels per thread: rows and planes of whole 16-byte quads.
    let quads = width % 4 == 0 && padded_width % 4 == 0
        && [warped0, warped1, mask].iter().all(|p| *p as usize & 15 == 0) && output as usize & 3 == 0;
    let (name, grid) = if quads {
        ("rife_merge_rgb8_vec4", tile_grid(width / 4, height))
    } else {
        ("rife_merge_rgb8", tile_grid(width, height))
    };
    AUX.run(|cache| {
        cache.dispatch(name, &[], grid, stream, |a| {
            a.buffer("warped0", warped0 as u64).buffer("warped1", warped1 as u64).buffer("mask", mask as u64)
                .buffer("output", output as u64).u32("padded_width", padded_width)
                .u32("padded_height", padded_height).u32("width", width).u32("height", height)
        })
    })
}

// ---------------------------------------------------------------------------
// TripoSplat RePo3D rope.

/// Per-token, per-head phase tables from RePo3D deltas.
#[allow(clippy::too_many_arguments)]
pub unsafe fn splat_repo3d_tables_f32(
    delta: *const f32, freqs: *const f32, cos_out: *mut f32, sin_out: *mut f32, token_count: u32, head_count: u32,
    pairs: u32, dim0: u32, dim1: u32, stream: cudaStream_t,
) -> cudaError_t {
    if token_count == 0 || head_count == 0 || pairs == 0 { return 0 }
    if head_count > 65535 { return 9 }
    let name = if pairs < 64 { "splat_repo3d_tables_32" } else { "splat_repo3d_tables_64" };
    AUX.run(|cache| {
        cache.dispatch(name, &[], [token_count, head_count, 1], stream, |a| {
            a.buffer("delta", delta as u64).buffer("freqs", freqs as u64).buffer("cos_out", cos_out as u64)
                .buffer("sin_out", sin_out as u64).u32("head_count", head_count).u32("pairs", pairs)
                .u32("dim0", dim0).u32("dim1", dim1)
        })
    })
}

/// Interleaved-pair rope with per-token, per-head tables.
#[allow(clippy::too_many_arguments)]
pub unsafe fn splat_rope_pairs_per_head_f32(
    input: *const f32, cos_table: *const f32, sin_table: *const f32, output: *mut f32, token_count: u32,
    head_count: u32, pairs: u32, stream: cudaStream_t,
) -> cudaError_t {
    if token_count == 0 || head_count == 0 || pairs == 0 { return 0 }
    if head_count > 65535 { return 9 }
    if input as usize & 7 != 0 || output as usize & 7 != 0 { return 1 }
    let name = if pairs < 64 { "splat_rope_pairs_per_head_32" } else { "splat_rope_pairs_per_head_64" };
    AUX.run(|cache| {
        cache.dispatch(name, &[], [token_count, head_count, 1], stream, |a| {
            a.buffer("input2", input as u64).buffer("cos_table", cos_table as u64)
                .buffer("sin_table", sin_table as u64).buffer("output2", output as u64)
                .u32("head_count", head_count).u32("pairs", pairs)
        })
    })
}

// ---------------------------------------------------------------------------
// Pixal3D feature conditioning.

/// NAF neighbourhood attention sampling, one CTA per (voxel, head).
#[allow(clippy::too_many_arguments)]
pub unsafe fn pixal_naf_sample_f32(
    q: *const f32, k: *const f32, v: *const f32, uv: *const f32, out: *mut f32, count: u32, width: u32, height: u32,
    low_width: u32, low_height: u32, heads: u32, qc: u32, vc: u32, kernel: u32, stream: cudaStream_t,
) -> cudaError_t {
    if count == 0 { return 0 }
    if heads == 0 { return 1 }
    if heads > 65535 { return 9 }
    // The static score tables hold four kernel x kernel windows.
    let name = match kernel {
        0..=15 => "pixal_naf_sample",
        16..=39 => "pixal_naf_sample_large",
        _ => return 1,
    };
    if width == 0 || height == 0 || low_width == 0 || low_height == 0 { return 1 }
    let qd = qc / heads;
    let vd = vc / heads;
    let dx = width / low_width;
    let dy = height / low_height;
    // A shift for power-of-two cell sizes, else 32 (divide).
    let shift = |d: u32| if d.is_power_of_two() { d.trailing_zeros() } else { 32 };
    let aligned4 = qc % 4 == 0 && qd % 4 == 0 && aligned16(&[q.cast(), k.cast()]);
    // V offsets premultiplied into the index table fit an i32.
    let small_v = u64::from(low_width) * u64::from(low_height) * u64::from(vc) <= i32::MAX as u64;
    AUX.run(|cache| {
        cache.dispatch(name, &[], [count, heads, 1], stream, |a| {
            a.buffer("q", q as u64).buffer("q4", q as u64).buffer("k", k as u64).buffer("k4", k as u64)
                .buffer("v", v as u64).buffer("uv", uv as u64).buffer("out", out as u64)
                .u32("width", width).u32("height", height).u32("low_width", low_width).u32("low_height", low_height)
                .u32("qc", qc).u32("vc", vc).u32("qd", qd).u32("vd", vd).u32("kernel", kernel)
                .u32("kk", kernel * kernel).u32("dx", dx).u32("dy", dy).u32("dx_shift", shift(dx))
                .u32("dy_shift", shift(dy)).u32("aligned4", u32::from(aligned4)).u32("small_v", u32::from(small_v))
        })
    })
}

/// Planar adaptive average pooling.
#[allow(clippy::too_many_arguments)]
pub unsafe fn pixal_pool_f32(
    x: *const f32, out: *mut f32, width: u32, height: u32, ow: u32, oh: u32, channels: u32, stream: cudaStream_t,
) -> cudaError_t {
    if u64::from(ow) * u64::from(oh) * u64::from(channels) == 0 { return 0 }
    let y_tiles = oh.div_ceil(8);
    if y_tiles > 65535 { return 1 }
    let aligned = width % 4 == 0 && x as usize & 15 == 0;
    AUX.run(|cache| {
        cache.dispatch("pixal_pool", &[], [ow.div_ceil(32), y_tiles, channels.min(65535)], stream, |a| {
            a.buffer("x", x as u64).buffer("x4", x as u64).buffer("out", out as u64).u32("width", width)
                .u32("height", height).u32("ow", ow).u32("oh", oh).u32("channels", channels)
                .u32("aligned4", u32::from(aligned))
        })
    })
}

/// Planar 256-channel features to pixel-major with four-head 2D RoPE.
pub unsafe fn pixal_rope_f32(
    x: *const f32, periods: *const f32, out: *mut f32, width: u32, height: u32, stream: cudaStream_t,
) -> cudaError_t {
    if u64::from(width) * u64::from(height) == 0 { return 0 }
    AUX.run(|cache| {
        cache.dispatch("pixal_rope", &[], [width.div_ceil(8), height.min(65535), 1], stream, |a| {
            a.buffer("x", x as u64).buffer("periods", periods as u64).buffer("out", out as u64)
                .u32("width", width).u32("height", height)
        })
    })
}
