//! CSA2 uses one device-resident index list for Full, Reindex and Reuse.
pub const CSA2_SPLASH_SOURCES: &[(&str, &str)] =
    &[("kernels/splash/llm_csa2.splash", include_str!("../kernels/splash/llm_csa2.splash"))];

pub const CSA2_KERNELS: [&str; 5] = [
    "csa2_quantize_kv_fp4",
    "csa2_indexer_score_f32",
    "csa2_select_topk_i32",
    "csa2_sparse_attn_d512_fp4",
    "engram_gate_inject_f32",
];

use crate::llm_ops::{CudaError, Stream};
use crate::splash_llm::{launch, preload_keys, KernelKey};
use std::ffi::c_void;

pub const CSA2_KV_BYTES: usize = 288;
pub const CSA2_INDEX_BYTES: usize = 132;
pub const CSA2_TOP_K: u32 = 512;

pub fn preload_llm_csa2_kernels(ordinal: i32) -> Result<(), String> {
    preload_keys(ordinal, &CSA2_KERNELS.map(KernelKey::base))
}

/// Positions are inclusive, nonnegative device i32s, one per query.
/// Full rows have room for the entire history. Reindex rows contain unique
/// positions from the parent, with a device count per row and padding to stride.
#[derive(Clone, Copy)]
pub enum Csa2Candidates {
    Full { capacity: u32 },
    Reindex { indices: *const c_void, counts: *const c_void, stride: u32 },
}

impl Csa2Candidates {
    fn bindings(self, positions: *const c_void) -> (u32, u32, *const c_void, *const c_void) {
        match self {
            Self::Full { capacity } => (capacity, 0, positions, positions),
            Self::Reindex { indices, counts, stride } => (stride, 1, indices, counts),
        }
    }
}

/// Pack contiguous f32 rows of 512 KV and 128 index channels. Offset the
/// destination pointers to append to an existing cache. For decoupled RoPE,
/// pass the rotated 64-channel f32 key and its separate f16 destination.
pub fn try_csa2_quantize_kv_fp4(
    kv: *const c_void,
    k_idx: *const c_void,
    packed: *mut c_void,
    index: *mut c_void,
    rotary: Option<(*const c_void, *mut c_void)>,
    n_tokens: u32,
    stream: Stream,
) -> CudaError {
    let (k_pe, rope) = rotary.unwrap_or((kv, packed));
    launch("csa2_quantize_kv_fp4", stream, [n_tokens, 1, 1],
        &[("kv", kv), ("k_idx", k_idx), ("packed", packed), ("index", index),
          ("k_pe", k_pe), ("rope", rope)],
        &[("separate", rotary.is_some() as u32)], &[])
}

/// Score [query, 32, 128] against the packed index. Only causal candidate
/// slots in each score row are written. Pass the same pool to selection.
pub fn try_csa2_indexer_score_f32(
    q_idx: *const c_void,
    weights: *const c_void,
    index: *const c_void,
    q_pos: *const c_void,
    pool: Csa2Candidates,
    scores: *mut c_void,
    n_q: u32,
    stream: Stream,
) -> CudaError {
    let (stride, reindex, candidates, counts) = pool.bindings(q_pos);
    if stride == 0 || stride > i32::MAX as u32 { return 1 }
    launch("csa2_indexer_score_f32", stream, [stride.div_ceil(8), n_q, 1],
        &[("q_idx", q_idx), ("weights", weights), ("index", index), ("q_pos", q_pos),
          ("candidates", candidates), ("counts", counts), ("scores", scores)],
        &[("reindex", reindex), ("stride", stride)], &[])
}

/// Write the union of the top 512 and the causal window, with row stride
/// 512 + window and device counts. Dense rows are in chronological order.
pub fn try_csa2_select_topk_i32(
    scores: *const c_void,
    q_pos: *const c_void,
    pool: Csa2Candidates,
    selected: *mut c_void,
    selected_counts: *mut c_void,
    window: u32,
    n_q: u32,
    stream: Stream,
) -> CudaError {
    let (stride, reindex, candidates, counts) = pool.bindings(q_pos);
    if stride == 0 || stride > i32::MAX as u32 || window > CSA2_TOP_K || n_q > 65535 {
        return 1;
    }
    launch("csa2_select_topk_i32", stream, [n_q, 1, 1],
        &[("scores", scores), ("q_pos", q_pos), ("candidates", candidates), ("counts", counts),
          ("selected", selected), ("selected_counts", selected_counts)],
        &[("reindex", reindex), ("stride", stride), ("window", window)], &[])
}

/// Full and Reindex consume selection output directly. For Reuse supply the
/// parent's causal indices and counts without score or selection launches.
/// Q and out are [query, 64, 512]. Unified Q/K have a rotated 64-channel
/// suffix. Decoupled RoPE adds a rotated f32 query and packed f16 key instead.
pub fn try_csa2_sparse_attn_d512_fp4(
    q: *const c_void,
    packed: *const c_void,
    rotary: Option<(*const c_void, *const c_void)>,
    selected: *const c_void,
    selected_counts: *const c_void,
    stride: u32,
    scale: f32,
    out: *mut c_void,
    n_q: u32,
    stream: Stream,
) -> CudaError {
    if stride == 0 || stride.checked_mul(n_q).is_none() || !scale.is_finite() { return 1 }
    let (q_pe, rope) = rotary.unwrap_or((q, packed));
    launch("csa2_sparse_attn_d512_fp4", stream, [8, n_q, 1],
        &[("q", q), ("packed", packed), ("q_pe", q_pe), ("rope", rope),
          ("selected", selected), ("selected_counts", selected_counts), ("out", out)],
        &[("stride", stride), ("separate", rotary.is_some() as u32)], &[("scale", scale)])
}

/// Gate projected Engram key/value rows against collapsed context h. Norm
/// weights [d] and post [4] are shared. Update [token, 4, d] in place.
pub fn try_engram_gate_inject_f32(
    h: *const c_void,
    key: *const c_void,
    value: *const c_void,
    q_norm: *const c_void,
    k_norm: *const c_void,
    post: *const c_void,
    streams: *mut c_void,
    d: u32,
    n_tokens: u32,
    eps: f32,
    stream: Stream,
) -> CudaError {
    if d == 0 || d > i32::MAX as u32 || !eps.is_finite() || eps <= 0.0 { return 1 }
    launch("engram_gate_inject_f32", stream, [n_tokens, 1, 1],
        &[("h", h), ("key", key), ("value", value), ("q_norm", q_norm),
          ("k_norm", k_norm), ("post", post), ("streams", streams)],
        &[("d", d)], &[("eps", eps)])
}
