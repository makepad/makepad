//! Graph-capturable NemoChonk kernels. All buffers are device pointers.
//! Dimensions are in elements, with the rightmost dimension contiguous.
//! Callers must provide the specified extents and keep buffers live through
//! stream completion. Vectorized f32 rows require 16-byte alignment.
use crate::llm_ops::{CudaError, Stream};
use crate::splash_llm::{decode::{launch, preload_keys}, KernelKey};
use std::ffi::c_void;

pub const NEMOCHONK_SPLASH_SOURCES: &[(&str, &str)] = &[(
    "kernels/splash/llm_nemochonk.splash", include_str!("../kernels/splash/llm_nemochonk.splash"),
)];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MixKind {
    F32,
    Bf16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CacheKind {
    F16,
    Fp8,
    /// E4M3 values multiplied by a separate f32 scale per position.
    Fp8Scaled,
}

impl CacheKind {
    fn key(self, name: &'static str) -> KernelKey {
        KernelKey::new(name, &[("fp8", u32::from(self != Self::F16)), ("scaled", u32::from(self == Self::Fp8Scaled))])
    }

    fn scale(self, data: *const c_void, scale: *const f32) -> *const c_void {
        if self == Self::Fp8Scaled { scale.cast() } else { data }
    }
}

fn write_key(kind: MixKind) -> KernelKey {
    KernelKey::new("wide_res_write_f32", &[("bf16", u32::from(kind == MixKind::Bf16))])
}

pub fn nemochonk_specs() -> Vec<KernelKey> {
    let mut keys = vec![
        KernelKey::base("wide_res_read_rms_f32"),
        write_key(MixKind::F32),
        write_key(MixKind::Bf16),
        KernelKey::base("gdp_recurrence_r3_d128_v64"),
        KernelKey::base("gdp_gate_norm_f32"),
        KernelKey::base("nemochonk_select_topk_2048_i32"),
    ];
    for kind in [CacheKind::F16, CacheKind::Fp8, CacheKind::Fp8Scaled] {
        keys.push(kind.key("nemochonk_indexer_score_f32"));
        keys.push(kind.key("nemochonk_sparse_mqa_d256"));
    }
    keys
}

/// Shares the decode module cache. Preload before capturing the stream.
pub fn preload_llm_nemochonk_kernels(ordinal: i32) -> Result<(), String> {
    preload_keys(ordinal, nemochonk_specs())
}

/// Reduce [tokens, 3, d] with read_w[3], normalize with norm[d] into dst[tokens, d].
pub unsafe fn try_wide_res_read_rms_f32(
    streams: *const f32, read_w: *const f32, norm: *const f32, dst: *mut f32,
    d: u32, tokens: u32, stream: Stream,
) -> CudaError {
    if d == 0 { return 1 }
    launch(KernelKey::base("wide_res_read_rms_f32"), stream, [tokens, 1, 1],
        &[("streams", streams.cast()), ("read_w", read_w.cast()), ("norm", norm.cast()), ("dst", dst.cast())],
        |a| a.u32("d", d))
}

/// In-place stream update. mix[j + 3*s] maps input j to output s.
pub unsafe fn try_wide_res_write_f32(
    streams: *mut f32, write_w: *const f32, mix: *const c_void, kind: MixKind,
    y: *const f32, d: u32, tokens: u32, stream: Stream,
) -> CudaError {
    let Some(n) = d.checked_mul(tokens) else { return 1 };
    if d == 0 { return 1 }
    launch(write_key(kind), stream, [n.div_ceil(256), 1, 1],
        &[("streams", streams.cast()), ("write_w", write_w.cast()), ("mix32", mix), ("mix16", mix), ("y", y.cast())],
        |a| a.u32("d", d).u32("n", n))
}

/// State [seq, head, 64, 128], q/g/dst [seq, token, head, ...], k/v/beta
/// [seq, token, step, head, ...]. Pass normalized q/k, sigmoid beta, and
/// log-decay g. A nonnegative decay_min disables clamping.
pub unsafe fn try_gdp_recurrence_r3_d128_v64(
    state: *mut f32, q: *const f32, k: *const f32, v: *const f32,
    beta: *const f32, g: *const f32, dst: *mut f32, heads: u32, tokens: u32,
    seqs: u32, decay_min: f32, stream: Stream,
) -> CudaError {
    if heads == 0 || !decay_min.is_finite()
        || seqs.checked_mul(tokens).and_then(|n| n.checked_mul(heads))
            .and_then(|n| n.checked_mul(3 * 64)).is_none()
    {
        return 1;
    }
    if tokens == 0 { return 0 }
    launch(KernelKey::base("gdp_recurrence_r3_d128_v64"), stream, [heads, seqs, 1],
        &[("state", state.cast()), ("q", q.cast()), ("k", k.cast()), ("v", v.cast()),
          ("beta", beta.cast()), ("g", g.cast()), ("dst", dst.cast())],
        |a| a.u32("heads", heads).u32("tokens", tokens).f32("decay_min", decay_min))
}

/// Apply SiLU gate before per-head RMSNorm. norm is [heads, 64].
pub unsafe fn try_gdp_gate_norm_f32(
    src: *const f32, gate: *const f32, norm: *const f32, dst: *mut f32,
    heads: u32, tokens: u32, stream: Stream,
) -> CudaError {
    let Some(n) = tokens.checked_mul(heads) else { return 1 };
    if heads == 0 || n.checked_mul(64).is_none() { return 1 }
    launch(KernelKey::base("gdp_gate_norm_f32"), stream, [n, 1, 1],
        &[("src", src.cast()), ("gate", gate.cast()), ("norm", norm.cast()), ("dst", dst.cast())],
        |a| a.u32("heads", heads))
}

/// Score the causal prefix for each query with pre-scaled weights[tokens, heads].
/// positions[t] is the last visible KV row (0 <= position < stride).
/// Dense prefixes need no scores. k is [stride, 128].
pub unsafe fn try_nemochonk_indexer_score_f32(
    q: *const f32, weights: *const f32, k: *const c_void, k_scale: *const f32, kind: CacheKind,
    positions: *const i32, scores: *mut f32, heads: u32, stride: u32, tokens: u32, stream: Stream,
) -> CudaError {
    if !matches!(heads, 4 | 8) || stride == 0 || stride.checked_mul(32).is_none() { return 1 }
    if stride <= 2048 { return 0 }
    launch(kind.key("nemochonk_indexer_score_f32"), stream, [stride.div_ceil(8), tokens, 1],
        &[("q", q.cast()), ("weights", weights.cast()), ("k16", k), ("k8", k),
          ("k_scale", kind.scale(k, k_scale)), ("positions", positions.cast()), ("scores", scores.cast())],
        |a| a.u32("heads", heads).u32("stride", stride))
}

/// Write [tokens, 2048] indices ordered by descending score, then ascending
/// position. Dense rows contain the identity prefix and need no score buffer.
pub unsafe fn try_nemochonk_select_topk_2048_i32(
    scores: *const f32, positions: *const i32, selected: *mut i32,
    stride: u32, tokens: u32, stream: Stream,
) -> CudaError {
    if stride == 0 || stride > i32::MAX as u32 || tokens.checked_mul(2048).is_none() { return 1 }
    let scores = if stride <= 2048 { positions.cast() } else { scores };
    launch(KernelKey::base("nemochonk_select_topk_2048_i32"), stream, [tokens, 1, 1],
        &[("scores", scores.cast()), ("positions", positions.cast()), ("selected", selected.cast())],
        |a| a.u32("stride", stride))
}

/// q and dst are [tokens, heads, 256]. k/v are [positions, 256] without
/// RoPE. selected may be null when all visible prefixes fit in 2048 rows.
pub unsafe fn try_nemochonk_sparse_mqa_d256(
    q: *const f32, k: *const c_void, v: *const c_void, k_scale: *const f32, v_scale: *const f32,
    kind: CacheKind, positions: *const i32, selected: *const i32, dst: *mut f32,
    heads: u32, tokens: u32, stream: Stream,
) -> CudaError {
    if !matches!(heads, 16 | 32) { return 1 }
    let selected = if selected.is_null() { positions } else { selected };
    launch(kind.key("nemochonk_sparse_mqa_d256"), stream, [heads, tokens, 1],
        &[("q", q.cast()), ("k16", k), ("k8", k), ("k_scale", kind.scale(k, k_scale)),
          ("v16", v), ("v8", v), ("v_scale", kind.scale(v, v_scale)), ("positions", positions.cast()),
          ("selected", selected.cast()), ("dst", dst.cast())],
        |a| a.u32("heads", heads))
}
