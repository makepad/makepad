//! Graph-capturable MiniMax Sparse Attention (MSA) Splash kernels
//! (`kernels/splash/llm_msa.splash`) compiled into the CUDA primary context:
//!   - `msa_pool_k_blocks`: pooled KV block descriptors (F32 & F16 KV).
//!   - `msa_block_scores_f32`: GQA group-mean block descriptor scoring.
//!   - `msa_select_blocks_topk_f32`: sink + local window + strict-order top-k
//!     block selection with dense short-context bypass and arbitrary 1M+ context.
//!   - `msa_sparse_attn`: GQA online-softmax block-sparse attention (F32 & F16 KV).
//!   - `msa_partial_rope_f32`: partial NeoX RoPE (e.g. 0.5 factor) + YaRN/NTK.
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

pub const MSA_SPLASH_SOURCES: &[(&str, &str)] =
    &[("kernels/splash/llm_msa.splash", include_str!("../kernels/splash/llm_msa.splash"))];

/// Maximum head dimension supported by `msa_sparse_attn` (2 scalar registers per thread
/// across 128 threads = 256, zero `.local` spills).
pub const MSA_MAX_HEAD_DIM: usize = 256;

/// Upper bound on the number of unique selected KV blocks per `(token, kv_head)`
/// given MSA block selection parameters.
#[inline]
pub const fn msa_max_selected_blocks(
    block_size: usize,
    sink_blocks: usize,
    top_k_blocks: usize,
    local_window: usize,
    dense_threshold: usize,
) -> usize {
    if block_size == 0 {
        return 0;
    }
    let local_blocks = if local_window == 0 {
        0
    } else {
        local_window.div_ceil(block_size) + 1
    };
    let sparse_cap = sink_blocks + top_k_blocks + local_blocks;
    let dense_cap = dense_threshold.div_ceil(block_size);
    if sparse_cap > dense_cap {
        sparse_cap
    } else {
        dense_cap
    }
}

/// YaRN/NTK ramp correction bounds `(corr0, corr1)` matching `rope_multi`.
#[inline]
pub fn msa_yarn_corr_dims(
    rope_dim: u32,
    n_ctx_orig: u32,
    freq_base: f32,
    beta_fast: f32,
    beta_slow: f32,
) -> (f32, f32) {
    let d = rope_dim as f32;
    let inv_denom = 1.0 / (2.0 * freq_base.ln());
    let corr = |n_rot: f32| -> f32 {
        d * ((n_ctx_orig as f32 / (n_rot * 2.0 * std::f32::consts::PI)).ln()) * inv_denom
    };
    let corr0 = corr(beta_fast).floor().max(0.0);
    let corr1 = corr(beta_slow).ceil().min((d - 1.0).max(0.0));
    (corr0, corr1)
}

// ---- specializations ---------------------------------------------------------------

fn kv_f16_key(name: &'static str, kv_f16: bool) -> KernelKey {
    KernelKey::new(name, &[("kv_f16", u32::from(kv_f16))])
}

/// Every MSA kernel specialization that may be launched during CUDA Graph capture.
pub fn msa_specs() -> Vec<KernelKey> {
    vec![
        kv_f16_key("msa_pool_k_blocks", false),
        kv_f16_key("msa_pool_k_blocks", true),
        KernelKey::base("msa_block_scores_f32"),
        KernelKey::base("msa_select_blocks_topk_f32"),
        kv_f16_key("msa_sparse_attn", false),
        kv_f16_key("msa_sparse_attn", true),
        KernelKey::base("msa_partial_rope_f32"),
    ]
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
            *slot = Some(Library::new(MSA_SPLASH_SOURCES)?);
        }
        slot.as_mut().unwrap().compile_constants(key.name, device.arch, key.constants())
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
                eprintln!("Splash CUDA MSA {what}: {e}");
                900
            }
            LaunchErr::Other(e) => {
                eprintln!("Splash CUDA MSA {what}: {e}");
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
    Ok(cache().get_mut(&ordinal).unwrap().modules.entry(key).or_insert(module).clone())
}

/// Preloads every MSA kernel specialization on `ordinal` so CUDA Graph capture
/// never triggers compilation.
pub fn preload_llm_msa_kernels(ordinal: i32) -> Result<(), String> {
    let (device, missing) = {
        let mut caches = cache();
        let entry = ensure_device(&mut caches, ordinal)?;
        let missing: Vec<_> =
            msa_specs().into_iter().filter(|k| !entry.modules.contains_key(k)).collect();
        (entry.device.clone(), missing)
    };
    if missing.is_empty() {
        return Ok(());
    }
    let compiled = missing
        .iter()
        .map(|&key| Ok((key, compile_ptx(&device, key)?)))
        .collect::<Result<Vec<_>, String>>()?;
    let mut loaded = Vec::with_capacity(compiled.len());
    for (key, ptx) in compiled {
        loaded.push((key, Arc::new(device.load_ptx(key.name, &ptx)?)));
    }
    let mut caches = cache();
    let entry = caches.get_mut(&ordinal).unwrap();
    for (key, module) in loaded {
        entry.modules.entry(key).or_insert(module);
    }
    Ok(())
}

fn aligned(ptr: *const c_void, to: usize) -> bool {
    ptr as usize % to == 0
}

fn launch(
    key: KernelKey,
    stream: Stream,
    grid: [u32; 3],
    buffers: &[(&str, *const c_void)],
    set: impl FnOnce(PtxArgs<'_>) -> PtxArgs<'_>,
) -> CudaError {
    if grid.contains(&0) {
        return 0;
    }
    if grid[0] > i32::MAX as u32
        || grid[1] > 65535
        || grid[2] > 65535
        || buffers.iter().any(|b| b.1.is_null())
    {
        return 1;
    }
    let run = || -> Result<(), LaunchErr> {
        let module = get_module(current_device_ordinal()?, key, stream)?;
        let mut args = module.args();
        for &(name, ptr) in buffers {
            args = args.buffer(name, ptr as usize as u64);
        }
        let args = set(args);
        unsafe { module.launch(&args, grid, stream) }.map_err(LaunchErr::Other)
    };
    match run() {
        Ok(()) => 0,
        Err(e) => e.status(key.name),
    }
}

// ---- public launchers --------------------------------------------------------------

/// Pool K-cache rows into mean block descriptors for blocks `[first_block .. first_block + n_blocks_update)`.
#[allow(clippy::too_many_arguments)]
pub unsafe fn try_msa_pool_k_blocks(
    k: *const c_void,
    k_summary: *mut f32,
    head_dim: i32,
    n_head_kv: i32,
    block_size: i32,
    seq_len: i32,
    first_block: i32,
    n_blocks_update: i32,
    kv_f16: bool,
    k_nb1: usize,
    k_nb2: usize,
    sum_nb1: usize,
    sum_nb2: usize,
    stream: Stream,
) -> CudaError {
    let k_elem = if kv_f16 { 2 } else { 4 };
    if head_dim <= 0
        || n_head_kv <= 0
        || block_size <= 0
        || seq_len < 0
        || first_block < 0
        || n_blocks_update < 0
        || k_nb1 % k_elem != 0
        || k_nb2 % k_elem != 0
        || sum_nb1 % 4 != 0
        || sum_nb2 % 4 != 0
        || !aligned(k, k_elem)
        || !aligned(k_summary.cast(), 4)
    {
        return 1;
    }
    if seq_len == 0 || n_blocks_update == 0 {
        return 0;
    }
    launch(
        kv_f16_key("msa_pool_k_blocks", kv_f16),
        stream,
        [n_blocks_update as u32, n_head_kv as u32, 1],
        &[("k_f32", k), ("k_f16", k), ("k_summary", k_summary.cast())],
        |a| {
            a.u32("head_dim", head_dim as u32)
                .u32("block_size", block_size as u32)
                .u32("seq_len", seq_len as u32)
                .u32("first_block", first_block as u32)
                .u64("k_s1", (k_nb1 / k_elem) as u64)
                .u64("k_s2", (k_nb2 / k_elem) as u64)
                .u64("sum_s1", (sum_nb1 / 4) as u64)
                .u64("sum_s2", (sum_nb2 / 4) as u64)
        },
    )
}

/// Score every KV block descriptor against GQA-group-averaged queries.
#[allow(clippy::too_many_arguments)]
pub unsafe fn try_msa_block_scores_f32(
    q: *const f32,
    k_summary: *const f32,
    q_pos: *const i32,
    scores: *mut f32,
    head_dim: i32,
    n_head: i32,
    n_head_kv: i32,
    n_q: i32,
    n_blocks: i32,
    block_size: i32,
    attn_scale: f32,
    q_nb1: usize,
    q_nb2: usize,
    sum_nb1: usize,
    sum_nb2: usize,
    sc_nb1: usize,
    sc_nb2: usize,
    stream: Stream,
) -> CudaError {
    if head_dim <= 0
        || n_head <= 0
        || n_head_kv <= 0
        || n_head % n_head_kv != 0
        || n_q < 0
        || n_blocks <= 0
        || block_size <= 0
        || q_nb1 % 4 != 0
        || q_nb2 % 4 != 0
        || sum_nb1 % 4 != 0
        || sum_nb2 % 4 != 0
        || sc_nb1 % 4 != 0
        || sc_nb2 % 4 != 0
        || !aligned(q.cast(), 4)
        || !aligned(k_summary.cast(), 4)
        || !aligned(q_pos.cast(), 4)
        || !aligned(scores.cast(), 4)
    {
        return 1;
    }
    if n_q == 0 {
        return 0;
    }
    let gqa = (n_head / n_head_kv) as u32;
    let grid_x = (n_blocks as u32).div_ceil(4);
    launch(
        KernelKey::base("msa_block_scores_f32"),
        stream,
        [grid_x, n_head_kv as u32, n_q as u32],
        &[
            ("q", q.cast()),
            ("k_summary", k_summary.cast()),
            ("q_pos", q_pos.cast()),
            ("scores", scores.cast()),
        ],
        |a| {
            a.u32("head_dim", head_dim as u32)
                .u32("gqa", gqa)
                .u32("n_blocks", n_blocks as u32)
                .u32("block_size", block_size as u32)
                .f32("attn_scale", attn_scale)
                .u64("q_s1", (q_nb1 / 4) as u64)
                .u64("q_s2", (q_nb2 / 4) as u64)
                .u64("sum_s1", (sum_nb1 / 4) as u64)
                .u64("sum_s2", (sum_nb2 / 4) as u64)
                .u64("sc_s1", (sc_nb1 / 4) as u64)
                .u64("sc_s2", (sc_nb2 / 4) as u64)
        },
    )
}

/// Exact sink + local window + strict-order top-k block selection per `(tok, kv_head)`.
#[allow(clippy::too_many_arguments)]
pub unsafe fn try_msa_select_blocks_topk_f32(
    scores: *const f32,
    q_pos: *const i32,
    selected_blocks: *mut i32,
    selected_counts: *mut u32,
    n_head_kv: i32,
    n_q: i32,
    n_blocks: i32,
    block_size: i32,
    sink_blocks: i32,
    top_k_blocks: i32,
    local_window: i32,
    dense_threshold: i32,
    max_selected: i32,
    sc_nb1: usize,
    sc_nb2: usize,
    sel_nb1: usize,
    sel_nb2: usize,
    cnt_nb1: usize,
    stream: Stream,
) -> CudaError {
    if n_head_kv <= 0
        || n_q < 0
        || n_blocks <= 0
        || block_size <= 0
        || sink_blocks < 0
        || top_k_blocks < 0
        || local_window < 0
        || dense_threshold < 0
        || max_selected <= 0
        || sc_nb1 % 4 != 0
        || sc_nb2 % 4 != 0
        || sel_nb1 % 4 != 0
        || sel_nb2 % 4 != 0
        || cnt_nb1 % 4 != 0
        || !aligned(scores.cast(), 4)
        || !aligned(q_pos.cast(), 4)
        || !aligned(selected_blocks.cast(), 4)
        || !aligned(selected_counts.cast(), 4)
    {
        return 1;
    }
    if n_q == 0 {
        return 0;
    }
    launch(
        KernelKey::base("msa_select_blocks_topk_f32"),
        stream,
        [n_head_kv as u32, n_q as u32, 1],
        &[
            ("scores", scores.cast()),
            ("q_pos", q_pos.cast()),
            ("selected_blocks", selected_blocks.cast()),
            ("selected_counts", selected_counts.cast()),
        ],
        |a| {
            a.u32("n_blocks", n_blocks as u32)
                .u32("block_size", block_size as u32)
                .u32("sink_blocks", sink_blocks as u32)
                .u32("top_k_blocks", top_k_blocks as u32)
                .u32("local_window", local_window as u32)
                .u32("dense_threshold", dense_threshold as u32)
                .u32("max_selected", max_selected as u32)
                .u64("sc_s1", (sc_nb1 / 4) as u64)
                .u64("sc_s2", (sc_nb2 / 4) as u64)
                .u64("sel_s1", (sel_nb1 / 4) as u64)
                .u64("sel_s2", (sel_nb2 / 4) as u64)
                .u64("cnt_s1", (cnt_nb1 / 4) as u64)
        },
    )
}

/// GQA online-softmax block-sparse attention over selected KV blocks (`head_dim <= 256`).
#[allow(clippy::too_many_arguments)]
pub unsafe fn try_msa_sparse_attn(
    q: *const f32,
    k: *const c_void,
    v: *const c_void,
    q_pos: *const i32,
    selected_blocks: *const i32,
    selected_counts: *const u32,
    out: *mut f32,
    head_dim: i32,
    n_head: i32,
    n_head_kv: i32,
    n_q: i32,
    block_size: i32,
    seq_len: i32,
    attn_scale: f32,
    kv_f16: bool,
    q_nb1: usize,
    q_nb2: usize,
    k_nb1: usize,
    k_nb2: usize,
    v_nb1: usize,
    v_nb2: usize,
    sel_nb1: usize,
    sel_nb2: usize,
    cnt_nb1: usize,
    o_nb1: usize,
    o_nb2: usize,
    stream: Stream,
) -> CudaError {
    let kv_elem = if kv_f16 { 2 } else { 4 };
    if head_dim <= 0
        || head_dim as usize > MSA_MAX_HEAD_DIM
        || n_head <= 0
        || n_head_kv <= 0
        || n_head % n_head_kv != 0
        || n_q < 0
        || block_size <= 0
        || seq_len <= 0
        || q_nb1 % 4 != 0
        || q_nb2 % 4 != 0
        || k_nb1 % kv_elem != 0
        || k_nb2 % kv_elem != 0
        || v_nb1 % kv_elem != 0
        || v_nb2 % kv_elem != 0
        || sel_nb1 % 4 != 0
        || sel_nb2 % 4 != 0
        || cnt_nb1 % 4 != 0
        || o_nb1 % 4 != 0
        || o_nb2 % 4 != 0
        || !aligned(q.cast(), 4)
        || !aligned(k, kv_elem)
        || !aligned(v, kv_elem)
        || !aligned(q_pos.cast(), 4)
        || !aligned(selected_blocks.cast(), 4)
        || !aligned(selected_counts.cast(), 4)
        || !aligned(out.cast(), 4)
    {
        return 1;
    }
    if n_q == 0 {
        return 0;
    }
    let gqa = (n_head / n_head_kv) as u32;
    launch(
        kv_f16_key("msa_sparse_attn", kv_f16),
        stream,
        [n_head as u32, n_q as u32, 1],
        &[
            ("q", q.cast()),
            ("k_f32", k),
            ("k_f16", k),
            ("v_f32", v),
            ("v_f16", v),
            ("q_pos", q_pos.cast()),
            ("selected_blocks", selected_blocks.cast()),
            ("selected_counts", selected_counts.cast()),
            ("out", out.cast()),
        ],
        |a| {
            a.u32("head_dim", head_dim as u32)
                .u32("gqa", gqa)
                .u32("block_size", block_size as u32)
                .u32("seq_len", seq_len as u32)
                .f32("attn_scale", attn_scale)
                .u64("q_s1", (q_nb1 / 4) as u64)
                .u64("q_s2", (q_nb2 / 4) as u64)
                .u64("k_s1", (k_nb1 / kv_elem) as u64)
                .u64("k_s2", (k_nb2 / kv_elem) as u64)
                .u64("v_s1", (v_nb1 / kv_elem) as u64)
                .u64("v_s2", (v_nb2 / kv_elem) as u64)
                .u64("sel_s1", (sel_nb1 / 4) as u64)
                .u64("sel_s2", (sel_nb2 / 4) as u64)
                .u64("cnt_s1", (cnt_nb1 / 4) as u64)
                .u64("o_s1", (o_nb1 / 4) as u64)
                .u64("o_s2", (o_nb2 / 4) as u64)
        },
    )
}

/// Partial NeoX RoPE (rotates `[0 .. rope_dim)`, preserves `[rope_dim .. head_dim)`),
/// supporting YaRN/NTK 1M-context frequency scaling. Safe in-place (`src == dst`).
#[allow(clippy::too_many_arguments)]
pub unsafe fn try_msa_partial_rope_f32(
    src: *const f32,
    pos: *const i32,
    dst: *mut f32,
    head_dim: i32,
    rope_dim: i32,
    n_head: i32,
    n_q: i32,
    n_ctx_orig: i32,
    freq_base: f32,
    freq_scale: f32,
    ext_factor: f32,
    attn_factor: f32,
    beta_fast: f32,
    beta_slow: f32,
    s_nb1: usize,
    s_nb2: usize,
    d_nb1: usize,
    d_nb2: usize,
    stream: Stream,
) -> CudaError {
    if head_dim <= 0
        || rope_dim <= 0
        || rope_dim > head_dim
        || rope_dim % 2 != 0
        || n_head <= 0
        || n_q < 0
        || n_ctx_orig <= 0
        || s_nb1 % 4 != 0
        || s_nb2 % 4 != 0
        || d_nb1 % 4 != 0
        || d_nb2 % 4 != 0
        || !aligned(src.cast(), 4)
        || !aligned(pos.cast(), 4)
        || !aligned(dst.cast(), 4)
    {
        return 1;
    }
    if n_q == 0 {
        return 0;
    }
    let (corr0, corr1) = if ext_factor != 0.0 {
        msa_yarn_corr_dims(rope_dim as u32, n_ctx_orig as u32, freq_base, beta_fast, beta_slow)
    } else {
        (0.0, 0.0)
    };
    launch(
        KernelKey::base("msa_partial_rope_f32"),
        stream,
        [n_head as u32, n_q as u32, 1],
        &[("src", src.cast()), ("pos", pos.cast()), ("dst", dst.cast())],
        |a| {
            a.u32("head_dim", head_dim as u32)
                .u32("rope_dim", rope_dim as u32)
                .f32("freq_base", freq_base)
                .f32("freq_scale", freq_scale)
                .f32("ext_factor", ext_factor)
                .f32("attn_factor", attn_factor)
                .f32("corr0", corr0)
                .f32("corr1", corr1)
                .u64("s_s1", (s_nb1 / 4) as u64)
                .u64("s_s2", (s_nb2 / 4) as u64)
                .u64("d_s1", (d_nb1 / 4) as u64)
                .u64("d_s2", (d_nb2 / 4) as u64)
        },
    )
}
