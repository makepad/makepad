//! Shared gen-AI op surface for llama (and a future Metal backend).
//!
//! These Rust names are the contract. CUDA serves every one with Splash PTX
//! (`splash_llm`, `splash_llm::decode`, `splash_llm_mmq`, `splash_llm_fattn`).
//! Metal should later implement the same names with shaders — do not bury new
//! launch logic only in `makepad-llama`.

use std::ffi::c_void;

/// Stable op names a Metal backend should implement next to the CUDA kernels.
pub mod names {
    pub const DEVICE_INFO: &str = "device_info";
    pub const MMV_QUANT: &str = "mmv_quant";
    pub const MMV_QUANT_Q81: &str = "mmv_quant_q81";
    pub const MMV_QUANT_Q81_SWIGLU: &str = "mmv_quant_q81_swiglu";
    pub const MMQ_KIND_J128: &str = "mmq_kind_j128";
    pub const QUANT_KIND_INFO: &str = "quant_kind_info";
    pub const MMVF_F32_M1: &str = "mmvf_f32_m1";
    pub const MMV_F32: &str = "mmv_f32";
    pub const QUANTIZE_Q81: &str = "quantize_q81";
    pub const QUANTIZE_Q81_BATCHED: &str = "quantize_q81_batched";
    pub const QUANTIZE_MMQ_DS4: &str = "quantize_mmq_ds4";
    pub const QUANTIZE_MMQ_D4: &str = "quantize_mmq_d4";
    pub const DEQUANT_ROWS_BF16: &str = "dequant_rows_bf16";
    pub const CAST_F32_BF16: &str = "cast_f32_bf16";
    pub const CAST_F32_F16_SPLIT: &str = "cast_f32_f16_split";
    pub const CAST_CONTIGUOUS: &str = "cast_contiguous";
    pub const MUL_MAT_BATCHED: &str = "mul_mat_batched";
    pub const GET_ROWS_F32: &str = "get_rows_f32";
    pub const GET_ROWS_16: &str = "get_rows_16";
    pub const GET_ROWS_QUANT: &str = "get_rows_quant";
    pub const SET_ROWS: &str = "set_rows";
    pub const SOFTMAX_MASK: &str = "softmax_mask";
    pub const FLASH_DECODE: &str = "flash_decode";
    pub const FATTN_MMA: &str = "fattn_mma";
    pub const FATTN_VEC: &str = "fattn_vec";
    pub const NORM: &str = "norm";
    pub const LAYER_NORM: &str = "layer_norm";
    pub const RMS_NORM_MUL: &str = "rms_norm_mul";
    pub const ROPE_MULTI: &str = "rope_multi";
    pub const ROPE_VISION: &str = "rope_vision";
    pub const UPSCALE_BILINEAR: &str = "upscale_bilinear";
    pub const UPSCALE_NEAREST: &str = "upscale_nearest";
    pub const IM2COL_2D_F32: &str = "im2col_2d_f32";
    pub const UNARY: &str = "unary";
    pub const UNARY_MUL: &str = "unary_mul";
    pub const GLU: &str = "glu";
    pub const BINARY: &str = "binary";
    pub const COPY_STRIDED: &str = "copy_strided";
    pub const SSM_CONV: &str = "ssm_conv";
    pub const GATED_DELTA_NET: &str = "gated_delta_net";
    pub const SAMPLE_WEIGH: &str = "sample_weigh";
}

/// GGUF block kind passed to quantized MMV/MMQ launchers.
///
/// 0..=3 are the legacy kinds. Mixed GGUF files can also use 4..=10.
/// The Splash kernels specialize on these numbers. See `quant_kind_routes`
/// for the matmul paths available for each kind.
pub const QUANT_Q4K: i32 = 0;
pub const QUANT_Q5K: i32 = 1;
pub const QUANT_Q6K: i32 = 2;
pub const QUANT_Q80: i32 = 3;
pub const QUANT_Q3K: i32 = 4;
pub const QUANT_IQ4XS: i32 = 5;
pub const QUANT_IQ4NL: i32 = 6;
pub const QUANT_IQ3S: i32 = 7;
pub const QUANT_IQ3XXS: i32 = 8;
pub const QUANT_IQ2S: i32 = 9;
pub const QUANT_IQ2XS: i32 = 10;
pub const QUANT_MXFP4: i32 = 11;
pub const QUANT_Q2K: i32 = 12;
pub const QUANT_IQ2XXS: i32 = 13;
pub const QUANT_COUNT: i32 = 14;

/// Kinds whose weights the MMQ/MMVQ ported from llama.cpp serve but the
/// float-activation kernels (`mmv_quant`, `get_rows_quant`'s per-element
/// selector) do not.
pub const fn quant_kind_is_official_only(kind: i32) -> bool {
    kind > QUANT_Q80 && kind < QUANT_COUNT
}

/// Bits returned by `quant_kind_routes`: which quantized-matmul routes a kind
/// is verified on. Anything not set falls back to dequant-slab + cuBLAS, which
/// every kind supports.
pub const ROUTE_MMVQ: i32 = 1;
pub const ROUTE_MMQ: i32 = 2;

pub type Stream = *mut c_void;
pub type CudaError = i32;

/// What a Splash op answers for arguments it does not serve (`cudaErrorInvalidValue`).
#[cfg(any(target_os = "linux", target_os = "windows"))]
const UNSERVED: CudaError = 1;

// Ops served by `splash_llm` and `splash_llm::decode`. There is no other path, so
// arguments the Splash kernels do not serve answer `UNSERVED`.
macro_rules! splash_forward {
    ($name:ident ($($arg:ident : $ty:ty),* $(,)?) -> $ret:ty { $($path:ident)::+ }) => {
        #[doc = concat!("`", stringify!($name), "` — Splash PTX (`splash_llm::", stringify!($($path)::+), "`).")]
        #[cfg(any(target_os = "linux", target_os = "windows"))]
        #[inline]
        pub unsafe fn $name($($arg: $ty),*) -> $ret {
            crate::splash_llm::$($path)::+($($arg),*).unwrap_or(UNSERVED)
        }
    };
}

/// `device_info` — the CUDA driver API (`ptx_driver::device_info`).
#[cfg(any(target_os = "linux", target_os = "windows"))]
#[inline]
pub unsafe fn device_info(
    device: i32,
    name: *mut u8,
    name_cap: i32,
    cc_major: *mut i32,
    cc_minor: *mut i32,
    total_mem: *mut usize,
    sm_count: *mut i32,
) -> CudaError {
    crate::ptx_driver::device_info(device, name, name_cap, cc_major, cc_minor, total_mem, sm_count)
}

splash_forward!(mmv_quant(
    kind: i32,
    src0: *const c_void,
    src1: *const f32,
    dst: *mut f32,
    k: i32,
    n: i32,
    m: i32,
    src0_row_bytes: usize,
    src1_col_elems: usize,
    dst_col_elems: usize,
    stream: Stream,
) -> CudaError { decode::try_mmv_quant });

splash_forward!(quantize_q81(
    x: *const f32,
    y: *mut c_void,
    k: i32,
    stream: Stream,
) -> CudaError { decode::try_quantize_q81 });

splash_forward!(quantize_q81_batched(
    x: *const f32,
    q: *mut i8,
    d: *mut f32,
    k: i32,
    m: i32,
    col_stride: usize,
    stream: Stream,
) -> CudaError { decode::try_quantize_q81_batched });

splash_forward!(mmv_quant_q81(
    kind: i32,
    src0: *const c_void,
    y: *const c_void,
    dst: *mut f32,
    k: i32,
    n: i32,
    m: i32,
    src0_row_bytes: usize,
    dst_col_elems: usize,
    stream: Stream,
) -> CudaError { decode::try_mmv_quant_q81 });

splash_forward!(mmv_quant_q81_swiglu(
    kind: i32,
    up: *const c_void,
    gate: *const c_void,
    y: *const c_void,
    dst: *mut f32,
    k: i32,
    n: i32,
    m: i32,
    up_row_bytes: usize,
    gate_row_bytes: usize,
    stream: Stream,
) -> CudaError { decode::try_mmv_quant_q81_swiglu });

splash_forward!(mmv_quant_q81_swiglu_with_limit(
    kind: i32,
    up: *const c_void,
    gate: *const c_void,
    y: *const c_void,
    dst: *mut f32,
    k: i32,
    n: i32,
    m: i32,
    up_row_bytes: usize,
    gate_row_bytes: usize,
    swiglu_limit: f32,
    stream: Stream,
) -> CudaError { decode::try_mmv_quant_q81_swiglu_with_limit });

splash_forward!(mmvf_f32_m1(
    src0: *const f32,
    src1: *const f32,
    dst: *mut f32,
    k: i32,
    n: i32,
    m: i32,
    src0_row_elems: usize,
    src1_col_elems: usize,
    dst_col_elems: usize,
    stream: Stream,
) -> CudaError { decode::try_mmv_f32 });

splash_forward!(mmv_f32(
    src0: *const f32,
    src1: *const f32,
    dst: *mut f32,
    k: i32,
    n: i32,
    m: i32,
    src0_row_elems: usize,
    src1_col_elems: usize,
    dst_col_elems: usize,
    stream: Stream,
) -> CudaError { decode::try_mmv_f32 });

splash_forward!(dequant_rows_bf16(
    kind: i32,
    src: *const c_void,
    dst: *mut c_void,
    rows: i32,
    k: i32,
    src_row_bytes: usize,
    stream: Stream,
) -> CudaError { decode::try_dequant_rows_bf16 });

/// `quantize_mmq_ds4` — Splash PTX (`splash_llm_mmq`).
#[cfg(any(target_os = "linux", target_os = "windows"))]
#[inline]
pub unsafe fn quantize_mmq_ds4(x: *const f32, y: *mut c_void, k: i32, m: i32, stride_col: i32, stream: Stream) -> CudaError {
    crate::splash_llm_mmq::try_quantize_mmq_ds4(x, y, k, m, stride_col, stream)
}

/// Which quantized-matmul routes a kind is verified on (`ROUTE_MMVQ` decode,
/// `ROUTE_MMQ` prefill); -1 for an unknown kind. Anything not set falls back to
/// dequant + cuBLAS. IQ3_S is cleared on both: its official MMVQ/MMQ tiles disagree
/// with the (bit-exact) dequant on sm_120; q8_0 decode is the float-activation
/// `mmv_quant`. `unsafe` only for the callers' existing `unsafe` blocks.
pub const unsafe fn quant_kind_routes(kind: i32) -> i32 {
    match kind {
        QUANT_Q4K | QUANT_Q5K | QUANT_Q6K | QUANT_Q3K | QUANT_IQ4NL | QUANT_IQ4XS => ROUTE_MMVQ | ROUTE_MMQ,
        QUANT_IQ3XXS | QUANT_IQ2S | QUANT_IQ2XS | QUANT_MXFP4 | QUANT_Q2K | QUANT_IQ2XXS => ROUTE_MMVQ,
        QUANT_IQ3S | QUANT_Q80 => 0,
        _ => -1,
    }
}

/// Bytes per GGUF storage block (q8_0, iq4_nl and mxfp4 are 32-value blocks); 0 for an
/// unknown kind.
pub const unsafe fn quant_kind_block_bytes(kind: i32) -> i32 {
    match kind {
        QUANT_Q4K => 144,
        QUANT_Q5K => 176,
        QUANT_Q6K => 210,
        QUANT_Q80 => 34,
        QUANT_Q3K => 110,
        QUANT_IQ4XS => 136,
        QUANT_IQ4NL => 18,
        QUANT_IQ3S => 110,
        QUANT_IQ3XXS => 98,
        QUANT_IQ2S => 82,
        QUANT_IQ2XS => 74,
        QUANT_MXFP4 => 17,
        QUANT_Q2K => 84,
        QUANT_IQ2XXS => 66,
        _ => 0,
    }
}

/// Bytes per 256 values of a weight row; 0 for an unknown kind.
pub const unsafe fn quant_kind_bytes_per_256(kind: i32) -> i32 {
    match kind {
        QUANT_Q80 => 272,
        QUANT_IQ4NL => 144,
        QUANT_MXFP4 => 136,
        other => quant_kind_block_bytes(other),
    }
}

/// The MMQ activation scale layout: 1 = DS4 (q4_K, q5_K), 0 = D4; -1 for an
/// unknown kind. Picking the wrong one silently corrupts the result.
pub const unsafe fn quant_kind_mmq_ds4(kind: i32) -> i32 {
    match kind {
        QUANT_Q4K | QUANT_Q5K => 1,
        QUANT_Q6K | QUANT_Q3K | QUANT_IQ4XS | QUANT_IQ4NL | QUANT_IQ3S | QUANT_IQ3XXS | QUANT_IQ2S | QUANT_IQ2XS
        | QUANT_MXFP4 | QUANT_Q2K | QUANT_IQ2XXS => 0,
        _ => -1,
    }
}

/// `mmq_kind_j128` — Splash PTX (`splash_llm_mmq`).
#[cfg(any(target_os = "linux", target_os = "windows"))]
#[inline]
pub unsafe fn mmq_kind_j128(
    kind: i32,
    x: *const c_void,
    y: *const c_void,
    dst: *mut f32,
    k: i32,
    n: i32,
    m: i32,
    stride_row_x: i32,
    stride_col_dst: i32,
    nsm: i32,
    tmp_fixup: *mut f32,
    stream: Stream,
) -> CudaError {
    crate::splash_llm_mmq::try_mmq_kind_j128(
        kind, x, y, dst, k, n, m, stride_row_x, stride_col_dst, nsm, tmp_fixup, stream,
    )
}

/// `quantize_mmq_d4` — Splash PTX (`splash_llm_mmq`).
#[cfg(any(target_os = "linux", target_os = "windows"))]
#[inline]
pub unsafe fn quantize_mmq_d4(x: *const f32, y: *mut c_void, k: i32, m: i32, stride_col: i32, stream: Stream) -> CudaError {
    crate::splash_llm_mmq::try_quantize_mmq_d4(x, y, k, m, stride_col, stream)
}

splash_forward!(cast_f32_bf16(
    src: *const c_void,
    dst: *mut c_void,
    k: i32,
    m: i32,
    src_nb0: usize,
    src_nb1: usize,
    stream: Stream,
) -> CudaError { decode::try_cast_f32_bf16 });

splash_forward!(cast_f32_f16_split(
    src: *const c_void,
    hi: *mut c_void,
    lo: *mut c_void,
    k: i32,
    m: i32,
    src_nb0: usize,
    src_nb1: usize,
    stream: Stream,
) -> CudaError { decode::try_cast_f32_f16_split });

splash_forward!(mul_mat_batched(
    a_is_f16: i32,
    a: *const c_void,
    b: *const c_void,
    dst: *mut c_void,
    k: i32,
    n: i32,
    m: i32,
    ne2: i32,
    ne3: i32,
    a_ne2: i32,
    a_ne3: i32,
    a_nb0: usize,
    a_nb1: usize,
    a_nb2: usize,
    a_nb3: usize,
    b_nb0: usize,
    b_nb1: usize,
    b_nb2: usize,
    b_nb3: usize,
    d_nb0: usize,
    d_nb1: usize,
    d_nb2: usize,
    d_nb3: usize,
    stream: Stream,
) -> CudaError { decode::try_mul_mat_batched });

splash_forward!(cast_contiguous(
    src_type: i32, dst_type: i32, src: *const c_void, dst: *mut c_void,
    n: usize, stream: Stream,
) -> CudaError { decode::try_cast_contiguous });

splash_forward!(get_rows_16(
    is_bf16: i32, src: *const c_void, rows: *const i32, dst: *mut c_void,
    ne0: i32, nrows: i32, src_nb1: usize, dst_nb1: usize, stream: Stream,
) -> CudaError { decode::try_get_rows_16 });

splash_forward!(get_rows_f32(
    src: *const c_void,
    rows: *const i32,
    dst: *mut c_void,
    ne0: i32,
    nrows: i32,
    src_nb1: usize,
    dst_nb1: usize,
    stream: Stream,
) -> CudaError { decode::try_get_rows_f32 });

splash_forward!(get_rows_quant(
    kind: i32,
    src: *const c_void,
    rows: *const i32,
    dst: *mut c_void,
    ne0: i32,
    nrows: i32,
    src_nb1: usize,
    dst_nb1: usize,
    stream: Stream,
) -> CudaError { decode::try_get_rows_quant });

splash_forward!(dequant_q8_0_f16(
    src: *const c_void,
    dst: *mut c_void,
    ne0: i32,
    ne1: i32,
    ne2: i32,
    nb1: usize,
    nb2: usize,
    stream: Stream,
) -> CudaError { decode::try_dequant_q8_0_f16 });

splash_forward!(set_rows(
    dst_is_f16: i32,
    src: *const c_void,
    rows: *const i32,
    dst: *mut c_void,
    ne0: i32,
    nrows: i32,
    src_nb1: usize,
    dst_nb1: usize,
    stream: Stream,
) -> CudaError { decode::try_set_rows });

// The sampler's weighing (defined by makepad-ai-llm's `sampler.rs`): per row,
// penalised logits, the maximum, `exp_poly((l - m) / T)` summed in 1024-token
// halving-stride trees, and the heaviest `cap` tokens as rank keys. Strides are
// in floats; `out` rows are `16 + 8 * cap` bytes.
splash_forward!(sample_weigh(
    logits: *const c_void,
    logits_stride: usize,
    row_idx: *const i32,
    vocab: i32,
    rows: i32,
    pen_off: *const i32,
    pen_tok: *const u32,
    pen_val: *const f32,
    temps: *const f32,
    w: *mut f32,
    w_stride: usize,
    cmax: *mut f32,
    csum: *mut f32,
    cap: i32,
    out: *mut c_void,
    out_stride: usize,
    stream: Stream,
) -> CudaError { decode::try_sample_weigh });

splash_forward!(softmax_mask(
    x: *const c_void,
    mask: *const c_void,
    dst: *mut c_void,
    ncols: i32,
    ne1: i32,
    ne2: i32,
    scale: f32,
    x_nb1: usize,
    x_nb2: usize,
    mask_nb1: usize,
    d_nb1: usize,
    d_nb2: usize,
    stream: Stream,
) -> CudaError { try_softmax_mask });

splash_forward!(flash_decode(
    q: *const c_void,
    k: *const c_void,
    v: *const c_void,
    mask: *const c_void,
    dst: *mut c_void,
    d: i32,
    dv: i32,
    kc: i32,
    n_q: i32,
    h: i32,
    hkv: i32,
    scale: f32,
    q_nb1: usize,
    q_nb2: usize,
    k_nb1: usize,
    k_nb2: usize,
    v_nb1: usize,
    v_nb2: usize,
    m_nb1: usize,
    d_nb1: usize,
    d_nb2: usize,
    kv_q8: i32,
    stream: Stream,
) -> CudaError { decode::try_flash_decode });

/// `fattn_mma` — Splash PTX (`splash_llm_fattn::try_fattn_mma`).
#[cfg(any(target_os = "linux", target_os = "windows"))]
#[inline]
#[allow(clippy::too_many_arguments)]
pub unsafe fn fattn_mma(
    q: *const c_void,
    k: *const c_void,
    v: *const c_void,
    mask: *const c_void,
    dst: *mut c_void,
    d: i32,
    dv: i32,
    kc: i32,
    n_q: i32,
    h: i32,
    hkv: i32,
    scale: f32,
    q_nb1: usize,
    q_nb2: usize,
    k_nb1: usize,
    k_nb2: usize,
    v_nb1: usize,
    v_nb2: usize,
    m_nb1: usize,
    d_nb1: usize,
    d_nb2: usize,
    nsm: i32,
    cc: i32,
    kv_q8: i32,
    tmp_fixup: *mut f32,
    stream: Stream,
) -> CudaError {
    crate::splash_llm_fattn::try_fattn_mma(
        q, k, v, mask, dst, d, dv, kc, n_q, h, hkv, scale, q_nb1, q_nb2, k_nb1, k_nb2, v_nb1, v_nb2, m_nb1, d_nb1,
        d_nb2, nsm, cc, kv_q8, tmp_fixup, stream,
    )
}

/// `fattn_vec` — Splash PTX (`splash_llm_fattn::try_fattn_vec`).
#[cfg(any(target_os = "linux", target_os = "windows"))]
#[inline]
#[allow(clippy::too_many_arguments)]
pub unsafe fn fattn_vec(
    q: *const c_void,
    k: *const c_void,
    v: *const c_void,
    mask: *const c_void,
    dst: *mut c_void,
    d: i32,
    dv: i32,
    kc: i32,
    n_q: i32,
    h: i32,
    hkv: i32,
    scale: f32,
    q_nb1: usize,
    q_nb2: usize,
    k_nb1: usize,
    k_nb2: usize,
    v_nb1: usize,
    v_nb2: usize,
    m_nb1: usize,
    d_nb1: usize,
    d_nb2: usize,
    nsm: i32,
    kv_q8: i32,
    tmp: *mut f32,
    stream: Stream,
) -> CudaError {
    crate::splash_llm_fattn::try_fattn_vec(
        q, k, v, mask, dst, d, dv, kc, n_q, h, hkv, scale, q_nb1, q_nb2, k_nb1, k_nb2, v_nb1, v_nb2, m_nb1, d_nb1,
        d_nb2, nsm, kv_q8, tmp, stream,
    )
}

splash_forward!(norm(
    l2: i32,
    x: *const c_void,
    dst: *mut c_void,
    ne0: i32,
    ne1: i32,
    ne2: i32,
    ne3: i32,
    eps: f32,
    x_nb1: usize,
    x_nb2: usize,
    x_nb3: usize,
    d_nb1: usize,
    d_nb2: usize,
    d_nb3: usize,
    stream: Stream,
) -> CudaError { try_norm });

splash_forward!(layer_norm(
    x: *const c_void,
    dst: *mut c_void,
    ne0: i32,
    ne1: i32,
    ne2: i32,
    ne3: i32,
    eps: f32,
    x_nb1: usize,
    x_nb2: usize,
    x_nb3: usize,
    d_nb1: usize,
    d_nb2: usize,
    d_nb3: usize,
    stream: Stream,
) -> CudaError { try_layer_norm });

splash_forward!(rope_vision(
    src: *const c_void,
    pos: *const i32,
    dst: *mut c_void,
    ne0: i32,
    ne1: i32,
    ne2: i32,
    ne3: i32,
    n_dims: i32,
    sect_0: i32,
    sect_1: i32,
    freq_base: f32,
    freq_scale: f32,
    ext_factor: f32,
    attn_factor: f32,
    corr_dim0: f32,
    corr_dim1: f32,
    s_nb0: usize,
    s_nb1: usize,
    s_nb2: usize,
    s_nb3: usize,
    d_nb0: usize,
    d_nb1: usize,
    d_nb2: usize,
    d_nb3: usize,
    stream: Stream,
) -> CudaError { decode::try_rope_vision });

splash_forward!(upscale_bilinear(
    src: *const c_void,
    dst: *mut c_void,
    ne00: i32,
    ne01: i32,
    ne0: i32,
    ne1: i32,
    ne2: i32,
    ne3: i32,
    sf2: f32,
    sf3: f32,
    sfx: f32,
    sfy: f32,
    poffs: f32,
    aa: i32,
    s_nb00: usize,
    s_nb01: usize,
    s_nb02: usize,
    s_nb03: usize,
    d_nb1: usize,
    d_nb2: usize,
    d_nb3: usize,
    stream: Stream,
) -> CudaError { decode::try_upscale_bilinear });

splash_forward!(upscale_nearest(
    src: *const c_void,
    dst: *mut c_void,
    s_ne: [i32; 4],
    d_ne: [i32; 4],
    sf: [f32; 4],
    s_nb: [usize; 4],
    d_nb1: usize,
    d_nb2: usize,
    d_nb3: usize,
    stream: Stream,
) -> CudaError { decode::try_upscale_nearest });

splash_forward!(rms_norm_mul(
    x: *const c_void,
    mul: *const c_void,
    add: *const c_void,
    dst: *mut c_void,
    ncols: i32,
    nrows: i32,
    nchannels: i32,
    nsamples: i32,
    eps: f32,
    x_nb1: usize,
    x_nb2: usize,
    x_nb3: usize,
    d_nb1: usize,
    d_nb2: usize,
    d_nb3: usize,
    mul_nb1: usize,
    mul_nb2: usize,
    mul_nb3: usize,
    mul_ne0: i32,
    mul_ne1: i32,
    mul_ne2: i32,
    mul_ne3: i32,
    add_nb1: usize,
    add_nb2: usize,
    add_nb3: usize,
    add_ne0: i32,
    add_ne1: i32,
    add_ne2: i32,
    add_ne3: i32,
    stream: Stream,
) -> CudaError { try_rms_norm_mul });

splash_forward!(rope_multi(
    src: *const c_void,
    pos: *const i32,
    dst: *mut c_void,
    ne0: i32,
    ne1: i32,
    ne2: i32,
    ne3: i32,
    is_imrope: i32,
    n_dims: i32,
    sect_0: i32,
    sect_1: i32,
    sect_2: i32,
    sect_3: i32,
    freq_base: f32,
    freq_scale: f32,
    ext_factor: f32,
    attn_factor: f32,
    corr_dim0: f32,
    corr_dim1: f32,
    s_nb0: usize,
    s_nb1: usize,
    s_nb2: usize,
    s_nb3: usize,
    d_nb0: usize,
    d_nb1: usize,
    d_nb2: usize,
    d_nb3: usize,
    stream: Stream,
) -> CudaError { try_rope_multi });

splash_forward!(unary(
    x: *const c_void,
    dst: *mut c_void,
    n: usize,
    op: i32,
    stream: Stream,
) -> CudaError { try_unary });

/// Codes for the standalone ggml ops `SIN`/`COS`/`SQR`, which run on the
/// `unary` kernel above the ggml unary range.
pub const UNARY_SIN: i32 = 64;
pub const UNARY_COS: i32 = 65;
pub const UNARY_SQR: i32 = 66;

splash_forward!(im2col_1d_f32(
    src: *const c_void,
    dst: *mut c_void,
    iw: i32,
    ic: i32,
    n: i32,
    kw: i32,
    ow: i32,
    s0: i32,
    p0: i32,
    d0: i32,
    stream: Stream,
) -> CudaError { decode::try_im2col_1d_f32 });

splash_forward!(im2col_2d_f32(
    src: *const c_void,
    dst: *mut c_void,
    iw: i32,
    ih: i32,
    ic: i32,
    n: i32,
    kw: i32,
    kh: i32,
    ow: i32,
    oh: i32,
    s0: i32,
    s1: i32,
    p0: i32,
    p1: i32,
    d0: i32,
    d1: i32,
    s_nb2: usize,
    s_nb3: usize,
    to_f16: bool,
    stream: Stream,
) -> CudaError { decode::try_im2col_2d_f32 });

splash_forward!(unary_mul(
    x: *const c_void,
    g: *const c_void,
    dst: *mut c_void,
    k: usize,
    n: i32,
    op: i32,
    o0: usize,
    o1: usize,
    stream: Stream,
) -> CudaError { try_unary_mul });

splash_forward!(glu(
    a: *const c_void,
    b: *const c_void,
    dst: *mut c_void,
    n: usize,
    op: i32,
    stream: Stream,
) -> CudaError { try_glu });

splash_forward!(binary(
    op: i32,
    a: *const c_void,
    b: *const c_void,
    dst: *mut c_void,
    ne0: i32,
    ne1: i32,
    ne2: i32,
    ne3: i32,
    b_ne0: i32,
    b_ne1: i32,
    b_ne2: i32,
    b_ne3: i32,
    a_nb0: usize,
    a_nb1: usize,
    a_nb2: usize,
    a_nb3: usize,
    b_nb0: usize,
    b_nb1: usize,
    b_nb2: usize,
    b_nb3: usize,
    d_nb0: usize,
    d_nb1: usize,
    d_nb2: usize,
    d_nb3: usize,
    stream: Stream,
) -> CudaError { try_binary });

splash_forward!(copy_strided(
    elem_size: i32,
    src: *const c_void,
    dst: *mut c_void,
    s_ne0: i32,
    s_ne1: i32,
    s_ne2: i32,
    s_ne3: i32,
    d_ne0: i32,
    d_ne1: i32,
    d_ne2: i32,
    d_ne3: i32,
    s_nb0: usize,
    s_nb1: usize,
    s_nb2: usize,
    s_nb3: usize,
    d_nb0: usize,
    d_nb1: usize,
    d_nb2: usize,
    d_nb3: usize,
    stream: Stream,
) -> CudaError { decode::try_copy_strided });

splash_forward!(ssm_conv(
    src0: *const c_void,
    weight: *const c_void,
    dst: *mut c_void,
    d_conv: i32,
    d_inner: i32,
    n_tokens: i32,
    n_seqs: i32,
    apply_silu: i32,
    s_nb0: usize,
    s_nb1: usize,
    s_nb2: usize,
    w_nb1: usize,
    d_nb0: usize,
    d_nb1: usize,
    d_nb2: usize,
    stream: Stream,
) -> CudaError { try_ssm_conv });

splash_forward!(gated_delta_net(
    q: *const c_void,
    k: *const c_void,
    v: *const c_void,
    g: *const c_void,
    b: *const c_void,
    s: *const c_void,
    dst: *mut c_void,
    sv: i32,
    h: i32,
    n_tokens: i32,
    n_seqs: i32,
    gate_g: i32,
    q_heads: i32,
    k_heads: i32,
    q_h_elems: usize,
    q_t_elems: usize,
    q_s_elems: usize,
    k_h_elems: usize,
    k_t_elems: usize,
    k_s_elems: usize,
    v_h_elems: usize,
    v_t_elems: usize,
    v_s_elems: usize,
    state_checkpoints: i32,
    state_cache: *mut c_void,
    state_read_rows: *const c_void,
    state_write_rows: *const c_void,
    state_row_stride: i64,
    stream: Stream,
) -> CudaError { try_gated_delta_net });

/// Scratch bytes for the fattn MMA stream-K fixup.
#[cfg(any(target_os = "linux", target_os = "windows"))]
#[inline]
pub fn fattn_mma_fixup_bytes(nsm: i32) -> usize {
    crate::splash_llm_fattn::fattn_mma_fixup_bytes(nsm)
}

/// Scratch bytes for the fattn-vec split partials.
#[cfg(any(target_os = "linux", target_os = "windows"))]
#[inline]
pub fn fattn_vec_tmp_bytes(n_q: i32, h: i32, kc: i32) -> usize {
    crate::splash_llm_fattn::fattn_vec_tmp_bytes(n_q, h, kc)
}
