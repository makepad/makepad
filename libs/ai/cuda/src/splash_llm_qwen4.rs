//! Graph-capturable Splash CUDA kernels for Qwen4 (`llm_mhc.splash` & `llm_qsa.splash`):
//!   - mHC 4-stream Manifold-Constrained Hyper-Connections:
//!     `mhc_sinkhorn_f32`, `mhc_coeffs_f32`, `mhc_pre_mix_f32`,
//!     `mhc_post_scatter_f32`, `mhc_collapse_f32`.
//!   - Fused four-stream mHC pre-mix and RMSNorm with optional post-scatter.
//!   - QSA (Qwen Sparse Attention) for 1M context:
//!     `qsa_update_block_keys_f32`, `qsa_score_blocks_f32`,
//!     `qsa_select_blocks_i32`, `qsa_fattn_sparse`.
//!
//! Every entry point validates arguments and returns a CUDA status code
//! (`0` = ok, `1` = invalid value, `900` = missing PTX module during CUDA graph
//! capture, `999` = other failure).
use crate::llm_ops::{CudaError, Stream};
use crate::ptx_driver::{current_device_ordinal, stream_is_capturing, PtxArgs, PtxDevice, PtxModule};
use crate::ptx_library::Library;
use crate::splash_llm::KernelKey;
use std::cell::RefCell;
use std::collections::{hash_map::Entry, HashMap};
use std::ffi::c_void;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

pub const MHC_SPLASH_SOURCES: &[(&str, &str)] =
    &[("kernels/splash/llm_mhc.splash", include_str!("../kernels/splash/llm_mhc.splash"))];

pub const QSA_SPLASH_SOURCES: &[(&str, &str)] =
    &[("kernels/splash/llm_qsa.splash", include_str!("../kernels/splash/llm_qsa.splash"))];

pub const QWEN4_SPLASH_SOURCES: &[(&str, &str)] = &[
    ("kernels/splash/llm_mhc.splash", include_str!("../kernels/splash/llm_mhc.splash")),
    ("kernels/splash/llm_qsa.splash", include_str!("../kernels/splash/llm_qsa.splash")),
];

/// Maximum mHC parallel residual streams supported by `llm_mhc.splash`.
pub const MHC_MAX_STREAMS: usize = 8;
/// Capacity of the mixed row held in shared memory by the single-pass kernels.
pub const MHC_SINGLE_PASS_MAX_DIM: usize = 5120;
/// Maximum QSA head dimension supported by `qsa_fattn_sparse` and `qsa_update_block_keys_f32`.
pub const QSA_MAX_HEAD_DIM: usize = 256;
/// Maximum QSA middle top-K block budget supported by `qsa_select_blocks_i32`.
pub const QSA_MAX_TOP_BLOCKS: usize = 512;

/// KV cache storage format for QSA sparse kernels.
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum QsaKvFormat {
    F32 = 0,
    F16 = 1,
    Q80 = 2,
    F8E4M3 = 3,
}

impl QsaKvFormat {
    pub const ALL: [Self; 4] = [Self::F32, Self::F16, Self::Q80, Self::F8E4M3];

    /// Storage word size. Scaled E4M3 heads use a scale word then packed four-byte words.
    pub const fn unit_bytes(self) -> usize {
        match self {
            Self::F32 | Self::F8E4M3 => 4,
            Self::F16 | Self::Q80 => 2,
        }
    }
}

fn kv_format_key(name: &'static str, fmt: QsaKvFormat) -> KernelKey {
    KernelKey::new(name, &[("kv_format", fmt as u32)])
}

fn topk_cap_for(top_blocks: u32) -> Option<u32> {
    match top_blocks {
        0..=64 => Some(64),
        65..=128 => Some(128),
        129..=256 => Some(256),
        257..=512 => Some(512),
        _ => None,
    }
}

fn qsa_select_key(cap: u32) -> KernelKey {
    KernelKey::new("qsa_select_blocks_i32", &[("topk_cap", cap)])
}

/// Every Qwen4 kernel specialization preloaded for graph capture.
pub fn qwen4_specs() -> Vec<KernelKey> {
    let mut specs = vec![
        KernelKey::base("mhc_sinkhorn_f32"),
        KernelKey::base("mhc_coeffs_f32"),
        KernelKey::base("mhc_pre_mix_f32"),
        KernelKey::base("mhc_post_scatter_f32"),
        KernelKey::base("mhc_collapse_f32"),
        KernelKey::base("mhc_single_pass_pre_rms_f32"),
        KernelKey::base("mhc_single_pass_post_next_pre_f32"),
        KernelKey::base("qsa_score_blocks_f32"),
    ];
    for fmt in QsaKvFormat::ALL {
        specs.push(kv_format_key("qsa_update_block_keys_f32", fmt));
        specs.push(kv_format_key("qsa_fattn_sparse", fmt));
    }
    for cap in [64u32, 128, 256, 512] {
        specs.push(qsa_select_key(cap));
    }
    specs
}

// ---- module cache ------------------------------------------------------------------

struct DeviceCache {
    device: Arc<PtxDevice>,
    modules: HashMap<KernelKey, Arc<PtxModule>>,
}

static CACHE: OnceLock<Mutex<HashMap<i32, DeviceCache>>> = OnceLock::new();
thread_local! {
    static COMPILER: RefCell<Option<Library>> = const { RefCell::new(None) };
}

fn cache() -> MutexGuard<'static, HashMap<i32, DeviceCache>> {
    CACHE.get_or_init(Mutex::default).lock().unwrap_or_else(|e| e.into_inner())
}

fn ensure_device(
    cache: &mut HashMap<i32, DeviceCache>,
    ordinal: i32,
) -> Result<&mut DeviceCache, String> {
    Ok(match cache.entry(ordinal) {
        Entry::Occupied(entry) => entry.into_mut(),
        Entry::Vacant(entry) => entry.insert(DeviceCache {
            device: PtxDevice::primary(ordinal)?,
            modules: HashMap::new(),
        }),
    })
}

fn compile_ptx(
    device: &PtxDevice,
    key: KernelKey,
) -> Result<makepad_script::shader_ir_compute::CompiledKernel, String> {
    COMPILER.with(|compiler| {
        let mut slot = compiler.borrow_mut();
        if slot.is_none() {
            *slot = Some(Library::new(QWEN4_SPLASH_SOURCES)?);
        }
        slot.as_mut()
            .unwrap()
            .compile_constants(key.name, device.arch, key.constants())
    })
}

fn compile(device: &PtxDevice, key: KernelKey) -> Result<Arc<PtxModule>, String> {
    Ok(Arc::new(device.load_ptx(key.name, &compile_ptx(device, key)?)?))
}

enum LaunchErr {
    CaptureUnsupported(String),
    Other(String),
}

impl From<String> for LaunchErr {
    fn from(e: String) -> Self {
        LaunchErr::Other(e)
    }
}

impl LaunchErr {
    fn status(self, what: &str) -> CudaError {
        match self {
            LaunchErr::CaptureUnsupported(e) => {
                eprintln!("Splash CUDA Qwen4 {what}: {e}");
                900
            }
            LaunchErr::Other(e) => {
                eprintln!("Splash CUDA Qwen4 {what}: {e}");
                999
            }
        }
    }
}

fn get_module(ordinal: i32, key: KernelKey, stream: Stream) -> Result<Arc<PtxModule>, LaunchErr> {
    if let Some(module) = cache().get(&ordinal).and_then(|d| d.modules.get(&key)).cloned() {
        return Ok(module);
    }
    if stream_is_capturing(stream)? {
        return Err(LaunchErr::CaptureUnsupported(format!(
            "{key:?}: missing PTX module during graph capture on device {ordinal}; preload it first"
        )));
    }
    let device = ensure_device(&mut cache(), ordinal)?.device.clone();
    let module = compile(&device, key)?;
    Ok(cache()
        .get_mut(&ordinal)
        .unwrap()
        .modules
        .entry(key)
        .or_insert(module)
        .clone())
}

const PRELOAD_THREADS: usize = 4;

/// Preloads every Qwen4 mHC & QSA specialization on `ordinal` so CUDA Graph capture
/// never triggers compilation.
pub fn preload_llm_qwen4_kernels(ordinal: i32) -> Result<(), String> {
    let (device, missing) = {
        let mut caches = cache();
        let entry = ensure_device(&mut caches, ordinal)?;
        let missing: Vec<_> = qwen4_specs()
            .into_iter()
            .filter(|k| !entry.modules.contains_key(k))
            .collect();
        (entry.device.clone(), missing)
    };
    if missing.is_empty() {
        return Ok(());
    }
    let compiled = missing
        .iter()
        .map(|&key| Ok((key, compile_ptx(&device, key)?)))
        .collect::<Result<Vec<_>, String>>()?;
    let per_thread = compiled.len().div_ceil(compiled.len().min(PRELOAD_THREADS));
    let device_ref = &device;
    let loaded = std::thread::scope(|scope| {
        let jobs: Vec<_> = compiled
            .chunks(per_thread)
            .map(|chunk| {
                scope.spawn(move || {
                    chunk
                        .iter()
                        .map(|(key, ptx)| Ok((*key, Arc::new(device_ref.load_ptx(key.name, ptx)?))))
                        .collect::<Result<Vec<_>, String>>()
                })
            })
            .collect();
        jobs.into_iter()
            .map(|job| {
                job.join()
                    .unwrap_or_else(|_| Err("qwen4 preload thread panicked".to_string()))
            })
            .collect::<Result<Vec<_>, String>>()
    })?;
    let mut caches = cache();
    let entry = caches.get_mut(&ordinal).unwrap();
    for (key, module) in loaded.into_iter().flatten() {
        entry.modules.entry(key).or_insert(module);
    }
    Ok(())
}

fn launch_with(
    key: KernelKey,
    stream: Stream,
    grid: [u32; 3],
    fill: impl FnOnce(PtxArgs<'_>) -> PtxArgs<'_>,
) -> CudaError {
    if grid.contains(&0) {
        return 0;
    }
    if grid[0] > i32::MAX as u32 || grid[1] > 65535 || grid[2] > 65535 {
        return 1;
    }
    let run = || -> Result<(), LaunchErr> {
        let module = get_module(current_device_ordinal()?, key, stream)?;
        let args = fill(module.args());
        unsafe { module.launch(&args, grid, stream) }.map_err(LaunchErr::Other)
    };
    match run() {
        Ok(()) => 0,
        Err(e) => e.status(key.name),
    }
}

fn addr(ptr: *const c_void) -> u64 {
    ptr as usize as u64
}

// ---- mHC launchers -----------------------------------------------------------------

/// Sinkhorn-Knopp projection of `n_tokens` matrices `[n, n]` onto the Birkhoff polytope.
pub fn try_mhc_sinkhorn_f32(
    logits: *const c_void,
    out: *mut c_void,
    n: usize,
    n_tokens: usize,
    iters: usize,
    eps: f32,
    stream: Stream,
) -> CudaError {
    if logits.is_null() || out.is_null() || n == 0 || n > MHC_MAX_STREAMS || iters == 0 {
        return 1;
    }
    if n_tokens == 0 {
        return 0;
    }
    let Ok(n_u32) = u32::try_from(n) else { return 1 };
    let Ok(nt_u32) = u32::try_from(n_tokens) else { return 1 };
    let Ok(it_u32) = u32::try_from(iters) else { return 1 };
    launch_with(
        KernelKey::base("mhc_sinkhorn_f32"),
        stream,
        [nt_u32, 1, 1],
        |a| {
            a.buffer("logits", addr(logits))
                .buffer("out", addr(out))
                .u32("n", n_u32)
                .u32("n_tokens", nt_u32)
                .u32("iters", it_u32)
                .f32("eps", eps)
        },
    )
}

/// Fused mHC `(H_pre, H_post, H_res)` coefficient projection.
/// `dyn_logits` may be null when `has_dyn == false`.
#[allow(clippy::too_many_arguments)]
pub fn try_mhc_coeffs_f32(
    dyn_logits: *const c_void,
    bias_pre: *const c_void,
    bias_post: *const c_void,
    bias_res: *const c_void,
    h_pre: *mut c_void,
    h_post: *mut c_void,
    h_res: *mut c_void,
    n: usize,
    n_tokens: usize,
    iters: usize,
    has_dyn: bool,
    alpha_pre: f32,
    alpha_post: f32,
    alpha_res: f32,
    eps: f32,
    stream: Stream,
) -> CudaError {
    if bias_pre.is_null()
        || bias_post.is_null()
        || bias_res.is_null()
        || h_pre.is_null()
        || h_post.is_null()
        || h_res.is_null()
        || (has_dyn && dyn_logits.is_null())
        || n == 0
        || n > MHC_MAX_STREAMS
        || iters == 0
    {
        return 1;
    }
    if n_tokens == 0 {
        return 0;
    }
    let Ok(n_u32) = u32::try_from(n) else { return 1 };
    let Ok(nt_u32) = u32::try_from(n_tokens) else { return 1 };
    let Ok(it_u32) = u32::try_from(iters) else { return 1 };
    let dyn_ptr = if has_dyn { dyn_logits } else { bias_pre };
    launch_with(
        KernelKey::base("mhc_coeffs_f32"),
        stream,
        [nt_u32, 1, 1],
        |a| {
            a.buffer("dyn_logits", addr(dyn_ptr))
                .buffer("bias_pre", addr(bias_pre))
                .buffer("bias_post", addr(bias_post))
                .buffer("bias_res", addr(bias_res))
                .buffer("h_pre", addr(h_pre))
                .buffer("h_post", addr(h_post))
                .buffer("h_res", addr(h_res))
                .u32("n", n_u32)
                .u32("n_tokens", nt_u32)
                .u32("iters", it_u32)
                .u32("has_dyn", u32::from(has_dyn))
                .f32("alpha_pre", alpha_pre)
                .f32("alpha_post", alpha_post)
                .f32("alpha_res", alpha_res)
                .f32("eps", eps)
        },
    )
}

/// Pre-block mHC stream gather: `x_in[d, t] = sum_i H_pre[i, t] * streams[d, i, t]`.
#[allow(clippy::too_many_arguments)]
pub fn try_mhc_pre_mix_f32(
    streams: *const c_void,
    h_pre: *const c_void,
    x_in: *mut c_void,
    d: usize,
    n: usize,
    n_tokens: usize,
    per_token: bool,
    stream: Stream,
) -> CudaError {
    if streams.is_null() || h_pre.is_null() || x_in.is_null() || d == 0 || n == 0 || n > MHC_MAX_STREAMS {
        return 1;
    }
    if n_tokens == 0 {
        return 0;
    }
    let Ok(d_u32) = u32::try_from(d) else { return 1 };
    let Ok(n_u32) = u32::try_from(n) else { return 1 };
    let Ok(nt_u32) = u32::try_from(n_tokens) else { return 1 };
    launch_with(
        KernelKey::base("mhc_pre_mix_f32"),
        stream,
        [d_u32.div_ceil(256), nt_u32, 1],
        |a| {
            a.buffer("streams", addr(streams))
                .buffer("h_pre", addr(h_pre))
                .buffer("x_in", addr(x_in))
                .u32("d", d_u32)
                .u32("n", n_u32)
                .u32("n_tokens", nt_u32)
                .u32("per_token", u32::from(per_token))
        },
    )
}

/// Post-block mHC doubly-stochastic residual scatter.
#[allow(clippy::too_many_arguments)]
pub fn try_mhc_post_scatter_f32(
    streams_in: *const c_void,
    block_out: *const c_void,
    h_res: *const c_void,
    h_post: *const c_void,
    streams_out: *mut c_void,
    d: usize,
    n: usize,
    n_tokens: usize,
    per_token: bool,
    stream: Stream,
) -> CudaError {
    if streams_in.is_null()
        || block_out.is_null()
        || h_res.is_null()
        || h_post.is_null()
        || streams_out.is_null()
        || d == 0
        || n == 0
        || n > MHC_MAX_STREAMS
    {
        return 1;
    }
    if n_tokens == 0 {
        return 0;
    }
    let Ok(d_u32) = u32::try_from(d) else { return 1 };
    let Ok(n_u32) = u32::try_from(n) else { return 1 };
    let Ok(nt_u32) = u32::try_from(n_tokens) else { return 1 };
    launch_with(
        KernelKey::base("mhc_post_scatter_f32"),
        stream,
        [d_u32.div_ceil(256), nt_u32, 1],
        |a| {
            a.buffer("streams_in", addr(streams_in))
                .buffer("block_out", addr(block_out))
                .buffer("h_res", addr(h_res))
                .buffer("h_post", addr(h_post))
                .buffer("streams_out", addr(streams_out))
                .u32("d", d_u32)
                .u32("n", n_u32)
                .u32("n_tokens", nt_u32)
                .u32("per_token", u32::from(per_token))
        },
    )
}

/// Collapse `n` mHC streams `[d, n, n_tokens]` -> `[d, n_tokens]` scaled by `scale`.
pub fn try_mhc_collapse_f32(
    streams: *const c_void,
    out: *mut c_void,
    d: usize,
    n: usize,
    n_tokens: usize,
    scale: f32,
    stream: Stream,
) -> CudaError {
    if streams.is_null() || out.is_null() || d == 0 || n == 0 || n > MHC_MAX_STREAMS {
        return 1;
    }
    if n_tokens == 0 {
        return 0;
    }
    let Ok(d_u32) = u32::try_from(d) else { return 1 };
    let Ok(n_u32) = u32::try_from(n) else { return 1 };
    let Ok(nt_u32) = u32::try_from(n_tokens) else { return 1 };
    launch_with(
        KernelKey::base("mhc_collapse_f32"),
        stream,
        [d_u32.div_ceil(256), nt_u32, 1],
        |a| {
            a.buffer("streams", addr(streams))
                .buffer("out", addr(out))
                .u32("d", d_u32)
                .u32("n", n_u32)
                .u32("n_tokens", nt_u32)
                .f32("scale", scale)
        },
    )
}

/// Mix four streams per token using per-token pre coefficients, then write
/// the RMS-normalized row scaled by the shared `norm_w[d]`.
pub fn try_mhc_single_pass_pre_rms_f32(
    streams: *const c_void,
    h_pre: *const c_void,
    norm_w: *const c_void,
    out: *mut c_void,
    d: usize,
    n_tokens: usize,
    eps: f32,
    stream: Stream,
) -> CudaError {
    if streams.is_null() || h_pre.is_null() || norm_w.is_null() || out.is_null()
        || !(1..=MHC_SINGLE_PASS_MAX_DIM).contains(&d) || !eps.is_finite() || eps <= 0.0
    {
        return 1;
    }
    let Ok(nt) = u32::try_from(n_tokens) else { return 1 };
    launch_with(KernelKey::base("mhc_single_pass_pre_rms_f32"), stream, [nt, 1, 1], |a| {
        a.buffer("streams_in", addr(streams))
            .buffer("h_pre", addr(h_pre))
            .buffer("norm_w", addr(norm_w))
            .buffer("out", addr(out))
            .u32("d", d as u32)
            .f32("eps", eps)
    })
}

/// Scatter the block output and residuals into four streams, then mix and
/// normalize the next input. All three coefficient tensors are per-token,
/// with the same layouts as the separate post-scatter and pre-mix kernels.
pub fn try_mhc_single_pass_post_next_pre_f32(
    streams_in: *const c_void,
    block_out: *const c_void,
    h_res: *const c_void,
    h_post: *const c_void,
    h_pre_next: *const c_void,
    norm_w: *const c_void,
    streams_out: *mut c_void,
    out: *mut c_void,
    d: usize,
    n_tokens: usize,
    eps: f32,
    stream: Stream,
) -> CudaError {
    if streams_in.is_null() || block_out.is_null() || h_res.is_null() || h_post.is_null()
        || h_pre_next.is_null() || norm_w.is_null() || streams_out.is_null() || out.is_null()
        || !(1..=MHC_SINGLE_PASS_MAX_DIM).contains(&d) || !eps.is_finite() || eps <= 0.0
    {
        return 1;
    }
    let Ok(nt) = u32::try_from(n_tokens) else { return 1 };
    launch_with(KernelKey::base("mhc_single_pass_post_next_pre_f32"), stream, [nt, 1, 1], |a| {
        a.buffer("streams_in", addr(streams_in))
            .buffer("block_out", addr(block_out))
            .buffer("h_res", addr(h_res))
            .buffer("h_post", addr(h_post))
            .buffer("h_pre", addr(h_pre_next))
            .buffer("norm_w", addr(norm_w))
            .buffer("streams_out", addr(streams_out))
            .buffer("out", addr(out))
            .u32("d", d as u32)
            .f32("eps", eps)
    })
}

// ---- QSA launchers -----------------------------------------------------------------

/// Compress `num_blocks` KV blocks starting at `start_block` into MQA summaries `k_blk`.
/// `k_s1` is the byte stride between consecutive KV tokens; `k_s2` is the byte stride between KV heads.
#[allow(clippy::too_many_arguments)]
pub fn try_qsa_update_block_keys_f32(
    kv_format: QsaKvFormat,
    k_cache: *const c_void,
    k_blk: *mut c_void,
    d_idx: usize,
    h_kv: usize,
    n_kv: usize,
    block_size: usize,
    start_block: usize,
    num_blocks: usize,
    k_s1_bytes: usize,
    k_s2_bytes: usize,
    stream: Stream,
) -> CudaError {
    let unit = kv_format.unit_bytes();
    if k_cache.is_null()
        || k_blk.is_null()
        || d_idx == 0
        || d_idx > QSA_MAX_HEAD_DIM
        || h_kv == 0
        || block_size == 0
        || k_s1_bytes % unit != 0
        || k_s2_bytes % unit != 0
        || (kv_format == QsaKvFormat::F8E4M3 && (d_idx % 4 != 0 || k_s2_bytes < d_idx + 4))
        || (kv_format == QsaKvFormat::Q80 && d_idx % 32 != 0)
    {
        return 1;
    }
    if num_blocks == 0 || n_kv == 0 {
        return 0;
    }
    let Ok(d_u32) = u32::try_from(d_idx) else { return 1 };
    let Ok(h_u32) = u32::try_from(h_kv) else { return 1 };
    let Ok(n_kv_u32) = u32::try_from(n_kv) else { return 1 };
    let Ok(bs_u32) = u32::try_from(block_size) else { return 1 };
    let Ok(sb_u32) = u32::try_from(start_block) else { return 1 };
    let Ok(nb_u32) = u32::try_from(num_blocks) else { return 1 };
    let k_s1 = (k_s1_bytes / unit) as u64;
    let k_s2 = (k_s2_bytes / unit) as u64;
    launch_with(
        kv_format_key("qsa_update_block_keys_f32", kv_format),
        stream,
        [nb_u32, 1, 1],
        |a| {
            let a = if kv_format.unit_bytes() == 4 {
                a.buffer("kf", addr(k_cache))
            } else {
                a.buffer("k16", addr(k_cache))
            };
            a.buffer("k_blk", addr(k_blk))
                .u32("d_idx", d_u32)
                .u32("h_kv", h_u32)
                .u32("n_kv", n_kv_u32)
                .u32("block_size", bs_u32)
                .u32("start_block", sb_u32)
                .u64("k_s1", k_s1)
                .u64("k_s2", k_s2)
        },
    )
}

/// Score `n_blocks` compressed KV block keys against `n_q` contiguous MQA indexer queries.
/// `q_lower` may be null when all queries attend from token 0.
#[allow(clippy::too_many_arguments)]
pub fn try_qsa_score_blocks_f32(
    q_idx: *const c_void,
    k_blk: *const c_void,
    q_pos: *const c_void,
    q_lower: *const c_void,
    scores: *mut c_void,
    d_idx: usize,
    n_q: usize,
    n_blocks: usize,
    block_size: usize,
    scale: f32,
    stream: Stream,
) -> CudaError {
    try_qsa_score_blocks_strided_f32(
        q_idx,
        k_blk,
        q_pos,
        q_lower,
        scores,
        d_idx,
        d_idx * 4,
        n_q,
        n_blocks,
        block_size,
        scale,
        stream,
    )
}

/// Score `n_blocks` compressed KV block keys against `n_q` MQA indexer queries
/// with explicit token stride `q_tok_stride_bytes` (must be a multiple of 4).
#[allow(clippy::too_many_arguments)]
pub fn try_qsa_score_blocks_strided_f32(
    q_idx: *const c_void,
    k_blk: *const c_void,
    q_pos: *const c_void,
    q_lower: *const c_void,
    scores: *mut c_void,
    d_idx: usize,
    q_tok_stride_bytes: usize,
    n_q: usize,
    n_blocks: usize,
    block_size: usize,
    scale: f32,
    stream: Stream,
) -> CudaError {
    if q_idx.is_null()
        || k_blk.is_null()
        || q_pos.is_null()
        || scores.is_null()
        || d_idx == 0
        || block_size == 0
        || q_tok_stride_bytes % 4 != 0
    {
        return 1;
    }
    if n_q == 0 || n_blocks == 0 {
        return 0;
    }
    let Ok(d_u32) = u32::try_from(d_idx) else { return 1 };
    let Ok(q_stride_u32) = u32::try_from(q_tok_stride_bytes / 4) else { return 1 };
    let Ok(nq_u32) = u32::try_from(n_q) else { return 1 };
    let Ok(nb_u32) = u32::try_from(n_blocks) else { return 1 };
    let Ok(bs_u32) = u32::try_from(block_size) else { return 1 };
    let has_lower = !q_lower.is_null();
    let lower_ptr = if has_lower { q_lower } else { q_pos };
    launch_with(
        KernelKey::base("qsa_score_blocks_f32"),
        stream,
        [nb_u32.div_ceil(8), nq_u32, 1],
        |a| {
            a.buffer("q_idx", addr(q_idx))
                .buffer("k_blk", addr(k_blk))
                .buffer("q_pos", addr(q_pos))
                .buffer("q_lower", addr(lower_ptr))
                .buffer("scores", addr(scores))
                .u32("d_idx", d_u32)
                .u32("q_tok_stride", q_stride_u32)
                .u32("n_q", nq_u32)
                .u32("n_blocks", nb_u32)
                .u32("block_size", bs_u32)
                .f32("scale", scale)
                .u32("has_lower", u32::from(has_lower))
        },
    )
}

/// Exact streaming bitonic top-K block selector (`sink + top_k + local`).
#[allow(clippy::too_many_arguments)]
pub fn try_qsa_select_blocks_i32(
    scores: *const c_void,
    q_pos: *const c_void,
    q_lower: *const c_void,
    selected_blocks: *mut c_void,
    selected_counts: *mut c_void,
    n_q: usize,
    n_blocks: usize,
    block_size: usize,
    sink_blocks: usize,
    top_blocks: usize,
    local_blocks: usize,
    max_selected: usize,
    stream: Stream,
) -> CudaError {
    if scores.is_null()
        || q_pos.is_null()
        || selected_blocks.is_null()
        || selected_counts.is_null()
        || block_size == 0
        || max_selected == 0
        || top_blocks > QSA_MAX_TOP_BLOCKS
    {
        return 1;
    }
    if n_q == 0 {
        return 0;
    }
    let Ok(nq_u32) = u32::try_from(n_q) else { return 1 };
    let Ok(nb_u32) = u32::try_from(n_blocks) else { return 1 };
    let Ok(bs_u32) = u32::try_from(block_size) else { return 1 };
    let Ok(sink_u32) = u32::try_from(sink_blocks) else { return 1 };
    let Ok(top_u32) = u32::try_from(top_blocks) else { return 1 };
    let Ok(loc_u32) = u32::try_from(local_blocks) else { return 1 };
    let Ok(max_u32) = u32::try_from(max_selected) else { return 1 };
    let Some(cap) = topk_cap_for(top_u32) else { return 1 };
    let has_lower = !q_lower.is_null();
    let lower_ptr = if has_lower { q_lower } else { q_pos };
    launch_with(qsa_select_key(cap), stream, [nq_u32, 1, 1], |a| {
        a.buffer("scores", addr(scores))
            .buffer("q_pos", addr(q_pos))
            .buffer("q_lower", addr(lower_ptr))
            .buffer("selected_blocks", addr(selected_blocks))
            .buffer("selected_counts", addr(selected_counts))
            .u32("n_q", nq_u32)
            .u32("n_blocks", nb_u32)
            .u32("block_size", bs_u32)
            .u32("sink_blocks", sink_u32)
            .u32("top_blocks", top_u32)
            .u32("local_blocks", loc_u32)
            .u32("max_selected", max_u32)
            .u32("has_lower", u32::from(has_lower))
    })
}

/// O(K) Sparse FlashAttention-2 reading only `selected_blocks[0..selected_counts[tok]]`.
/// Strides `q_s1_bytes`, `q_s2_bytes` are between Q heads and Q tokens (in bytes).
/// Strides `k_s1_bytes`, `k_s2_bytes` (and `v_*`) are between KV tokens and KV heads (in bytes).
#[allow(clippy::too_many_arguments)]
pub fn try_qsa_fattn_sparse(
    kv_format: QsaKvFormat,
    q: *const c_void,
    k: *const c_void,
    v: *const c_void,
    selected_blocks: *const c_void,
    selected_counts: *const c_void,
    q_pos: *const c_void,
    q_lower: *const c_void,
    dst: *mut c_void,
    d: usize,
    h_q: usize,
    h_kv: usize,
    n_q: usize,
    n_kv: usize,
    block_size: usize,
    max_selected: usize,
    scale: f32,
    q_s1_bytes: usize,
    q_s2_bytes: usize,
    k_s1_bytes: usize,
    k_s2_bytes: usize,
    v_s1_bytes: usize,
    v_s2_bytes: usize,
    stream: Stream,
) -> CudaError {
    let unit = kv_format.unit_bytes();
    if q.is_null()
        || k.is_null()
        || v.is_null()
        || selected_blocks.is_null()
        || selected_counts.is_null()
        || q_pos.is_null()
        || dst.is_null()
        || d == 0
        || d > QSA_MAX_HEAD_DIM
        || h_q == 0
        || h_kv == 0
        || h_q % h_kv != 0
        || block_size == 0
        || max_selected == 0
        || q_s1_bytes % 4 != 0
        || q_s2_bytes % 4 != 0
        || k_s1_bytes % unit != 0
        || k_s2_bytes % unit != 0
        || v_s1_bytes % unit != 0
        || v_s2_bytes % unit != 0
        || (kv_format == QsaKvFormat::F8E4M3 && (d % 4 != 0 || k_s2_bytes.min(v_s2_bytes) < d + 4))
        || (kv_format == QsaKvFormat::Q80 && d % 32 != 0)
    {
        return 1;
    }
    if n_q == 0 {
        return 0;
    }
    let Ok(d_u32) = u32::try_from(d) else { return 1 };
    let Ok(hq_u32) = u32::try_from(h_q) else { return 1 };
    let Ok(hkv_u32) = u32::try_from(h_kv) else { return 1 };
    let Ok(nq_u32) = u32::try_from(n_q) else { return 1 };
    let Ok(nkv_u32) = u32::try_from(n_kv) else { return 1 };
    let Ok(bs_u32) = u32::try_from(block_size) else { return 1 };
    let Ok(ms_u32) = u32::try_from(max_selected) else { return 1 };
    let has_lower = !q_lower.is_null();
    let lower_ptr = if has_lower { q_lower } else { q_pos };
    launch_with(
        kv_format_key("qsa_fattn_sparse", kv_format),
        stream,
        [hq_u32, nq_u32, 1],
        |a| {
            let a = a.buffer("q", addr(q));
            let a = if kv_format.unit_bytes() == 4 {
                a.buffer("kf", addr(k)).buffer("vf", addr(v))
            } else {
                a.buffer("k16", addr(k)).buffer("v16", addr(v))
            };
            a.buffer("selected_blocks", addr(selected_blocks))
                .buffer("selected_counts", addr(selected_counts))
                .buffer("q_pos", addr(q_pos))
                .buffer("q_lower", addr(lower_ptr))
                .buffer("dst", addr(dst))
                .u32("d", d_u32)
                .u32("h_q", hq_u32)
                .u32("h_kv", hkv_u32)
                .u32("n_q", nq_u32)
                .u32("n_kv", nkv_u32)
                .u32("block_size", bs_u32)
                .u32("max_selected", ms_u32)
                .f32("scale", scale)
                .u32("has_lower", u32::from(has_lower))
                .u64("q_s1", (q_s1_bytes / 4) as u64)
                .u64("q_s2", (q_s2_bytes / 4) as u64)
                .u64("k_s1", (k_s1_bytes / unit) as u64)
                .u64("k_s2", (k_s2_bytes / unit) as u64)
                .u64("v_s1", (v_s1_bytes / unit) as u64)
                .u64("v_s2", (v_s2_bytes / unit) as u64)
        },
    )
}
