//! Graph-capturable Splash MoE kernels (`kernels/splash/llm_moe.splash`) compiled
//! into the CUDA primary context:
//!   - `moe_router_topk_f32`: fused gating + top-k + renorm + scale (zero host syncs).
//!   - `argsort_f32`, `topk_f32`: general row-wise argsort / top-k.
//!   - `moe_group_tokens` + persistent `moe_grouped_gemm_*`: GPU counting-sort token
//!     bucketing + persistent fixed-grid grouped GEMM (`TILE_M = 8`, `TILE_N = 4` or `32`)
//!     for batched decode (`m = 8, 16`) and prefill (`m = 128+`).
//!   - `mul_mat_id_mmvq_*`: indexed-expert decode GEMV (`m = 1..8`) with optional
//!     fused SwiGLU or clamped squared ReLU across Q4_K, Q5_K, Q6_K, Q8_0, Q3_K, IQ4_XS, IQ4_NL,
//!     IQ3_S, IQ3_XXS, IQ2_S, IQ2_XS, MXFP4, Q2_K, IQ2_XXS, F8_E4M3, BF16, F16, and F32.
//!   - Supporting 4D-strided MoE ops (`sum_rows_f32`, `clamp_f32`, `scale_f32`,
//!     `repeat_f32`, `get_rows_f32_4d`, `glu_strided_f32`, `moe_quantize_q81`,
//!     `mmv_f8e4m3`).
//!
//! Every entry point validates arguments and returns a CUDA status code
//! (`0` = ok, `1` = invalid value, `900` = missing PTX module during CUDA graph
//! capture, `999` = other failure).
use crate::llm_ops::{CudaError, Stream};
use crate::ptx_driver::{current_device_ordinal, stream_is_capturing, PtxArgs, PtxDevice, PtxModule};
use crate::ptx_library::Library;
use crate::splash_llm::KernelKey;
use makepad_script::shader_ir_compute::PtxArch;
use std::cell::RefCell;
use std::collections::{hash_map::Entry, HashMap};
use std::ffi::c_void;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

pub const MOE_SPLASH_SOURCES: &[(&str, &str)] =
    &[("kernels/splash/llm_moe.splash", include_str!("../kernels/splash/llm_moe.splash"))];

/// Token tile height used by `moe_group_tokens` and `moe_grouped_gemm_*`.
pub const MOE_GROUP_TILE_M: usize = 8;
/// Maximum number of experts supported by `moe_group_tokens` shared histogram.
pub const MOE_MAX_EXPERTS: usize = 1024;
/// Maximum `top_k` supported by `moe_router_topk_f32` and `topk_f32`.
pub const MOE_MAX_TOP_K: usize = 64;
/// Maximum `ne0` supported by single-launch shared-memory `argsort_f32`.
pub const ARGSORT_MAX_NE0: usize = 2048;

/// Router gating function for `moe_router_topk_f32`.
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MoeGatingMode {
    SoftMax = 0,
    Sigmoid = 1,
    Identity = 2,
    SqrtSoftplus = 3,
}

/// Only ranking uses the correction bias. Weights always use the original scores.
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MoeBiasSpace {
    Score = 0,
    Logit = 1,
}

/// An ungated activation never needs a second expert matrix.
#[derive(Clone, Copy, Debug)]
pub enum MoeActivation {
    Linear,
    SwiGlu { gate: *const c_void, limit: f32 },
    ReluSqrClamp,
}

impl MoeActivation {
    fn from_gate(gate: *const c_void, limit: f32) -> Self {
        if gate.is_null() { Self::Linear } else { Self::SwiGlu { gate, limit } }
    }

    fn key(self, name: &'static str) -> KernelKey {
        match self {
            Self::Linear => swiglu_key(name, false),
            Self::SwiGlu { .. } => swiglu_key(name, true),
            Self::ReluSqrClamp => KernelKey::new(name, &[("act_mode", 2)]),
        }
    }

    fn gate(self) -> (*const c_void, f32) {
        match self {
            Self::SwiGlu { gate, limit } => (gate, limit),
            _ => (std::ptr::null(), 0.0),
        }
    }
}

/// Default multiplier for normalized noaux_tc routing weights.
pub const DEFAULT_ROUTED_SCALING_FACTOR: f32 = 1.5;

/// Expert weight storage format supported by `mul_mat_id_mmvq_*` and `moe_grouped_gemm_*`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MoeWeightKind {
    Q4K,
    Q5K,
    Q6K,
    Q80,
    Q3K,
    Iq4Xs,
    Iq4Nl,
    Iq3S,
    Iq3Xxs,
    Iq2S,
    Iq2Xs,
    Mxfp4,
    Q2K,
    Iq2Xxs,
    F8E4M3,
    Bf16,
    F16,
    F32,
}

impl MoeWeightKind {
    pub const ALL: [Self; 18] = [
        Self::Q4K,
        Self::Q5K,
        Self::Q6K,
        Self::Q80,
        Self::Q3K,
        Self::Iq4Xs,
        Self::Iq4Nl,
        Self::Iq3S,
        Self::Iq3Xxs,
        Self::Iq2S,
        Self::Iq2Xs,
        Self::Mxfp4,
        Self::Q2K,
        Self::Iq2Xxs,
        Self::F8E4M3,
        Self::Bf16,
        Self::F16,
        Self::F32,
    ];

    pub const fn is_quantized(self) -> bool {
        !matches!(self, Self::F8E4M3 | Self::Bf16 | Self::F16 | Self::F32)
    }

    pub const fn needs_iq3s_grid(self) -> bool {
        matches!(self, Self::Iq3S)
    }

    fn iq_buffers(self, up: *const c_void, stream: Stream) -> Result<(*const c_void, *const c_void), CudaError> {
        use crate::llm_ops::{QUANT_IQ3S, QUANT_IQ3XXS, QUANT_IQ2S, QUANT_IQ2XS, QUANT_IQ2XXS};
        let kind = match self {
            Self::Iq3S => QUANT_IQ3S,
            Self::Iq3Xxs => QUANT_IQ3XXS,
            Self::Iq2S => QUANT_IQ2S,
            Self::Iq2Xs => QUANT_IQ2XS,
            Self::Iq2Xxs => QUANT_IQ2XXS,
            _ => return Ok((up, up)),
        };
        crate::splash_llm::decode::iq_buffers(kind, up, stream)
    }

    pub const fn mmvq_name(self) -> &'static str {
        match self {
            Self::Q4K => "mul_mat_id_mmvq_q4k",
            Self::Q5K => "mul_mat_id_mmvq_q5k",
            Self::Q6K => "mul_mat_id_mmvq_q6k",
            Self::Q80 => "mul_mat_id_mmvq_q80",
            Self::Q3K => "mul_mat_id_mmvq_q3k",
            Self::Iq4Xs => "mul_mat_id_mmvq_iq4xs",
            Self::Iq4Nl => "mul_mat_id_mmvq_iq4nl",
            Self::Iq3S => "mul_mat_id_mmvq_iq3s",
            Self::Iq3Xxs => "mul_mat_id_mmvq_iq3xxs",
            Self::Iq2S => "mul_mat_id_mmvq_iq2s",
            Self::Iq2Xs => "mul_mat_id_mmvq_iq2xs",
            Self::Mxfp4 => "mul_mat_id_mmvq_mxfp4",
            Self::Q2K => "mul_mat_id_mmvq_q2k",
            Self::Iq2Xxs => "mul_mat_id_mmvq_iq2xxs",
            Self::F8E4M3 => "mul_mat_id_mmvq_f8e4m3",
            Self::Bf16 => "mul_mat_id_mmvq_bf16",
            Self::F16 => "mul_mat_id_mmvq_f16",
            Self::F32 => "mul_mat_id_mmvq_f32",
        }
    }

    pub const fn grouped_name(self) -> &'static str {
        match self {
            Self::Q4K => "moe_grouped_gemm_q4k",
            Self::Q5K => "moe_grouped_gemm_q5k",
            Self::Q6K => "moe_grouped_gemm_q6k",
            Self::Q80 => "moe_grouped_gemm_q80",
            Self::Q3K => "moe_grouped_gemm_q3k",
            Self::Iq4Xs => "moe_grouped_gemm_iq4xs",
            Self::Iq4Nl => "moe_grouped_gemm_iq4nl",
            Self::Iq3S => "moe_grouped_gemm_iq3s",
            Self::Iq3Xxs => "moe_grouped_gemm_iq3xxs",
            Self::Iq2S => "moe_grouped_gemm_iq2s",
            Self::Iq2Xs => "moe_grouped_gemm_iq2xs",
            Self::Mxfp4 => "moe_grouped_gemm_mxfp4",
            Self::Q2K => "moe_grouped_gemm_q2k",
            Self::Iq2Xxs => "moe_grouped_gemm_iq2xxs",
            Self::F8E4M3 => "moe_grouped_gemm_f8e4m3",
            Self::Bf16 => "moe_grouped_gemm_bf16",
            Self::F16 => "moe_grouped_gemm_f16",
            Self::F32 => "moe_grouped_gemm_f32",
        }
    }

    /// (bytes per block, elements per block, buffer element unit in bytes).
    pub const fn layout(self) -> (usize, usize, usize) {
        match self {
            Self::Q4K => (144, 256, 4),
            Self::Q5K => (176, 256, 4),
            Self::Q6K => (210, 256, 2),
            Self::Q80 => (34, 32, 2),
            Self::Q3K => (110, 256, 2),
            Self::Iq4Xs => (136, 256, 4),
            Self::Iq4Nl => (18, 32, 2),
            Self::Iq3S => (110, 256, 2),
            Self::Iq3Xxs => (98, 256, 2),
            Self::Iq2S => (82, 256, 2),
            Self::Iq2Xs => (74, 256, 2),
            Self::Mxfp4 => (17, 32, 1),
            Self::Q2K => (84, 256, 2),
            Self::Iq2Xxs => (66, 256, 2),
            Self::F8E4M3 => (1, 1, 1),
            Self::Bf16 => (2, 1, 2),
            Self::F16 => (2, 1, 2),
            Self::F32 => (4, 1, 4),
        }
    }
}

/// Byte layout of the GPU grouping workspace written by `moe_group_tokens` and
/// read by `moe_grouped_gemm_*`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MoeGroupWorkspaceLayout {
    pub sorted_pairs_offset: usize,
    pub expert_offsets_offset: usize,
    pub expert_tile_offsets_offset: usize,
    pub total_bytes: usize,
}

impl MoeGroupWorkspaceLayout {
    pub const fn for_shape(n_experts: usize, total_pairs: usize) -> Self {
        const fn align16(n: usize) -> usize {
            (n + 15) & !15
        }
        let sorted_pairs_offset = 0;
        let expert_offsets_offset = align16(total_pairs * 4);
        let expert_tile_offsets_offset = expert_offsets_offset + align16((n_experts + 1) * 4);
        let total_bytes = expert_tile_offsets_offset + align16((n_experts + 1) * 4);
        Self {
            sorted_pairs_offset,
            expert_offsets_offset,
            expert_tile_offsets_offset,
            total_bytes,
        }
    }
}

/// Exact scratch bytes needed for `moe_group_tokens` + `moe_grouped_gemm_*`.
pub const fn moe_group_scratch_bytes(n_experts: usize, total_pairs: usize) -> usize {
    MoeGroupWorkspaceLayout::for_shape(n_experts, total_pairs).total_bytes
}

/// Exact q8_1 activation bytes needed for `moe_quantize_q81` over `[k, ne11, m]`.
pub const fn moe_q81_scratch_bytes(k: usize, ne11: usize, m: usize) -> usize {
    (k / 32) * 36 * ne11 * m
}

// ---- specializations ---------------------------------------------------------------

const GROUPED_FP8_MMA: &str = "moe_grouped_gemm_mma_f8e4m3";

fn key_for_arch(mut key: KernelKey, arch: PtxArch) -> KernelKey {
    if key.name == GROUPED_FP8_MMA && !arch.supports_fp8_mma() {
        key.name = MoeWeightKind::F8E4M3.grouped_name();
    }
    key
}

fn swiglu_key(name: &'static str, fuse: bool) -> KernelKey {
    KernelKey::new(name, &[("fuse_swiglu", u32::from(fuse))])
}

#[test]
fn grouped_fp8_preload_matches_supported_dispatch() {
    let specs = moe_specs();
    for fused in [false, true] {
        let native = swiglu_key(GROUPED_FP8_MMA, fused);
        let scalar = swiglu_key(MoeWeightKind::F8E4M3.grouped_name(), fused);
        assert!(specs.contains(&native) && specs.contains(&scalar));
        assert_eq!(key_for_arch(native, PtxArch::Sm86), scalar);
        assert_eq!(key_for_arch(native, PtxArch::Sm89), native);
        assert_eq!(key_for_arch(native, PtxArch::Sm120), native);
    }
}

/// Every MoE kernel specialization that may be launched during graph capture.
pub fn moe_specs() -> Vec<KernelKey> {
    let mut specs = vec![
        KernelKey::base("moe_router_topk_f32"),
        KernelKey::base("relu_sqr_clamp_f32"),
        KernelKey::base("argsort_f32"),
        KernelKey::base("topk_f32"),
        KernelKey::base("moe_group_tokens"),
        KernelKey::base("moe_quantize_q81"),
        KernelKey::base("sum_rows_f32"),
        KernelKey::base("clamp_f32"),
        KernelKey::base("scale_f32"),
        KernelKey::base("repeat_f32"),
        KernelKey::base("get_rows_f32_4d"),
        KernelKey::base("glu_strided_f32"),
        KernelKey::base("mmv_f8e4m3"),
        swiglu_key(GROUPED_FP8_MMA, false),
        swiglu_key(GROUPED_FP8_MMA, true),
        MoeActivation::ReluSqrClamp.key(GROUPED_FP8_MMA),
    ];
    for kind in MoeWeightKind::ALL {
        specs.push(swiglu_key(kind.mmvq_name(), false));
        specs.push(swiglu_key(kind.mmvq_name(), true));
        specs.push(swiglu_key(kind.grouped_name(), false));
        specs.push(swiglu_key(kind.grouped_name(), true));
        specs.push(MoeActivation::ReluSqrClamp.key(kind.mmvq_name()));
        specs.push(MoeActivation::ReluSqrClamp.key(kind.grouped_name()));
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

fn ensure_device(cache: &mut HashMap<i32, DeviceCache>, ordinal: i32) -> Result<&mut DeviceCache, String> {
    Ok(match cache.entry(ordinal) {
        Entry::Occupied(entry) => entry.into_mut(),
        Entry::Vacant(entry) => {
            entry.insert(DeviceCache { device: PtxDevice::primary(ordinal)?, modules: HashMap::new() })
        }
    })
}

fn compile_ptx(
    device: &PtxDevice,
    key: KernelKey,
) -> Result<makepad_script::shader_ir_compute::CompiledKernel, String> {
    COMPILER.with(|compiler| {
        let mut slot = compiler.borrow_mut();
        if slot.is_none() {
            *slot = Some(Library::new(MOE_SPLASH_SOURCES)?);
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
                eprintln!("Splash CUDA MoE {what}: {e}");
                900
            }
            LaunchErr::Other(e) => {
                eprintln!("Splash CUDA MoE {what}: {e}");
                999
            }
        }
    }
}

fn get_module(ordinal: i32, key: KernelKey, stream: Stream) -> Result<Arc<PtxModule>, LaunchErr> {
    if let Some(entry) = cache().get(&ordinal) {
        if let Some(module) = entry.modules.get(&key_for_arch(key, entry.device.arch)) {
            return Ok(module.clone());
        }
    }
    if stream_is_capturing(stream)? {
        return Err(LaunchErr::CaptureUnsupported(format!(
            "{key:?}: missing PTX module during graph capture on device {ordinal}; preload it first"
        )));
    }
    let device = ensure_device(&mut cache(), ordinal)?.device.clone();
    let key = key_for_arch(key, device.arch);
    let module = compile(&device, key)?;
    Ok(cache().get_mut(&ordinal).unwrap().modules.entry(key).or_insert(module).clone())
}

const PRELOAD_THREADS: usize = 6;

/// Preloads every MoE kernel specialization and the shared IQ codebooks on `ordinal`
/// so CUDA Graph capture never triggers compilation or uploads.
pub fn preload_llm_moe_kernels(ordinal: i32) -> Result<(), String> {
    crate::splash_llm::decode::preload_iq_tables(ordinal)?;
    let (device, missing) = {
        let mut caches = cache();
        let entry = ensure_device(&mut caches, ordinal)?;
        let missing: Vec<_> = moe_specs().into_iter()
            .filter(|&k| key_for_arch(k, entry.device.arch) == k && !entry.modules.contains_key(&k))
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
    let device = &device;
    let loaded = std::thread::scope(|scope| {
        let jobs: Vec<_> = compiled
            .chunks(per_thread)
            .map(|chunk| {
                scope.spawn(move || {
                    chunk
                        .iter()
                        .map(|(key, ptx)| Ok((*key, Arc::new(device.load_ptx(key.name, ptx)?))))
                        .collect::<Result<Vec<_>, String>>()
                })
            })
            .collect();
        jobs.into_iter()
            .map(|job| job.join().unwrap_or_else(|_| Err("moe preload: a load thread panicked".to_string())))
            .collect::<Result<Vec<_>, String>>()
    })?;
    let mut caches = cache();
    let entry = caches.get_mut(&ordinal).unwrap();
    for (key, module) in loaded.into_iter().flatten() {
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
    if grid[0] > i32::MAX as u32 || grid[1] > 65535 || grid[2] > 65535 || buffers.iter().any(|b| b.1.is_null()) {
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

/// Fused GPU MoE router: gating (SoftMax / Sigmoid / Identity->TopK->SoftMax / SqrtSoftplus) +
/// exact top-k selection (deterministic tie-break: lower expert index wins) +
/// optional weight renormalization (floor 1e-20 for SqrtSoftplus, 2^-14 otherwise) + weight scale.
#[allow(clippy::too_many_arguments)]
pub unsafe fn try_moe_router_topk_f32(
    logits: *const f32,
    out_ids: *mut i32,
    out_weights: *mut f32,
    n_experts: i32,
    top_k: i32,
    n_tokens: i32,
    gating_mode: MoeGatingMode,
    normalize: bool,
    weight_scale: f32,
    src_row_elems: usize,
    ids_row_elems: usize,
    w_row_elems: usize,
    stream: Stream,
) -> CudaError {
    try_moe_router_topk_f32_with_bias(
        logits, out_ids, out_weights, n_experts, top_k, n_tokens, gating_mode, normalize, weight_scale,
        src_row_elems, ids_row_elems, w_row_elems, std::ptr::null(), stream,
    )
}

/// Optional noaux_tc selection bias, one f32 per expert. Bias affects ranking
/// only. Use SqrtSoftplus, normalize=true and the routed scaling factor for
/// normalized noaux_tc weights. A null bias is equivalent to zero.
pub unsafe fn try_moe_router_topk_f32_with_bias(
    logits: *const f32,
    out_ids: *mut i32,
    out_weights: *mut f32,
    n_experts: i32,
    top_k: i32,
    n_tokens: i32,
    gating_mode: MoeGatingMode,
    normalize: bool,
    weight_scale: f32,
    src_row_elems: usize,
    ids_row_elems: usize,
    w_row_elems: usize,
    e_score_bias: *const f32,
    stream: Stream,
) -> CudaError {
    let floor = if gating_mode == MoeGatingMode::SqrtSoftplus { 1e-20 } else { 1.0 / 16384.0 };
    router(logits, out_ids, out_weights, n_experts, top_k, n_tokens, gating_mode, normalize,
        weight_scale, src_row_elems, ids_row_elems, w_row_elems, e_score_bias, MoeBiasSpace::Score, floor, stream)
}

/// Sigmoid router with additive bias in score or logit space and unbiased expert weights.
pub unsafe fn try_moe_router_topk_f32_with_bias_space(
    logits: *const f32,
    out_ids: *mut i32,
    out_weights: *mut f32,
    n_experts: i32,
    top_k: i32,
    n_tokens: i32,
    normalize: bool,
    weight_scale: f32,
    src_row_elems: usize,
    ids_row_elems: usize,
    w_row_elems: usize,
    e_score_bias: *const f32,
    bias_space: MoeBiasSpace,
    stream: Stream,
) -> CudaError {
    router(logits, out_ids, out_weights, n_experts, top_k, n_tokens, MoeGatingMode::Sigmoid, normalize,
        weight_scale, src_row_elems, ids_row_elems, w_row_elems, e_score_bias, bias_space, 1e-20, stream)
}

fn router(
    logits: *const f32,
    out_ids: *mut i32,
    out_weights: *mut f32,
    n_experts: i32,
    top_k: i32,
    n_tokens: i32,
    gating_mode: MoeGatingMode,
    normalize: bool,
    weight_scale: f32,
    src_row_elems: usize,
    ids_row_elems: usize,
    w_row_elems: usize,
    e_score_bias: *const f32,
    bias_space: MoeBiasSpace,
    norm_floor: f32,
    stream: Stream,
) -> CudaError {
    if n_experts <= 0
        || top_k <= 0
        || top_k > n_experts
        || top_k as usize > MOE_MAX_TOP_K
        || n_tokens < 0
        || src_row_elems < n_experts as usize
        || ids_row_elems < top_k as usize
        || w_row_elems < top_k as usize
    {
        return 1;
    }
    if n_tokens == 0 {
        return 0;
    }
    launch(
        KernelKey::base("moe_router_topk_f32"),
        stream,
        [n_tokens as u32, 1, 1],
        &[
            ("logits", logits.cast()),
            ("e_score_bias", if e_score_bias.is_null() { logits.cast() } else { e_score_bias.cast() }),
            ("out_ids", out_ids.cast()),
            ("out_weights", out_weights.cast()),
        ],
        |a| {
            a.u32("n_experts", n_experts as u32)
                .u32("top_k", top_k as u32)
                .u32("gating_mode", gating_mode as u32)
                .u32("bias_space", bias_space as u32)
                .f32("norm_floor", norm_floor)
                .u32("has_bias", u32::from(!e_score_bias.is_null()))
                .u32("normalize", u32::from(normalize))
                .f32("weight_scale", weight_scale)
                .u64("src_row_stride", src_row_elems as u64)
                .u64("ids_row_stride", ids_row_elems as u64)
                .u64("w_row_stride", w_row_elems as u64)
        },
    )
}

/// Ungated dense up-projection activation. The destination may alias the source.
pub unsafe fn try_relu_sqr_clamp_f32(src: *const f32, dst: *mut f32, n: u32, stream: Stream) -> CudaError {
    launch(KernelKey::base("relu_sqr_clamp_f32"), stream, [n.div_ceil(256), 1, 1],
        &[("src", src.cast()), ("dst", dst.cast())], |a| a.u32("n", n))
}

/// Row-wise argsort (`desc == false`: ascending, `desc == true`: descending).
/// Handles `ne0 <= 2048` in one shared-memory bitonic-sort launch with zero host syncs.
#[allow(clippy::too_many_arguments)]
pub unsafe fn try_argsort_f32(
    src: *const f32,
    dst: *mut i32,
    ne0: i32,
    ne1: i32,
    ne2: i32,
    ne3: i32,
    desc: bool,
    s_nb1: usize,
    s_nb2: usize,
    s_nb3: usize,
    d_nb1: usize,
    d_nb2: usize,
    d_nb3: usize,
    stream: Stream,
) -> CudaError {
    if ne0 <= 0
        || ne0 as usize > ARGSORT_MAX_NE0
        || ne1 < 0
        || ne2 < 0
        || ne3 < 0
        || s_nb1 % 4 != 0
        || s_nb2 % 4 != 0
        || s_nb3 % 4 != 0
        || d_nb1 % 4 != 0
        || d_nb2 % 4 != 0
        || d_nb3 % 4 != 0
    {
        return 1;
    }
    if ne1 == 0 || ne2 == 0 || ne3 == 0 {
        return 0;
    }
    let sort_n = (ne0 as u32).next_power_of_two().max(2);
    launch(
        KernelKey::base("argsort_f32"),
        stream,
        [ne1 as u32, ne2 as u32, ne3 as u32],
        &[("src", src.cast()), ("dst", dst.cast())],
        |a| {
            a.u32("ne0", ne0 as u32)
                .u32("sort_n", sort_n)
                .u32("order", u32::from(desc))
                .u64("s_s1", (s_nb1 / 4) as u64)
                .u64("s_s2", (s_nb2 / 4) as u64)
                .u64("s_s3", (s_nb3 / 4) as u64)
                .u64("d_s1", (d_nb1 / 4) as u64)
                .u64("d_s2", (d_nb2 / 4) as u64)
                .u64("d_s3", (d_nb3 / 4) as u64)
        },
    )
}

/// Row-wise top-k descending (supports arbitrary `ne0`, `top_k <= 64`).
#[allow(clippy::too_many_arguments)]
pub unsafe fn try_topk_f32(
    src: *const f32,
    dst: *mut i32,
    ne0: i32,
    top_k: i32,
    ne1: i32,
    ne2: i32,
    ne3: i32,
    s_nb1: usize,
    s_nb2: usize,
    s_nb3: usize,
    d_nb1: usize,
    d_nb2: usize,
    d_nb3: usize,
    stream: Stream,
) -> CudaError {
    if ne0 <= 0
        || top_k <= 0
        || top_k > ne0
        || top_k as usize > MOE_MAX_TOP_K
        || ne1 < 0
        || ne2 < 0
        || ne3 < 0
        || s_nb1 % 4 != 0
        || s_nb2 % 4 != 0
        || s_nb3 % 4 != 0
        || d_nb1 % 4 != 0
        || d_nb2 % 4 != 0
        || d_nb3 % 4 != 0
    {
        return 1;
    }
    if ne1 == 0 || ne2 == 0 || ne3 == 0 {
        return 0;
    }
    launch(
        KernelKey::base("topk_f32"),
        stream,
        [ne1 as u32, ne2 as u32, ne3 as u32],
        &[("src", src.cast()), ("dst", dst.cast())],
        |a| {
            a.u32("ne0", ne0 as u32)
                .u32("top_k", top_k as u32)
                .u64("s_s1", (s_nb1 / 4) as u64)
                .u64("s_s2", (s_nb2 / 4) as u64)
                .u64("s_s3", (s_nb3 / 4) as u64)
                .u64("d_s1", (d_nb1 / 4) as u64)
                .u64("d_s2", (d_nb2 / 4) as u64)
                .u64("d_s3", (d_nb3 / 4) as u64)
        },
    )
}

/// GPU-only counting-sort token bucketing by expert ID (`n_experts <= 1024`).
#[allow(clippy::too_many_arguments)]
pub unsafe fn try_moe_group_tokens(
    ids: *const i32,
    sorted_pairs: *mut u32,
    expert_offsets: *mut u32,
    expert_tile_offsets: *mut u32,
    n_experts: i32,
    top_k: i32,
    m: i32,
    ids_row_elems: usize,
    stream: Stream,
) -> CudaError {
    if n_experts <= 0
        || n_experts as usize > MOE_MAX_EXPERTS
        || top_k <= 0
        || m < 0
        || ids_row_elems < top_k as usize
    {
        return 1;
    }
    let Some(total_pairs) = (m as u32).checked_mul(top_k as u32) else {
        return 1;
    };
    launch(
        KernelKey::base("moe_group_tokens"),
        stream,
        [1, 1, 1],
        &[
            ("ids", ids.cast()),
            ("sorted_pairs", sorted_pairs.cast()),
            ("expert_offsets", expert_offsets.cast()),
            ("expert_tile_offsets", expert_tile_offsets.cast()),
        ],
        |a| {
            a.u32("n_experts", n_experts as u32)
                .u32("top_k", top_k as u32)
                .u32("total_pairs", total_pairs)
                .u64("ids_stride", ids_row_elems as u64)
        },
    )
}

/// Quantize 3D strided f32 activations `[k, ne11, m]` into packed q8_1 blocks.
#[allow(clippy::too_many_arguments)]
pub unsafe fn try_moe_quantize_q81(
    x: *const f32,
    y: *mut c_void,
    k: i32,
    ne11: i32,
    m: i32,
    x_nb1: usize,
    x_nb2: usize,
    stream: Stream,
) -> CudaError {
    if k <= 0
        || k % 32 != 0
        || ne11 <= 0
        || m < 0
        || x_nb1 % 4 != 0
        || x_nb2 % 4 != 0
        || !aligned(y, 4)
    {
        return 1;
    }
    if m == 0 {
        return 0;
    }
    let nblk = (k / 32) as u32;
    launch(
        KernelKey::base("moe_quantize_q81"),
        stream,
        [nblk, ne11 as u32, m as u32],
        &[("x", x.cast()), ("y32", y)],
        |a| {
            a.u32("nblk", nblk)
                .u32("ne11", ne11 as u32)
                .u64("x_s1", (x_nb1 / 4) as u64)
                .u64("x_s2", (x_nb2 / 4) as u64)
        },
    )
}

/// Fused indexed-expert GEMV (`m = 1..=8` or any small `m` with `top_k <= 65535`).
///
/// For quantized kinds (`kind.is_quantized()`), `act` MUST be the q8_1 buffer produced
/// by `try_moe_quantize_q81`; for dense kinds (`F8E4M3`, `Bf16`, `F16`, `F32`), `act`
/// is the raw f32 activation tensor `[k, ne11, m]`.
/// When `gate` is non-null, computes `silu(gate @ act) * (up @ act)` in one pass.
#[allow(clippy::too_many_arguments)]
pub unsafe fn try_mul_mat_id_mmvq_fused(
    kind: MoeWeightKind,
    up: *const c_void,
    gate: *const c_void,
    act: *const c_void,
    ids: *const i32,
    dst: *mut f32,
    k: i32,
    n: i32,
    ne11: i32,
    top_k: i32,
    m: i32,
    row_bytes: usize,
    expert_bytes: usize,
    act_nb1: usize,
    act_nb2: usize,
    ids_nb1: usize,
    dst_nb1: usize,
    dst_nb2: usize,
    stream: Stream,
) -> CudaError {
    try_mul_mat_id_mmvq_fused_with_limit(
        kind, up, gate, act, ids, dst, k, n, ne11, top_k, m, row_bytes, expert_bytes, act_nb1, act_nb2,
        ids_nb1, dst_nb1, dst_nb2, 0.0, stream,
    )
}

/// As above, with an optional upper bound on the gate and symmetric bound
/// on the up projection before SwiGLU. Nonpositive limits disable clamping.
pub unsafe fn try_mul_mat_id_mmvq_fused_with_limit(
    kind: MoeWeightKind,
    up: *const c_void,
    gate: *const c_void,
    act: *const c_void,
    ids: *const i32,
    dst: *mut f32,
    k: i32,
    n: i32,
    ne11: i32,
    top_k: i32,
    m: i32,
    row_bytes: usize,
    expert_bytes: usize,
    act_nb1: usize,
    act_nb2: usize,
    ids_nb1: usize,
    dst_nb1: usize,
    dst_nb2: usize,
    swiglu_limit: f32,
    stream: Stream,
) -> CudaError {
    try_mul_mat_id_mmvq_with_activation(
        kind, up, MoeActivation::from_gate(gate, swiglu_limit), act, ids, dst, k, n, ne11,
        top_k, m, row_bytes, expert_bytes, act_nb1, act_nb2, ids_nb1, dst_nb1, dst_nb2, stream,
    )
}

pub unsafe fn try_mul_mat_id_mmvq_with_activation(
    kind: MoeWeightKind,
    up: *const c_void,
    activation: MoeActivation,
    act: *const c_void,
    ids: *const i32,
    dst: *mut f32,
    k: i32,
    n: i32,
    ne11: i32,
    top_k: i32,
    m: i32,
    row_bytes: usize,
    expert_bytes: usize,
    act_nb1: usize,
    act_nb2: usize,
    ids_nb1: usize,
    dst_nb1: usize,
    dst_nb2: usize,
    stream: Stream,
) -> CudaError {
    let (gate, swiglu_limit) = activation.gate();
    if matches!(activation, MoeActivation::SwiGlu { .. }) && gate.is_null() {
        return 1;
    }
    let fuse = !gate.is_null();
    let (blk_bytes, blk_elems, unit) = kind.layout();
    if k <= 0
        || n <= 0
        || ne11 <= 0
        || top_k <= 0
        || m < 0
        || top_k % ne11 != 0
        || (k as usize) % blk_elems != 0
        || row_bytes < (k as usize / blk_elems) * blk_bytes
        || row_bytes % unit != 0
        || expert_bytes % unit != 0
        || ids_nb1 % 4 != 0
        || dst_nb1 % 4 != 0
        || dst_nb2 % 4 != 0
        || !aligned(up, unit)
        || !aligned(act, 4)
    {
        return 1;
    }
    if m == 0 {
        return 0;
    }
    let mut gate_delta = 0u64;
    if fuse {
        if !aligned(gate, unit) {
            return 1;
        }
        let delta = (gate as i64).wrapping_sub(up as i64);
        if delta % unit as i64 != 0 {
            return 1;
        }
        gate_delta = (delta / unit as i64) as u64;
    }
    let key = activation.key(kind.mmvq_name());
    let grid = [(n as u32).div_ceil(4), top_k as u32, m as u32];
    if kind.is_quantized() {
        let (grid_ptr, signs) = match kind.iq_buffers(up, stream) {
            Ok(ptrs) => ptrs,
            Err(e) => return e,
        };
        launch(
            key,
            stream,
            grid,
            &[
                ("w8", up),
                ("w32", up),
                ("w16", up),
                ("grid", grid_ptr),
                ("ksigns", signs),
                ("y32", act),
                ("ids", ids.cast()),
                ("dst", dst.cast()),
            ],
            |a| {
                a.u32("k", k as u32)
                    .u32("n", n as u32)
                    .u32("ne11", ne11 as u32)
                    .u64("row_units", (row_bytes / unit) as u64)
                    .u64("expert_units", (expert_bytes / unit) as u64)
                    .u64("gate_delta", gate_delta)
                    .f32("swiglu_limit", swiglu_limit)
                    .u64("ids_stride", (ids_nb1 / 4) as u64)
                    .u64("dst_s1", (dst_nb1 / 4) as u64)
                    .u64("dst_s2", (dst_nb2 / 4) as u64)
            },
        )
    } else {
        if act_nb1 % 4 != 0 || act_nb2 % 4 != 0 {
            return 1;
        }
        let aligned4 = u32::from(
            aligned(up, 4)
                && (!fuse || aligned(gate, 4))
                && row_bytes % 4 == 0
                && expert_bytes % 4 == 0,
        );
        launch(
            key,
            stream,
            grid,
            &[
                ("w8", up),
                ("w16", up),
                ("w32", up),
                ("wf", up),
                ("x", act),
                ("ids", ids.cast()),
                ("dst", dst.cast()),
            ],
            |a| {
                a.u32("k", k as u32)
                    .u32("n", n as u32)
                    .u32("ne11", ne11 as u32)
                    .u32("aligned4", aligned4)
                    .u64("row_units", (row_bytes / unit) as u64)
                    .u64("expert_units", (expert_bytes / unit) as u64)
                    .u64("gate_delta", gate_delta)
                    .f32("swiglu_limit", swiglu_limit)
                    .u64("x_s1", (act_nb1 / 4) as u64)
                    .u64("x_s2", (act_nb2 / 4) as u64)
                    .u64("ids_stride", (ids_nb1 / 4) as u64)
                    .u64("dst_s1", (dst_nb1 / 4) as u64)
                    .u64("dst_s2", (dst_nb2 / 4) as u64)
            },
        )
    }
}

/// Persistent fixed-grid grouped MoE GEMM (`grid = [grid_x, 1, 1]`, typically
/// `num_sms * 2`). Reads only active experts from `expert_offsets` /
/// `expert_tile_offsets` / `sorted_pairs` produced by `try_moe_group_tokens` —
/// zero host syncs, 100% CUDA Graph & `NvGraph` capturable.
#[allow(clippy::too_many_arguments)]
pub unsafe fn try_moe_grouped_gemm(
    kind: MoeWeightKind,
    up: *const c_void,
    gate: *const c_void,
    act: *const c_void,
    sorted_pairs: *const u32,
    expert_offsets: *const u32,
    expert_tile_offsets: *const u32,
    dst: *mut f32,
    k: i32,
    n: i32,
    n_experts: i32,
    ne11: i32,
    top_k: i32,
    grid_x: u32,
    row_bytes: usize,
    expert_bytes: usize,
    act_nb1: usize,
    act_nb2: usize,
    dst_nb1: usize,
    dst_nb2: usize,
    stream: Stream,
) -> CudaError {
    try_moe_grouped_gemm_with_limit(
        kind, up, gate, act, sorted_pairs, expert_offsets, expert_tile_offsets, dst, k, n, n_experts,
        ne11, top_k, grid_x, row_bytes, expert_bytes, act_nb1, act_nb2, dst_nb1, dst_nb2, 0.0, stream,
    )
}

/// As above, with an optional upper bound on the gate and symmetric bound
/// on the up projection before SwiGLU. Nonpositive limits disable clamping.
pub unsafe fn try_moe_grouped_gemm_with_limit(
    kind: MoeWeightKind,
    up: *const c_void,
    gate: *const c_void,
    act: *const c_void,
    sorted_pairs: *const u32,
    expert_offsets: *const u32,
    expert_tile_offsets: *const u32,
    dst: *mut f32,
    k: i32,
    n: i32,
    n_experts: i32,
    ne11: i32,
    top_k: i32,
    grid_x: u32,
    row_bytes: usize,
    expert_bytes: usize,
    act_nb1: usize,
    act_nb2: usize,
    dst_nb1: usize,
    dst_nb2: usize,
    swiglu_limit: f32,
    stream: Stream,
) -> CudaError {
    try_moe_grouped_gemm_with_options(
        kind, up, gate, act, sorted_pairs, expert_offsets, expert_tile_offsets, dst, k, n, n_experts,
        ne11, top_k, grid_x, row_bytes, expert_bytes, act_nb1, act_nb2, dst_nb1, dst_nb2,
        swiglu_limit, false, stream,
    )
}

/// Select per-token K32 E4M3 activation quantization for grouped E4M3 weights.
/// Unsupported targets and incomplete matrix atoms keep full f32 activations.
pub unsafe fn try_moe_grouped_gemm_with_options(
    kind: MoeWeightKind,
    up: *const c_void,
    gate: *const c_void,
    act: *const c_void,
    sorted_pairs: *const u32,
    expert_offsets: *const u32,
    expert_tile_offsets: *const u32,
    dst: *mut f32,
    k: i32,
    n: i32,
    n_experts: i32,
    ne11: i32,
    top_k: i32,
    grid_x: u32,
    row_bytes: usize,
    expert_bytes: usize,
    act_nb1: usize,
    act_nb2: usize,
    dst_nb1: usize,
    dst_nb2: usize,
    swiglu_limit: f32,
    native_fp8: bool,
    stream: Stream,
) -> CudaError {
    try_moe_grouped_gemm_with_activation(
        kind, up, MoeActivation::from_gate(gate, swiglu_limit), act, sorted_pairs, expert_offsets,
        expert_tile_offsets, dst, k, n, n_experts, ne11, top_k, grid_x, row_bytes, expert_bytes,
        act_nb1, act_nb2, dst_nb1, dst_nb2, native_fp8, stream,
    )
}

pub unsafe fn try_moe_grouped_gemm_with_activation(
    kind: MoeWeightKind,
    up: *const c_void,
    activation: MoeActivation,
    act: *const c_void,
    sorted_pairs: *const u32,
    expert_offsets: *const u32,
    expert_tile_offsets: *const u32,
    dst: *mut f32,
    k: i32,
    n: i32,
    n_experts: i32,
    ne11: i32,
    top_k: i32,
    grid_x: u32,
    row_bytes: usize,
    expert_bytes: usize,
    act_nb1: usize,
    act_nb2: usize,
    dst_nb1: usize,
    dst_nb2: usize,
    native_fp8: bool,
    stream: Stream,
) -> CudaError {
    let (gate, swiglu_limit) = activation.gate();
    if matches!(activation, MoeActivation::SwiGlu { .. }) && gate.is_null() {
        return 1;
    }
    let fuse = !gate.is_null();
    let (blk_bytes, blk_elems, unit) = kind.layout();
    if k <= 0
        || n <= 0
        || n_experts <= 0
        || n_experts as usize > MOE_MAX_EXPERTS
        || ne11 <= 0
        || top_k <= 0
        || top_k % ne11 != 0
        || grid_x == 0
        || (k as usize) % blk_elems != 0
        || row_bytes < (k as usize / blk_elems) * blk_bytes
        || row_bytes % unit != 0
        || expert_bytes % unit != 0
        || dst_nb1 % 4 != 0
        || dst_nb2 % 4 != 0
        || !aligned(up, unit)
        || !aligned(act, 4)
    {
        return 1;
    }
    let mut gate_delta = 0u64;
    if fuse {
        if !aligned(gate, unit) {
            return 1;
        }
        let delta = (gate as i64).wrapping_sub(up as i64);
        if delta % unit as i64 != 0 {
            return 1;
        }
        gate_delta = (delta / unit as i64) as u64;
    }
    let name = if native_fp8 && kind == MoeWeightKind::F8E4M3
        && k % 32 == 0 && n % 16 == 0 && u32::try_from(row_bytes).is_ok()
    {
        GROUPED_FP8_MMA
    } else {
        kind.grouped_name()
    };
    let key = activation.key(name);
    if kind.is_quantized() {
        let (grid_ptr, signs) = match kind.iq_buffers(up, stream) {
            Ok(ptrs) => ptrs,
            Err(e) => return e,
        };
        launch(
            key,
            stream,
            [grid_x, 1, 1],
            &[
                ("w8", up),
                ("w32", up),
                ("w16", up),
                ("grid", grid_ptr),
                ("ksigns", signs),
                ("y32", act),
                ("sorted_pairs", sorted_pairs.cast()),
                ("expert_offsets", expert_offsets.cast()),
                ("expert_tile_offsets", expert_tile_offsets.cast()),
                ("dst", dst.cast()),
            ],
            |a| {
                a.u32("k", k as u32)
                    .u32("n", n as u32)
                    .u32("n_experts", n_experts as u32)
                    .u32("top_k", top_k as u32)
                    .u32("ne11", ne11 as u32)
                    .u32("grid_x", grid_x)
                    .u64("row_units", (row_bytes / unit) as u64)
                    .u64("expert_units", (expert_bytes / unit) as u64)
                    .u64("gate_delta", gate_delta)
                    .f32("swiglu_limit", swiglu_limit)
                    .u64("dst_s1", (dst_nb1 / 4) as u64)
                    .u64("dst_s2", (dst_nb2 / 4) as u64)
            },
        )
    } else {
        if act_nb1 % 4 != 0 || act_nb2 % 4 != 0 {
            return 1;
        }
        launch(
            key,
            stream,
            [grid_x, 1, 1],
            &[
                ("w8", up),
                ("w16", up),
                ("wf", up),
                ("x", act),
                ("sorted_pairs", sorted_pairs.cast()),
                ("expert_offsets", expert_offsets.cast()),
                ("expert_tile_offsets", expert_tile_offsets.cast()),
                ("dst", dst.cast()),
            ],
            |a| {
                a.u32("k", k as u32)
                    .u32("n", n as u32)
                    .u32("n_experts", n_experts as u32)
                    .u32("top_k", top_k as u32)
                    .u32("ne11", ne11 as u32)
                    .u32("grid_x", grid_x)
                    .u64("row_units", (row_bytes / unit) as u64)
                    .u64("expert_units", (expert_bytes / unit) as u64)
                    .u64("gate_delta", gate_delta)
                    .f32("swiglu_limit", swiglu_limit)
                    .u64("x_s1", (act_nb1 / 4) as u64)
                    .u64("x_s2", (act_nb2 / 4) as u64)
                    .u64("dst_s1", (dst_nb1 / 4) as u64)
                    .u64("dst_s2", (dst_nb2 / 4) as u64)
            },
        )
    }
}

/// 4D-strided row sum (`Op::SumRows`).
#[allow(clippy::too_many_arguments)]
pub unsafe fn try_sum_rows_f32(
    src: *const f32,
    dst: *mut f32,
    ne0: i32,
    ne1: i32,
    ne2: i32,
    ne3: i32,
    s_nb0: usize,
    s_nb1: usize,
    s_nb2: usize,
    s_nb3: usize,
    d_nb1: usize,
    d_nb2: usize,
    d_nb3: usize,
    stream: Stream,
) -> CudaError {
    if ne0 <= 0
        || ne1 < 0
        || ne2 < 0
        || ne3 < 0
        || [s_nb0, s_nb1, s_nb2, s_nb3, d_nb1, d_nb2, d_nb3].iter().any(|&b| b % 4 != 0)
    {
        return 1;
    }
    if ne1 == 0 || ne2 == 0 || ne3 == 0 {
        return 0;
    }
    launch(
        KernelKey::base("sum_rows_f32"),
        stream,
        [ne1 as u32, ne2 as u32, ne3 as u32],
        &[("src", src.cast()), ("dst", dst.cast())],
        |a| {
            a.u32("ne0", ne0 as u32)
                .u64("s_s0", (s_nb0 / 4) as u64)
                .u64("s_s1", (s_nb1 / 4) as u64)
                .u64("s_s2", (s_nb2 / 4) as u64)
                .u64("s_s3", (s_nb3 / 4) as u64)
                .u64("d_s1", (d_nb1 / 4) as u64)
                .u64("d_s2", (d_nb2 / 4) as u64)
                .u64("d_s3", (d_nb3 / 4) as u64)
        },
    )
}

/// 4D-strided clamp (`Op::Clamp`).
#[allow(clippy::too_many_arguments)]
pub unsafe fn try_clamp_f32(
    src: *const f32,
    dst: *mut f32,
    ne: [i64; 4],
    min_v: f32,
    max_v: f32,
    s_nb: [usize; 4],
    d_nb: [usize; 4],
    stream: Stream,
) -> CudaError {
    if ne.iter().any(|&d| d < 0)
        || s_nb.iter().chain(d_nb.iter()).any(|&b| b % 4 != 0)
    {
        return 1;
    }
    let total = ne.iter().product::<i64>();
    if total == 0 {
        return 0;
    }
    let Ok(total_u32) = u32::try_from(total) else {
        return 1;
    };
    launch(
        KernelKey::base("clamp_f32"),
        stream,
        [total_u32.div_ceil(256), 1, 1],
        &[("src", src.cast()), ("dst", dst.cast())],
        |a| {
            a.u32("ne0", ne[0] as u32)
                .u32("ne1", ne[1] as u32)
                .u32("ne2", ne[2] as u32)
                .u32("total", total_u32)
                .f32("min_v", min_v)
                .f32("max_v", max_v)
                .u64("s_s0", (s_nb[0] / 4) as u64)
                .u64("s_s1", (s_nb[1] / 4) as u64)
                .u64("s_s2", (s_nb[2] / 4) as u64)
                .u64("s_s3", (s_nb[3] / 4) as u64)
                .u64("d_s0", (d_nb[0] / 4) as u64)
                .u64("d_s1", (d_nb[1] / 4) as u64)
                .u64("d_s2", (d_nb[2] / 4) as u64)
                .u64("d_s3", (d_nb[3] / 4) as u64)
        },
    )
}

/// 4D-strided scalar multiply (`Op::Scale`).
#[allow(clippy::too_many_arguments)]
pub unsafe fn try_scale_f32(
    src: *const f32,
    dst: *mut f32,
    ne: [i64; 4],
    scale_v: f32,
    s_nb: [usize; 4],
    d_nb: [usize; 4],
    stream: Stream,
) -> CudaError {
    if ne.iter().any(|&d| d < 0)
        || s_nb.iter().chain(d_nb.iter()).any(|&b| b % 4 != 0)
    {
        return 1;
    }
    let total = ne.iter().product::<i64>();
    if total == 0 {
        return 0;
    }
    let Ok(total_u32) = u32::try_from(total) else {
        return 1;
    };
    launch(
        KernelKey::base("scale_f32"),
        stream,
        [total_u32.div_ceil(256), 1, 1],
        &[("src", src.cast()), ("dst", dst.cast())],
        |a| {
            a.u32("ne0", ne[0] as u32)
                .u32("ne1", ne[1] as u32)
                .u32("ne2", ne[2] as u32)
                .u32("total", total_u32)
                .f32("scale_v", scale_v)
                .u64("s_s0", (s_nb[0] / 4) as u64)
                .u64("s_s1", (s_nb[1] / 4) as u64)
                .u64("s_s2", (s_nb[2] / 4) as u64)
                .u64("s_s3", (s_nb[3] / 4) as u64)
                .u64("d_s0", (d_nb[0] / 4) as u64)
                .u64("d_s1", (d_nb[1] / 4) as u64)
                .u64("d_s2", (d_nb[2] / 4) as u64)
                .u64("d_s3", (d_nb[3] / 4) as u64)
        },
    )
}

/// 4D tiled repeat (`Op::Repeat`).
#[allow(clippy::too_many_arguments)]
pub unsafe fn try_repeat_f32(
    src: *const f32,
    dst: *mut f32,
    s_ne: [i64; 4],
    d_ne: [i64; 4],
    s_nb: [usize; 4],
    d_nb: [usize; 4],
    stream: Stream,
) -> CudaError {
    if s_ne.iter().any(|&d| d <= 0)
        || d_ne.iter().any(|&d| d < 0)
        || s_nb.iter().chain(d_nb.iter()).any(|&b| b % 4 != 0)
    {
        return 1;
    }
    let total = d_ne.iter().product::<i64>();
    if total == 0 {
        return 0;
    }
    let Ok(total_u32) = u32::try_from(total) else {
        return 1;
    };
    launch(
        KernelKey::base("repeat_f32"),
        stream,
        [total_u32.div_ceil(256), 1, 1],
        &[("src", src.cast()), ("dst", dst.cast())],
        |a| {
            a.u32("ne0", d_ne[0] as u32)
                .u32("ne1", d_ne[1] as u32)
                .u32("ne2", d_ne[2] as u32)
                .u32("total", total_u32)
                .u32("s_ne0", s_ne[0] as u32)
                .u32("s_ne1", s_ne[1] as u32)
                .u32("s_ne2", s_ne[2] as u32)
                .u32("s_ne3", s_ne[3] as u32)
                .u64("s_s0", (s_nb[0] / 4) as u64)
                .u64("s_s1", (s_nb[1] / 4) as u64)
                .u64("s_s2", (s_nb[2] / 4) as u64)
                .u64("s_s3", (s_nb[3] / 4) as u64)
                .u64("d_s0", (d_nb[0] / 4) as u64)
                .u64("d_s1", (d_nb[1] / 4) as u64)
                .u64("d_s2", (d_nb[2] / 4) as u64)
                .u64("d_s3", (d_nb[3] / 4) as u64)
        },
    )
}

/// 4D/strided f32 row gather (`Op::GetRows` with batched src and/or strided row indices).
#[allow(clippy::too_many_arguments)]
pub unsafe fn try_get_rows_f32_4d(
    src: *const f32,
    rows: *const i32,
    dst: *mut f32,
    s_ne: [i64; 4],
    r_ne: [i64; 4],
    s_nb: [usize; 4],
    r_nb: [usize; 4],
    d_nb: [usize; 4],
    stream: Stream,
) -> CudaError {
    if s_ne[0] <= 0
        || s_ne[2] <= 0
        || s_ne[3] <= 0
        || r_ne[0] < 0
        || r_ne[1] < 0
        || r_ne[2] < 0
        || s_nb[0] != 4
        || d_nb[0] != 4
        || [s_nb[1], s_nb[2], s_nb[3], r_nb[0], r_nb[1], r_nb[2], d_nb[1], d_nb[2], d_nb[3]]
            .iter()
            .any(|&b| b % 4 != 0)
    {
        return 1;
    }
    if r_ne[0] == 0 || r_ne[1] == 0 || r_ne[2] == 0 {
        return 0;
    }
    launch(
        KernelKey::base("get_rows_f32_4d"),
        stream,
        [(s_ne[0] as u32).div_ceil(256), r_ne[0] as u32, (r_ne[1] * r_ne[2]) as u32],
        &[("src", src.cast()), ("rows", rows.cast()), ("dst", dst.cast())],
        |a| {
            a.u32("ne0", s_ne[0] as u32)
                .u32("r_ne1", r_ne[1] as u32)
                .u32("s_ne2", s_ne[2] as u32)
                .u32("s_ne3", s_ne[3] as u32)
                .u64("s_s1", (s_nb[1] / 4) as u64)
                .u64("s_s2", (s_nb[2] / 4) as u64)
                .u64("s_s3", (s_nb[3] / 4) as u64)
                .u64("r_s0", (r_nb[0] / 4) as u64)
                .u64("r_s1", (r_nb[1] / 4) as u64)
                .u64("r_s2", (r_nb[2] / 4) as u64)
                .u64("d_s1", (d_nb[1] / 4) as u64)
                .u64("d_s2", (d_nb[2] / 4) as u64)
                .u64("d_s3", (d_nb[3] / 4) as u64)
        },
    )
}

/// 4D-strided GLU (`Op::Glu` over non-contiguous views such as merged `gate_up` slices).
#[allow(clippy::too_many_arguments)]
pub unsafe fn try_glu_strided_f32(
    a_ptr: *const f32,
    b_ptr: *const f32,
    dst: *mut f32,
    op: i32,
    ne: [i64; 4],
    a_nb: [usize; 4],
    b_nb: [usize; 4],
    d_nb: [usize; 4],
    stream: Stream,
) -> CudaError {
    if !matches!(op, 0 | 1 | 2 | 4 | 5)
        || ne.iter().any(|&d| d < 0)
        || a_nb.iter().chain(b_nb.iter()).chain(d_nb.iter()).any(|&b| b % 4 != 0)
    {
        return 1;
    }
    if ne.contains(&0) {
        return 0;
    }
    launch(
        KernelKey::base("glu_strided_f32"),
        stream,
        [(ne[0] as u32).div_ceil(256), ne[1] as u32, (ne[2] * ne[3]) as u32],
        &[("a", a_ptr.cast()), ("b", b_ptr.cast()), ("dst", dst.cast())],
        |a| {
            a.u32("op", op as u32)
                .u32("ne0", ne[0] as u32)
                .u32("ne2", ne[2] as u32)
                .u64("a_s0", (a_nb[0] / 4) as u64)
                .u64("a_s1", (a_nb[1] / 4) as u64)
                .u64("a_s2", (a_nb[2] / 4) as u64)
                .u64("a_s3", (a_nb[3] / 4) as u64)
                .u64("b_s0", (b_nb[0] / 4) as u64)
                .u64("b_s1", (b_nb[1] / 4) as u64)
                .u64("b_s2", (b_nb[2] / 4) as u64)
                .u64("b_s3", (b_nb[3] / 4) as u64)
                .u64("d_s0", (d_nb[0] / 4) as u64)
                .u64("d_s1", (d_nb[1] / 4) as u64)
                .u64("d_s2", (d_nb[2] / 4) as u64)
                .u64("d_s3", (d_nb[3] / 4) as u64)
        },
    )
}

/// 2D FP8 E4M3FN mat-vec (`Op::MulMat` decode path for `TensorType::F8E4M3`).
#[allow(clippy::too_many_arguments)]
pub unsafe fn try_mmv_f8e4m3(
    w: *const c_void,
    x: *const f32,
    dst: *mut f32,
    k: i32,
    n: i32,
    m: i32,
    w_row_bytes: usize,
    x_col_elems: usize,
    d_col_elems: usize,
    stream: Stream,
) -> CudaError {
    if k <= 0 || n <= 0 || m < 0 || w_row_bytes < k as usize || x_col_elems < k as usize || d_col_elems < n as usize {
        return 1;
    }
    if m == 0 {
        return 0;
    }
    let aligned4 = u32::from(aligned(w, 4) && w_row_bytes % 4 == 0);
    launch(
        KernelKey::base("mmv_f8e4m3"),
        stream,
        [(n as u32).div_ceil(4), m as u32, 1],
        &[("w8", w), ("w32", w), ("x", x.cast()), ("dst", dst.cast())],
        |a| {
            a.u32("k", k as u32)
                .u32("n", n as u32)
                .u32("aligned4", aligned4)
                .u64("w_row", w_row_bytes as u64)
                .u64("x_col", x_col_elems as u64)
                .u64("d_col", d_col_elems as u64)
        },
    )
}
