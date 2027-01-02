//! The real CUDA executor: device arena mirroring the ggml `Context`,
//! a prepare pass (validate ops/layouts, plan activation offsets with
//! interval reuse), and per-node kernel dispatch on one stream.
//!
//! Quantized weights (Q4_K/Q5_K/Q6_K) execute directly from the GGUF block
//! stream: mat-vec kernels dequantize in registers; the prefill GEMM path
//! dequantizes bounded transient slabs to bf16 for cuBLAS and releases them
//! stream-ordered — there is no persistent float expansion of any weight.
//! A fused packed-quant MMQ kernel is compiled and kept available; it is
//! not the production prefill path until it matches slab+cuBLAS speed.

#[path = "fp8.rs"]
mod fp8;

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::c_void;
use std::rc::Rc;
use std::time::Instant;

use makepad_ai_cuda::{
    begin_stream_capture, end_stream_capture, cudaFree, cudaGetDeviceCount,
    cudaFreeHost, cudaGetErrorString, cudaHostAlloc, cudaMalloc, cudaMemGetInfo, cudaMemcpyAsync,
    cudaDeviceSynchronize, cudaEventCreate, cudaEventDestroy, cudaEventElapsedTime, cudaEventRecord,
    cudaMemsetAsync, cudaSetDevice,
    cudaStreamCreateWithFlags, cudaStreamDestroy, cudaStreamSynchronize, cudaStream_t, CudaGraphExec,
    CUDA_MEMCPY_DEVICE_TO_HOST, CUDA_MEMCPY_HOST_TO_DEVICE, CUDA_STREAM_CAPTURE_MODE_RELAXED,
    CUDA_STREAM_NON_BLOCKING, CUDA_SUCCESS,
};
use makepad_ai_cuda::llm_ops::{
    binary, cast_contiguous, cast_f32_bf16, cast_f32_f16_split, copy_strided, dequant_rows_bf16, device_info, fattn_mma,
    fattn_mma_fixup_bytes, fattn_vec, fattn_vec_tmp_bytes, flash_decode, gated_delta_net,
    get_rows_16, get_rows_f32, get_rows_quant, glu, mmq_kind_j128, mmv_f32,
    mmv_quant, mmv_quant_q81, mmv_quant_q81_swiglu, mul_mat_batched, norm, quant_kind_block_bytes,
    quant_kind_bytes_per_256, quant_kind_is_official_only, quant_kind_mmq_ds4, quant_kind_routes,
    layer_norm, quantize_mmq_d4, quantize_mmq_ds4, quantize_q81,
    dequant_q8_0_f16, rms_norm_mul, rope_multi, rope_vision, sample_weigh, set_rows, softmax_mask, ssm_conv, unary, unary_mul,
    upscale_bilinear, upscale_nearest, im2col_1d_f32, im2col_2d_f32, UNARY_COS, UNARY_SIN, UNARY_SQR,

    QUANT_IQ3S as MKLLM_QUANT_IQ3S, QUANT_IQ4NL as MKLLM_QUANT_IQ4NL,
    QUANT_IQ4XS as MKLLM_QUANT_IQ4XS, QUANT_Q3K as MKLLM_QUANT_Q3K,
    QUANT_Q4K as MKLLM_QUANT_Q4K, QUANT_Q5K as MKLLM_QUANT_Q5K, QUANT_Q6K as MKLLM_QUANT_Q6K,
    QUANT_Q80 as MKLLM_QUANT_Q80, ROUTE_MMQ, ROUTE_MMVQ,
};
use makepad_ai_cuda::roformer_ops::{
    attn_head_dim_supported, roformer_attn_f32, roformer_attn_f32_tiled,
    roformer_rope_normal_f32, ATTN_TILED_MIN_KEYS,
};
use makepad_ai_cuda::splash_llm_moe::{
    moe_group_scratch_bytes, moe_q81_scratch_bytes, try_argsort_f32, try_clamp_f32,
    try_get_rows_f32_4d, try_glu_strided_f32, try_mmv_f8e4m3, try_moe_group_tokens,
    try_moe_grouped_gemm_with_options, try_moe_quantize_q81, try_moe_router_topk_f32,
    try_mul_mat_id_mmvq_fused, try_repeat_f32, try_scale_f32, try_sum_rows_f32, try_topk_f32,
    MoeGatingMode, MoeGroupWorkspaceLayout, MoeWeightKind, ARGSORT_MAX_NE0, MOE_MAX_EXPERTS,
    MOE_MAX_TOP_K,
};
use makepad_ai_cuda::splash_llm_qwen4::{
    try_qsa_fattn_sparse, try_qsa_score_blocks_strided_f32, try_qsa_select_blocks_i32,
    try_qsa_update_block_keys_f32, QsaKvFormat, QSA_MAX_HEAD_DIM, QSA_MAX_TOP_BLOCKS,
};
use makepad_ai_cuda::splash_quant::{dequant_f8_e4m3_bf16, get_rows_f8_e4m3_f32};
use crate::{
    ggml_row_size_for_type, ggml_type_size_for_type, Context, Op, SortOrder, Tensor, TensorId,
    TensorType, GGML_ROPE_TYPE_IMROPE, GGML_ROPE_TYPE_MROPE, GGML_ROPE_TYPE_NEOX,
    GGML_ROPE_TYPE_NORMAL, GGML_ROPE_TYPE_VISION,
};

use super::{
    act_scratch_bytes, weight_scratch_bytes, CudaDeviceFeatures, CudaScratchSpec, ScratchEpoch,
    GEMM_F16_MIN_COLUMNS, GEMM_SLAB_BYTES, GRAPH_ACT_SCRATCH, GRAPH_WEIGHT_SCRATCH,
};
use crate::error::{LlamaError, Result};
use crate::gpu_exec::gemm::{ptx::CudaGemm, GemmInput};
use crate::runtime::{
    build_hybrid_decode_graph_with_attention_key_count, build_hybrid_decode_graph_with_sequences,
    build_hybrid_decode_writes,
    collect_hybrid_decode_run, import_hybrid_graph_context, validate_hybrid_decode_layout,
    HybridDecodeBatchLayout, HybridDecodeGraph, HybridDecodeOutputConfig, HybridDecodeRun,
    HybridDecodeSpec, HybridSharedCacheTensorIds, ImportedHybridGraphContext, LogitsProbeInput,
};
use crate::sampler::{needs_all, RowOut, RowReadout, RowWeights, WEIGH_CANDIDATES, WEIGH_CHUNK};
use crate::weights::LoadedGgufWeights;

// cudaMemcpyKind::cudaMemcpyDeviceToDevice. Official ggml-cuda cpy.cu:418.
const CUDA_MEMCPY_DEVICE_TO_DEVICE: i32 = 3;

/// Mat-vec kernels handle this many activation columns; larger M takes the
/// slab-dequant cuBLAS GEMM path (prefill).
///
/// Public because it is a *numerical* boundary as well as a performance one:
/// at or below it the K-quants run the official `mul_mat_vec_q`, which
/// quantizes the activations to Q8_1, and above it they run a bf16 slab GEMM.
/// The canary has to know where that line is to place its cases on both sides
/// of it, and it must read the line rather than keep a second copy that drifts.
pub const MMV_MAX_COLUMNS: usize = 8;
/// The signature every maskless-attention kernel shares, so the dispatch can
/// pick one by shape and call it once.
type RoformerAttnFn = unsafe fn(
    *const c_void,
    *const c_void,
    *const c_void,
    *mut c_void,
    i32,
    i32,
    i32,
    i32,
    i32,
    i32,
    f32,
    usize,
    usize,
    usize,
    usize,
    usize,
    usize,
    usize,
    usize,
    usize,
    usize,
    usize,
    usize,
    cudaStream_t,
) -> makepad_ai_cuda::llm_ops::CudaError;

/// VRAM the arena refuses to consume (driver/display/allocator slack).
const VRAM_RESERVE_DEFAULT: u64 = 1 << 30;

/// Free VRAM that must remain after the model's arena is placed (headroom for
/// the desktop and other processes); `MAKEPAD_LLM_VRAM_RESERVE_MB` overrides the 1 GiB default,
/// and the UI's reserve (`crate::set_ui_reserve_bytes`) raises it.
pub(super) fn vram_reserve_bytes() -> u64 {
    std::env::var("MAKEPAD_LLM_VRAM_RESERVE_MB")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(|mb| mb << 20)
        .unwrap_or(VRAM_RESERVE_DEFAULT)
        .max(crate::ui_reserve_bytes())
}

fn host_split_enabled() -> bool {
    HOST_SPLIT_ENABLED.with(Cell::get)
}

#[derive(Default, Clone, Debug)]
pub struct HostSplit {
    pub tokens: u64,
    pub write_bytes: u64,
    pub host_pre_ms: f64,
    pub host_h2d_ms: f64,
    pub host_launch_cpu_ms: f64,
    pub gpu_graph_ms: f64,
    pub gpu_d2h_ms: f64,
    pub host_collect_ms: f64,
    pub wall_ms: f64,
}

impl HostSplit {
    pub fn per_token(&self) -> HostSplit {
        let n = self.tokens.max(1) as f64;
        HostSplit {
            tokens: self.tokens,
            write_bytes: if self.tokens == 0 {
                0
            } else {
                self.write_bytes / self.tokens
            },
            host_pre_ms: self.host_pre_ms / n,
            host_h2d_ms: self.host_h2d_ms / n,
            host_launch_cpu_ms: self.host_launch_cpu_ms / n,
            gpu_graph_ms: self.gpu_graph_ms / n,
            gpu_d2h_ms: self.gpu_d2h_ms / n,
            host_collect_ms: self.host_collect_ms / n,
            wall_ms: self.wall_ms / n,
        }
    }

    pub fn host_outside_gpu_ms(&self) -> f64 {
        (self.wall_ms - self.gpu_graph_ms - self.gpu_d2h_ms).max(0.0)
    }

    pub fn report_line(&self) -> String {
        let pt = self.per_token();
        format!(
            "host.split: tokens={} write_b/tok={} host_pre={:.3} h2d_cpu={:.3} launch_cpu={:.3} \
             gpu_graph={:.3} gpu_d2h={:.3} host_collect={:.3} host_outside={:.3} wall={:.3} ms/tok",
            pt.tokens,
            pt.write_bytes,
            pt.host_pre_ms,
            pt.host_h2d_ms,
            pt.host_launch_cpu_ms,
            pt.gpu_graph_ms,
            pt.gpu_d2h_ms,
            pt.host_collect_ms,
            pt.host_outside_gpu_ms(),
            pt.wall_ms,
        )
    }
}

thread_local! {
    static HOST_SPLIT_ENABLED: Cell<bool> = const { Cell::new(false) };
    static HOST_SPLIT: RefCell<HostSplit> = RefCell::new(HostSplit::default());
    /// Set while a CUDA graph capture is open on this thread's stream. A
    /// device allocation there is illegal (and would move a pointer the
    /// capture is recording), so `Scratch::ensure` refuses to grow while it is
    /// set. The device state is `Rc` and the stream is per-thread, so a
    /// thread-local is exactly the right scope.
    static GRAPH_CAPTURE_OPEN: Cell<bool> = const { Cell::new(false) };
}

fn graph_capture_open() -> bool {
    GRAPH_CAPTURE_OPEN.with(|open| open.get())
}

/// Marks a capture as open for its lifetime, and closes it on drop so an
/// early return through the `?` in the capture body cannot leave it stuck on.
struct GraphCaptureGuard;

impl GraphCaptureGuard {
    fn open() -> Self {
        GRAPH_CAPTURE_OPEN.with(|open| open.set(true));
        Self
    }
}

impl Drop for GraphCaptureGuard {
    fn drop(&mut self) {
        GRAPH_CAPTURE_OPEN.with(|open| open.set(false));
    }
}

pub fn host_split_reset() {
    HOST_SPLIT.with(|slot| *slot.borrow_mut() = HostSplit::default());
}

pub fn host_split_set_enabled(enabled: bool) {
    HOST_SPLIT_ENABLED.with(|slot| slot.set(enabled));
}

pub fn host_split_snapshot() -> HostSplit {
    HOST_SPLIT.with(|slot| slot.borrow().clone())
}

const BIN_ADD: i32 = 0;
const BIN_SUB: i32 = 1;
const BIN_MUL: i32 = 2;
const BIN_DIV: i32 = 3;

type CudaErr = i32;
type CudaEvent = *mut c_void;

fn cuda_err_str(err: CudaErr) -> String {
    unsafe {
        let ptr = cudaGetErrorString(err);
        if ptr.is_null() {
            format!("cuda error {err}")
        } else {
            std::ffi::CStr::from_ptr(ptr).to_string_lossy().into_owned()
        }
    }
}

pub(super) fn check(err: CudaErr, what: &str) -> Result<()> {
    if err != CUDA_SUCCESS {
        return Err(LlamaError::format(format!(
            "cuda {what} failed: {}",
            cuda_err_str(err)
        )));
    }
    Ok(())
}

struct DeviceState {
    stream: cudaStream_t,
    gemm: CudaGemm,
    features: CudaDeviceFeatures,
    grouped_fp8: bool,
    scratch_weights: RefCell<Scratch>,
    scratch_acts: RefCell<Scratch>,
    // llama-context.cpp:1943-1950: logits land in the device host buffer
    // (pinned) so D2H is DMA, not a WDDM bounce through a fresh Vec.
    scratch_host: RefCell<HostScratch>,
    // The sampler's weighing: its own device scratch (no captured graph holds
    // these pointers, so growing it invalidates nothing) and its own pinned
    // staging, so weighing never waits on the graph inputs' staged copies.
    sampler_dev: RefCell<Scratch>,
    sampler_host: RefCell<HostScratch>,
    last_q81_src: Cell<*const f32>,
    last_q81_k: Cell<usize>,
    last_q81_m: Cell<usize>,
    split_ev0: Cell<CudaEvent>,
    split_ev1: Cell<CudaEvent>,
    split_ev2: Cell<CudaEvent>,
}

struct Scratch {
    ptr: *mut c_void,
    size: usize,
    /// Bumped on every realloc — see [`ScratchEpoch`]. This buffer is shared
    /// by every `Compiled`, and each `Compiled` may hold a CUDA graph with
    /// this pointer baked in, so a growth here invalidates all of them.
    epoch: ScratchEpoch,
}

impl Scratch {
    fn ensure(&mut self, size: usize, what: &str) -> Result<*mut c_void> {
        if self.size < size {
            // cudaMalloc on a capturing stream is illegal, and anything the
            // capture already recorded would point at the buffer we are about
            // to free. The pre-capture reserves exist precisely so this cannot
            // happen; if it ever does, say so instead of corrupting a graph.
            if graph_capture_open() {
                return Err(LlamaError::format(format!(
                    "{what}: device scratch must grow {} -> {size} bytes DURING CUDA graph \
                     capture. Raise the pre-capture reserve (activation floor {GRAPH_ACT_SCRATCH} bytes / \
                     weight floor {GRAPH_WEIGHT_SCRATCH} bytes) so the buffer is already large enough.",
                    self.size
                )));
            }
            unsafe {
                if !self.ptr.is_null() {
                    cudaFree(self.ptr);
                    self.ptr = std::ptr::null_mut();
                    self.size = 0;
                }
                let mut ptr = std::ptr::null_mut();
                check(cudaMalloc(&mut ptr, size), what)?;
                self.ptr = ptr;
                self.size = size;
            }
            self.epoch.bump();
        }
        Ok(self.ptr)
    }
}

struct HostScratch {
    ptr: *mut c_void,
    size: usize,
}

impl HostScratch {
    fn ensure(&mut self, size: usize, stream: cudaStream_t, what: &str) -> Result<*mut u8> {
        if self.size < size {
            unsafe {
                if !self.ptr.is_null() {
                    // Queued async copies may still be reading this pinned
                    // buffer (write_inputs H2D stages through it and does not
                    // sync); freeing it mid-flight is UB. Drain first.
                    check(cudaStreamSynchronize(stream), "pinned realloc drain")?;
                    cudaFreeHost(self.ptr);
                    self.ptr = std::ptr::null_mut();
                    self.size = 0;
                }
                let mut ptr = std::ptr::null_mut();
                check(cudaHostAlloc(&mut ptr, size, 0), what)?;
                self.ptr = ptr;
                self.size = size;
            }
        }
        Ok(self.ptr as *mut u8)
    }
}

impl DeviceState {
    /// The combined pointer-stability epoch of both device scratch buffers.
    /// Changes whenever either one is re-allocated, which is exactly when
    /// every previously captured CUDA graph goes stale.
    fn scratch_epoch(&self) -> (ScratchEpoch, ScratchEpoch) {
        (
            self.scratch_weights.borrow().epoch,
            self.scratch_acts.borrow().epoch,
        )
    }
}

impl Drop for DeviceState {
    fn drop(&mut self) {
        unsafe {
            let weights = self.scratch_weights.get_mut();
            if !weights.ptr.is_null() {
                cudaFree(weights.ptr);
            }
            let acts = self.scratch_acts.get_mut();
            if !acts.ptr.is_null() {
                cudaFree(acts.ptr);
            }
            let host = self.scratch_host.get_mut();
            if !host.ptr.is_null() {
                cudaFreeHost(host.ptr);
            }
            let sampler = self.sampler_dev.get_mut();
            if !sampler.ptr.is_null() {
                cudaFree(sampler.ptr);
            }
            let sampler_host = self.sampler_host.get_mut();
            if !sampler_host.ptr.is_null() {
                cudaFreeHost(sampler_host.ptr);
            }
            for ev in [self.split_ev0.get(), self.split_ev1.get(), self.split_ev2.get()] {
                if !ev.is_null() {
                    cudaEventDestroy(ev);
                }
            }
            // SAFETY: DeviceState owns the GEMM handle and its stream.
            self.gemm.destroy_blas();
            cudaStreamDestroy(self.stream);
        }
    }
}

pub(super) struct Runtime {
    state: Rc<DeviceState>,
}

pub(super) struct Arena {
    state: Rc<DeviceState>,
    ro_dev: *mut c_void,
    ro_split: usize,
    main_dev: *mut c_void,
    main_size: usize,
}

impl Arena {
    fn ptr_at(&self, offset: usize, len: usize) -> Result<*mut c_void> {
        if offset < self.ro_split {
            if offset + len > self.ro_split {
                return Err(LlamaError::format(
                    "device range straddles the read-only weight region",
                ));
            }
            Ok(unsafe { (self.ro_dev as *mut u8).add(offset) } as *mut c_void)
        } else {
            let rel = offset - self.ro_split;
            if rel + len > self.main_size {
                return Err(LlamaError::format(format!(
                    "device range [{}..+{}) exceeds arena size {}",
                    offset, len, self.main_size
                )));
            }
            Ok(unsafe { (self.main_dev as *mut u8).add(rel) } as *mut c_void)
        }
    }
}

impl Drop for Arena {
    fn drop(&mut self) {
        unsafe {
            cudaStreamSynchronize(self.state.stream);
            if !self.ro_dev.is_null() {
                cudaFree(self.ro_dev);
            }
            if !self.main_dev.is_null() {
                cudaFree(self.main_dev);
            }
        }
    }
}

impl Runtime {
    pub(super) fn new() -> Result<Self> {
        Self::with_grouped_fp8(makepad_ai_cuda::native_mma_enabled())
    }

    fn with_grouped_fp8(grouped_fp8: bool) -> Result<Self> {
        unsafe {
            let mut count = 0;
            check(cudaGetDeviceCount(&mut count), "device count")?;
            if count <= 0 {
                return Err(LlamaError::unsupported("no CUDA device present"));
            }
            let device: i32 = std::env::var("MAKEPAD_LLAMA_CUDA_DEVICE")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            check(cudaSetDevice(device), "set device")?;
            // The kernels are compiled for the device when they load, and the PTX driver
            // has no target below sm_80: such a device is refused here, as unsupported.
            let ptx_device = makepad_ai_cuda::ptx_driver::PtxDevice::primary(device)
                .map_err(|error| LlamaError::unsupported(format!("CUDA device {device}: {error}")))?;
            let kernel_arch = ptx_device.arch
                .target_str()
                .trim_start_matches("sm_");
            makepad_ai_cuda::splash_llm::preload_llm_kernels(device).map_err(LlamaError::format)?;
            makepad_ai_cuda::splash_quant::preload_linear_kernels(device).map_err(LlamaError::format)?;

            let mut name = [0u8; 256];
            let (mut cc_major, mut cc_minor, mut sm_count) = (0i32, 0i32, 0i32);
            let mut total_mem = 0usize;
            check(
                device_info(
                    device,
                    name.as_mut_ptr(),
                    name.len() as i32,
                    &mut cc_major,
                    &mut cc_minor,
                    &mut total_mem,
                    &mut sm_count,
                ),
                "device info",
            )?;
            let name_len = name.iter().position(|&b| b == 0).unwrap_or(0);
            let device_name = String::from_utf8_lossy(&name[..name_len]).into_owned();

            let (mut free, mut total) = (0usize, 0usize);
            check(cudaMemGetInfo(&mut free, &mut total), "mem info")?;

            let mut stream: cudaStream_t = std::ptr::null_mut();
            check(
                cudaStreamCreateWithFlags(&mut stream, CUDA_STREAM_NON_BLOCKING),
                "stream create",
            )?;
            // SAFETY: the stream belongs to the selected device and is destroyed last.
            let gemm = match CudaGemm::new(&ptx_device, stream) {
                Ok(gemm) => gemm,
                Err(error) => {
                    cudaStreamDestroy(stream);
                    return Err(LlamaError::unsupported(error));
                }
            };

            let mut split_ev0 = std::ptr::null_mut();
            let mut split_ev1 = std::ptr::null_mut();
            let mut split_ev2 = std::ptr::null_mut();
            if host_split_enabled() {
                if cudaEventCreate(&mut split_ev0) != CUDA_SUCCESS
                    || cudaEventCreate(&mut split_ev1) != CUDA_SUCCESS
                    || cudaEventCreate(&mut split_ev2) != CUDA_SUCCESS
                {
                    if !split_ev0.is_null() {
                        cudaEventDestroy(split_ev0);
                    }
                    if !split_ev1.is_null() {
                        cudaEventDestroy(split_ev1);
                    }
                    if !split_ev2.is_null() {
                        cudaEventDestroy(split_ev2);
                    }
                    split_ev0 = std::ptr::null_mut();
                    split_ev1 = std::ptr::null_mut();
                    split_ev2 = std::ptr::null_mut();
                }
            }

            Ok(Self {
                state: Rc::new(DeviceState {
                    stream,
                    gemm,
                    grouped_fp8,
                    features: CudaDeviceFeatures {
                        device_name,
                        compute_capability: (cc_major as u32, cc_minor as u32),
                        total_vram_bytes: total as u64,
                        free_vram_bytes: free as u64,
                        sm_count: sm_count as u32,
                        compiled_arch: kernel_arch,
                    },
                    scratch_weights: RefCell::new(Scratch {
                        ptr: std::ptr::null_mut(),
                        size: 0,
                        epoch: ScratchEpoch::default(),
                    }),
                    scratch_acts: RefCell::new(Scratch {
                        ptr: std::ptr::null_mut(),
                        size: 0,
                        epoch: ScratchEpoch::default(),
                    }),
                    scratch_host: RefCell::new(HostScratch {
                        ptr: std::ptr::null_mut(),
                        size: 0,
                    }),
                    sampler_dev: RefCell::new(Scratch {
                        ptr: std::ptr::null_mut(),
                        size: 0,
                        epoch: ScratchEpoch::default(),
                    }),
                    sampler_host: RefCell::new(HostScratch {
                        ptr: std::ptr::null_mut(),
                        size: 0,
                    }),
                    last_q81_src: Cell::new(std::ptr::null()),
                    last_q81_k: Cell::new(0),
                    last_q81_m: Cell::new(0),
                    split_ev0: Cell::new(split_ev0),
                    split_ev1: Cell::new(split_ev1),
                    split_ev2: Cell::new(split_ev2),
                }),
            })
        }
    }

    pub(super) fn features(&self) -> CudaDeviceFeatures {
        let mut features = self.state.features.clone();
        let (mut free, mut total) = (0usize, 0usize);
        unsafe {
            if cudaMemGetInfo(&mut free, &mut total) == CUDA_SUCCESS {
                features.free_vram_bytes = free as u64;
                features.total_vram_bytes = total as u64;
            }
        }
        features
    }

    pub(super) fn reserve_graph_scratch(&self, shape: CudaScratchSpec) -> Result<()> {
        let features = self.features();
        let act_target = act_scratch_bytes(features.sm_count, shape);
        let weight_target = weight_scratch_bytes(shape);
        let mut acts = self.state.scratch_acts.borrow_mut();
        let mut weights = self.state.scratch_weights.borrow_mut();
        let delta = act_target.saturating_sub(acts.size)
            .saturating_add(weight_target.saturating_sub(weights.size));
        let reserve = vram_reserve_bytes();
        if (delta as u64).saturating_add(reserve) > features.free_vram_bytes {
            return Err(LlamaError::unsupported(format!(
                "CUDA graph scratch needs {delta} more bytes plus {reserve} bytes reserve, {} bytes free",
                features.free_vram_bytes,
            )));
        }
        acts.ensure(act_target, "graph act scratch")?;
        weights.ensure(weight_target, "graph weight scratch")?;
        Ok(())
    }

    pub(super) fn scratch_bytes(&self) -> usize {
        self.state.scratch_acts.borrow().size.saturating_add(self.state.scratch_weights.borrow().size)
    }

    pub(super) fn reserve_main_buffer_size(
        &self,
        weights: &LoadedGgufWeights,
        spec: &HybridDecodeSpec,
        shared_cache: Option<&HybridSharedCacheTensorIds>,
        n_tokens: usize,
        n_outputs: usize,
    ) -> Result<usize> {
        let ImportedHybridGraphContext {
            mut ctx,
            tensor_ids,
            mut shared_cache,
        } = import_hybrid_graph_context(weights, shared_cache, false)?;
        let key_count = default_reserve_key_count(spec);
        fp8::import_cache(&mut ctx, spec, shared_cache.as_mut())?;
        let mut decode = build_hybrid_decode_graph_with_attention_key_count(
            &mut ctx,
            &tensor_ids,
            spec,
            shared_cache.as_ref(),
            n_tokens,
            n_outputs,
            // The reserve is for the WIDEST graph the session might build, and
            // a window that starts higher in the arena is never wider than one
            // that starts at row 0. Sizing from base 0 therefore covers every
            // slot's own window as well.
            0,
            key_count,
        )?;
        let qsa_bounds = fp8::prepare(&mut ctx, spec, &mut decode)?;
        let plan = plan_graph(&ctx, &decode, qsa_bounds)?;
        Ok(plan.required_size)
    }

    pub(super) fn create_context_arena(&self, ctx: &Context) -> Result<Arena> {
        self.create_context_arena_with_progress(ctx, &mut |_, _| {})
    }

    pub(super) fn create_context_arena_with_progress(
        &self,
        ctx: &Context,
        progress: &mut dyn FnMut(usize, usize),
    ) -> Result<Arena> {
        self.create_context_arena_sized(ctx, 0, progress)
    }

    /// As above, but guaranteeing at least `min_total` bytes of address space.
    ///
    /// A context built with `set_no_alloc(true)` deliberately sizes its arena
    /// to the real leaves only and leaves every intermediate to the graph
    /// planner — so the device buffer has to be sized from the PLAN, not from
    /// `ctx.mem_size()`, or the first planned activation lands out of bounds.
    pub(super) fn create_context_arena_sized(
        &self,
        ctx: &Context,
        min_total: usize,
        progress: &mut dyn FnMut(usize, usize),
    ) -> Result<Arena> {
        let ro_split = ctx.ro_split();
        let main_size = ctx.mem_size().max(min_total) - ro_split;
        let required = (ro_split + main_size) as u64;
        let features = self.features();
        let reserve = vram_reserve_bytes();
        if required + reserve > features.free_vram_bytes {
            return Err(LlamaError::unsupported(format!(
                "model needs {:.2} GiB device memory (+{:.1} GiB reserve) but only {:.2} GiB \
                 of {:.2} GiB VRAM is free on {}",
                required as f64 / (1u64 << 30) as f64,
                reserve as f64 / (1u64 << 30) as f64,
                features.free_vram_bytes as f64 / (1u64 << 30) as f64,
                features.total_vram_bytes as f64 / (1u64 << 30) as f64,
                features.device_name,
            )));
        }

        unsafe {
            let stream = self.state.stream;
            let mut ro_dev: *mut c_void = std::ptr::null_mut();
            if ro_split > 0 {
                check(cudaMalloc(&mut ro_dev, ro_split), "weights region alloc")?;
            }
            let mut main_dev: *mut c_void = std::ptr::null_mut();
            let alloc = cudaMalloc(&mut main_dev, main_size.max(1));
            if alloc != CUDA_SUCCESS {
                if !ro_dev.is_null() {
                    cudaFree(ro_dev);
                }
                return Err(LlamaError::format(format!(
                    "cuda arena alloc failed: {}",
                    cuda_err_str(alloc)
                )));
            }
            let arena = Arena {
                state: self.state.clone(),
                ro_dev,
                ro_split,
                main_dev,
                main_size,
            };

            // Upload the weight region once (chunked; source is the mmap so
            // clean pages stream straight from the file cache), zero the
            // dirty region, then upload the resident dirty prefix (caches,
            // and the whole weight arena for non-mmap contexts).
            const CHUNK: usize = 256 << 20;
            let mut offset = 0usize;
            progress(0, ro_split);
            while offset < ro_split {
                let len = CHUNK.min(ro_split - offset);
                let host = ctx.ro_chunk_at(offset, len).map_err(LlamaError::format)?;
                let step = host.len();
                check(
                    cudaMemcpyAsync(
                        arena.ptr_at(offset, step)?,
                        host.as_ptr() as *const c_void,
                        step,
                        CUDA_MEMCPY_HOST_TO_DEVICE,
                        stream,
                    ),
                    "weights upload",
                )?;
                // Bounded in-flight window: one chunk at a time.
                check(cudaStreamSynchronize(stream), "weights upload sync")?;
                offset += step;
                progress(offset, ro_split);
            }
            check(
                cudaMemsetAsync(arena.main_dev, 0, arena.main_size.max(1), stream),
                "dirty region clear",
            )?;
            let dirty_used = ctx.used_mem().saturating_sub(ro_split);
            let total = ro_split.saturating_add(dirty_used);
            let mut offset = 0usize;
            while offset < dirty_used {
                let len = CHUNK.min(dirty_used - offset);
                let host = ctx
                    .data_at(ro_split + offset, len)
                    .map_err(LlamaError::format)?;
                check(
                    cudaMemcpyAsync(
                        arena.ptr_at(ro_split + offset, len)?,
                        host.as_ptr() as *const c_void,
                        len,
                        CUDA_MEMCPY_HOST_TO_DEVICE,
                        stream,
                    ),
                    "state upload",
                )?;
                check(cudaStreamSynchronize(stream), "state upload sync")?;
                offset += len;
                progress(ro_split + offset, total.max(1));
            }
            check(cudaStreamSynchronize(stream), "arena upload sync")?;
            Ok(arena)
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn compile_hybrid_decode(
        &self,
        weights: &mut LoadedGgufWeights,
        spec: &HybridDecodeSpec,
        shared_cache: &HybridSharedCacheTensorIds,
        arena: &Arena,
        n_tokens: usize,
        n_outputs: usize,
        attention_key_base: usize,
        attention_key_count: usize,
        n_seqs: usize,
    ) -> Result<Compiled> {
        let ImportedHybridGraphContext {
            mut ctx,
            tensor_ids,
            mut shared_cache,
        } = import_hybrid_graph_context(weights, Some(shared_cache), false)?;
        fp8::import_cache(&mut ctx, spec, shared_cache.as_mut())?;
        let mut decode = build_hybrid_decode_graph_with_sequences(
            &mut ctx,
            &tensor_ids,
            spec,
            shared_cache.as_ref(),
            n_tokens,
            n_outputs,
            attention_key_base,
            attention_key_count,
            n_seqs,
        )?;
        let qsa_bounds = fp8::prepare(&mut ctx, spec, &mut decode)?;
        let plan = plan_graph(&ctx, &decode, qsa_bounds)?;
        if plan.required_size > ctx.mem_size() {
            return Err(LlamaError::format(format!(
                "context out of memory allocating {} bytes for graph activations \
                 (context arena is {} bytes)",
                plan.required_size - ctx.used_mem(),
                ctx.mem_size(),
            )));
        }
        // Official ggml_cuda_graph_check_compability (ggml-cuda.cu:2930)
        // captures cuBLAS GEMM. Scratch is reserved in execute_with_graph
        // before BeginCapture so cudaMalloc cannot ACCESS_VIOLATION.
        Ok(Compiled {
            state: self.state.clone(),
            arena: ArenaRef {
                ro_dev: arena.ro_dev,
                ro_split: arena.ro_split,
                main_dev: arena.main_dev,
                main_size: arena.main_size,
                _keep: arena.state.clone(),
            },
            spec: spec.clone(),
            ctx,
            qsa_bounds,
            decode,
            plan,
            graph_exec: RefCell::new(None),
            graph_scratch_epoch: Cell::new(Default::default()),
            graph_disabled: Cell::new(false),
            graph_warmup: Cell::new(false),
        })
    }

    /// Test/validation entry: execute an arbitrary graph over `ctx` through
    /// the exact planner/dispatch path the session uses, returning the
    /// requested tensors' bytes. Creates (and frees) a private device arena.
    pub(super) fn execute_raw_graph(
        &self,
        ctx: &Context,
        graph: &crate::Graph,
        pinned: &[TensorId],
        writes: &[(TensorId, Vec<u8>)],
        wanted: &[TensorId],
    ) -> Result<BTreeMap<TensorId, Vec<u8>>> {
        let plan = plan_raw_graph(ctx, graph, pinned, super::CudaGraphOptions::default())?;
        if plan.required_size > ctx.mem_size() {
            return Err(LlamaError::format(format!(
                "context out of memory allocating {} bytes for graph activations",
                plan.required_size - ctx.used_mem(),
            )));
        }
        let arena = self.create_context_arena(ctx)?;
        let arena_ref = ArenaRef {
            ro_dev: arena.ro_dev,
            ro_split: arena.ro_split,
            main_dev: arena.main_dev,
            main_size: arena.main_size,
            _keep: arena.state.clone(),
        };
        let view = ExecView {
            state: &self.state,
            arena: &arena_ref,
            ctx,
            plan: &plan,
        };
        view.run(writes, wanted)
    }

    /// Plan `graph` once, mirror `ctx` to the device once, and keep both for
    /// repeated execution.
    ///
    /// This is `execute_raw_graph` split at its seam. That entry re-plans and
    /// re-uploads the whole arena on every call, which is right for a one-shot
    /// canary and catastrophic for a model that runs the same graph over and
    /// over (BS-RoFormer: ~700 dispatches and 264-527 MB of weights per
    /// 5.5-second span of audio). The device buffer is sized from the plan,
    /// not from `ctx.mem_size()`, so a `no_alloc` graph context works.
    pub(super) fn create_raw_session(
        &self,
        ctx: &Context,
        graph: &crate::Graph,
        pinned: &[TensorId],
        options: super::CudaGraphOptions,
        progress: &mut dyn FnMut(usize, usize),
    ) -> Result<RawSession> {
        let plan = plan_raw_graph(ctx, graph, pinned, options)?;
        let arena = self.create_context_arena_sized(ctx, plan.required_size, progress)?;
        let arena_ref = ArenaRef {
            ro_dev: arena.ro_dev,
            ro_split: arena.ro_split,
            main_dev: arena.main_dev,
            main_size: arena.main_size,
            _keep: arena.state.clone(),
        };
        Ok(RawSession {
            state: self.state.clone(),
            _arena: Rc::new(arena),
            arena: arena_ref,
            plan,
        })
    }

    /// Compile sequential graph shapes over one persistent context image.
    /// Only planned temporaries overlap; allocated context leaves keep their
    /// offsets and contents when execution switches between shapes.
    pub(super) fn create_raw_sessions(
        &self,
        ctx: &Context,
        graphs: &[(&crate::Graph, &[TensorId])],
    ) -> Result<Vec<RawSession>> {
        let plans = graphs.iter().map(|(graph, pins)| {
            plan_raw_graph(ctx, graph, pins, super::CudaGraphOptions::default())
        }).collect::<Result<Vec<_>>>()?;
        if plans.is_empty() { return Ok(Vec::new()); }
        let size = plans.iter().map(|p| p.required_size).max().unwrap();
        let arena = Rc::new(self.create_context_arena_sized(ctx, size, &mut |_, _| {})?);
        Ok(plans.into_iter().map(|plan| RawSession {
            state: self.state.clone(),
            _arena: arena.clone(),
            arena: ArenaRef {
                ro_dev: arena.ro_dev,
                ro_split: arena.ro_split,
                main_dev: arena.main_dev,
                main_size: arena.main_size,
                _keep: arena.state.clone(),
            },
            plan,
        }).collect())
    }

    pub(super) fn read_arena_bytes(
        &self,
        arena: &Arena,
        offset: usize,
        len: usize,
    ) -> Result<Vec<u8>> {
        let mut out = vec![0u8; len];
        unsafe {
            check(
                cudaMemcpyAsync(
                    out.as_mut_ptr() as *mut c_void,
                    arena.ptr_at(offset, len)?,
                    len,
                    CUDA_MEMCPY_DEVICE_TO_HOST,
                    self.state.stream,
                ),
                "arena readback",
            )?;
            check(cudaStreamSynchronize(self.state.stream), "arena readback sync")?;
        }
        Ok(out)
    }

    pub(super) fn write_arena_bytes(
        &self,
        arena: &Arena,
        offset: usize,
        bytes: &[u8],
    ) -> Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        if offset < arena.ro_split {
            return Err(LlamaError::format(format!(
                "refusing to write read-only CUDA arena range [{}..+{}) below split {}",
                offset,
                bytes.len(),
                arena.ro_split,
            )));
        }
        unsafe {
            // Same drain as `clear_arena_ranges`: a late write from the
            // previous run must not land on top of the restored bytes.
            check(cudaDeviceSynchronize(), "state write drain")?;
            check(
                cudaMemcpyAsync(
                    arena.ptr_at(offset, bytes.len())?,
                    bytes.as_ptr() as *const c_void,
                    bytes.len(),
                    CUDA_MEMCPY_HOST_TO_DEVICE,
                    self.state.stream,
                ),
                "state write",
            )?;
            check(cudaStreamSynchronize(self.state.stream), "state write sync")?;
        }
        Ok(())
    }

    pub(super) fn clear_arena_ranges(
        &self,
        arena: &Arena,
        ranges: &[(usize, usize)],
    ) -> Result<()> {
        unsafe {
            // Drain EVERYTHING first. The previous run's tail (graph replays,
            // fixup passes) can still be writing cache rows when this clear
            // runs; a stream-local sync only orders against our own stream,
            // so late writes land after the memset and the next prefill reads
            // them — the reset-nondeterminism bug (identical prompts, temp 0,
            // different logits on every post-decode run).
            check(cudaDeviceSynchronize(), "state reset drain")?;
            for &(offset, len) in ranges {
                if len == 0 {
                    continue;
                }
                if offset < arena.ro_split {
                    return Err(LlamaError::format(format!(
                        "refusing to clear read-only CUDA arena range [{}..+{}) below split {}",
                        offset, len, arena.ro_split,
                    )));
                }
                check(
                    cudaMemsetAsync(
                        arena.ptr_at(offset, len)?,
                        0,
                        len,
                        self.state.stream,
                    ),
                    "state reset",
                )?;
            }
            check(cudaStreamSynchronize(self.state.stream), "state reset sync")?;
        }
        Ok(())
    }
}

fn default_reserve_key_count(spec: &HybridDecodeSpec) -> usize {
    use crate::runtime::HybridLayerSpec;
    for layer in &spec.layers {
        if let HybridLayerSpec::Attention { decode, .. } = layer {
            return decode.cache.max_context as usize;
        }
    }
    1
}

// ---------------------------------------------------------------------------
// Planning
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
enum KernelSel {
    Skip,
    GetRowsF32,
    GetRowsF32_4d,
    GetRows16 { bf16: bool },
    GetRowsF8E4M3,
    GetRowsQuant(i32),
    SetRows { f16: bool },
    /// Quantize f32 rows into a q8_0 KV cache.
    SetRowsQ8,
    SetRowsFp8 { d: usize, heads: usize },
    /// q8_0 (strided view) -> contiguous f16, ahead of the f16 flash kernels.
    DequantQ8,
    SoftMaxMasked,
    FlashDecode,
    FlashMma,
    FlashVec,
    FlashFp8,
    QsaSparse { q_pos_id: TensorId },
    Norm { l2: bool },
    // ggml GGML_OP_NORM: mean/variance LayerNorm. `Norm` above is RMS/L2 math
    // and is not a substitute.
    LayerNorm,
    UpscaleBilinear { aa: bool },
    UpscaleNearest,
    // llama.cpp ggml-cuda.cu:3994-4004 RMS_NORM + MUL (+ ADD)
    NormMul { add: bool },
    RopeMulti,
    // GGML_ROPE_TYPE_VISION: two sections, pair split at `n_dims` and a
    // sector-indexed theta. Shares the MROPE bit with `RopeMulti` but is a
    // different kernel — routing it to `RopeMulti` is silently wrong.
    RopeVision,
    // ggml GGML_ROPE_TYPE_NORMAL: interleaved adjacent pairs, NOT the
    // split-half convention `RopeMulti` implements.
    RopeNormal,
    // Batched, maskless, non-causal f32 attention (BS-RoFormer axial
    // attention). The `Flash*` kernels above all require an f16 KV cache and
    // a mask and have no batch axis.
    RoformerAttn,
    Unary(i32),
    // llama.cpp ggml-cuda.cu:4012-4017 UNARY(SILU/SIGMOID/SOFTPLUS) + MUL
    UnaryMul(i32),
    Glu(i32),
    GluStrided(i32),
    Binary(i32),
    SumRows,
    Clamp,
    Scale,
    Repeat,
    Argsort { desc: bool },
    TopK,
    MoeRouterFused {
        logits: TensorId,
        selected_ids: TensorId,
        out_weights: TensorId,
        gating: MoeGatingMode,
        normalize: bool,
        weight_scale: f32,
    },
    MulMatId { kind: MoeWeightKind },
    MulMatIdFusedSwiglu {
        kind: MoeWeightKind,
        up_w: TensorId,
        gate_w: TensorId,
        act: TensorId,
        ids: TensorId,
        merged: bool,
    },
    MmvF8E4M3,
    GemmF8E4M3,
    MmvQuant(i32),
    MmvqFusedSwiglu { kind: i32 },
    GemmQuant(i32),
    MmvF32,
    GemmF32,
    GemmF16,
    GemmBf16,
    CastContiguous { src_type: i32, dst_type: i32 },
    MulMatBatched { a_f16: bool },
    CopyStrided,
    // llama.cpp qwen35.cpp:276 / ggml-cuda.cu:2520: CPY view -> cache, not CONT+SET_ROWS
    CopyViewTo,
    Concat,
    // ggml IM2COL, 1D, f32 -> f32 (conv1d lowered to im2col + GEMM).
    Im2col1d,
    // ggml IM2COL, 2D, f32 -> f32 or f16 (conv2d lowered to im2col + GEMM).
    Im2col2d,
    SsmConv,
    // llama.cpp ggml-cuda.cu:4006 SSM_CONV + SILU
    SsmConvSilu,
    GatedDeltaNet,
    // The recurrent state never leaves its cache: the scan resumes from the
    // rows `get` gathers and writes its states (one per token when
    // checkpointing) into the rows `set` scatters them to. Both are Skip.
    GatedDeltaNetInCache { get: TensorId, set: TensorId },
}

struct PlannedNode {
    node_id: TensorId,
    kernel: KernelSel,
}

struct GraphPlan {
    nodes: Vec<PlannedNode>,
    bindings: BTreeMap<TensorId, usize>,
    required_size: usize,
    moe_scratch_bytes: usize,
    fused_mmvq: usize,
    fused_rms: usize,
    fused_unary: usize,
    fused_ssm: usize,
    fused_gdn_state: usize,
    fused_moe_router: usize,
    fused_moe_swiglu: usize,
    /// Host time this plan took, printed with the capture: a pass that grows
    /// with the graph shows here first, as a stall on a new shape.
    plan_ms: f64,
    options: super::CudaGraphOptions,
}

fn resolve_root(tensors: &[Tensor], id: TensorId) -> Result<(TensorId, usize)> {
    let mut current = id;
    let mut extra = 0usize;
    loop {
        let t = tensors
            .get(current)
            .ok_or_else(|| LlamaError::format(format!("invalid tensor id {current}")))?;
        if let Some(src) = t.view_src {
            extra += t.view_offs;
            current = src;
        } else {
            return Ok((current, extra));
        }
    }
}

/// GGUF tensor type -> CUDA `kind`. The four `MKLLM_QUANT_{Q3K,IQ4XS,IQ4NL,
/// IQ3S}` kinds are what unsloth's Dynamic (UD-) conversions sprinkle into
/// otherwise-K-quant files; without them a UD- GGUF fails graph planning with
/// "matmul with iq4_xs weights" before a single token is produced. They run on
/// the vendored official llama.cpp MMQ/MMVQ templates plus the ported row
/// dequant, never on the hand-written legacy kernels — see
/// `quant_kind_is_official_only`.
pub(super) fn quant_kind(ty: TensorType) -> Option<i32> {
    match ty {
        TensorType::Q4K => Some(MKLLM_QUANT_Q4K),
        TensorType::Q5K => Some(MKLLM_QUANT_Q5K),
        TensorType::Q6K => Some(MKLLM_QUANT_Q6K),
        TensorType::Q8_0 => Some(MKLLM_QUANT_Q80),
        TensorType::Q3K => Some(MKLLM_QUANT_Q3K),
        TensorType::IQ4Xs => Some(MKLLM_QUANT_IQ4XS),
        TensorType::IQ4Nl => Some(MKLLM_QUANT_IQ4NL),
        TensorType::IQ3S => Some(MKLLM_QUANT_IQ3S),
        TensorType::IQ3Xxs => Some(makepad_ai_cuda::llm_ops::QUANT_IQ3XXS),
        TensorType::IQ2S => Some(makepad_ai_cuda::llm_ops::QUANT_IQ2S),
        TensorType::IQ2Xs => Some(makepad_ai_cuda::llm_ops::QUANT_IQ2XS),
        TensorType::IQ2Xxs => Some(makepad_ai_cuda::llm_ops::QUANT_IQ2XXS),
        TensorType::MXFP4 => Some(makepad_ai_cuda::llm_ops::QUANT_MXFP4),
        TensorType::Q2K => Some(makepad_ai_cuda::llm_ops::QUANT_Q2K),
        _ => None,
    }
}

pub(super) fn moe_weight_kind(ty: TensorType) -> Option<MoeWeightKind> {
    match ty {
        TensorType::Q4K => Some(MoeWeightKind::Q4K),
        TensorType::Q5K => Some(MoeWeightKind::Q5K),
        TensorType::Q6K => Some(MoeWeightKind::Q6K),
        TensorType::Q8_0 => Some(MoeWeightKind::Q80),
        TensorType::Q3K => Some(MoeWeightKind::Q3K),
        TensorType::IQ4Xs => Some(MoeWeightKind::Iq4Xs),
        TensorType::IQ4Nl => Some(MoeWeightKind::Iq4Nl),
        TensorType::IQ3S => Some(MoeWeightKind::Iq3S),
        TensorType::IQ3Xxs => Some(MoeWeightKind::Iq3Xxs),
        TensorType::IQ2S => Some(MoeWeightKind::Iq2S),
        TensorType::IQ2Xs => Some(MoeWeightKind::Iq2Xs),
        TensorType::IQ2Xxs => Some(MoeWeightKind::Iq2Xxs),
        TensorType::MXFP4 => Some(MoeWeightKind::Mxfp4),
        TensorType::Q2K => Some(MoeWeightKind::Q2K),
        TensorType::F8E4M3 => Some(MoeWeightKind::F8E4M3),
        TensorType::BF16 => Some(MoeWeightKind::Bf16),
        TensorType::F16 => Some(MoeWeightKind::F16),
        TensorType::F32 => Some(MoeWeightKind::F32),
        _ => None,
    }
}

const MOE_GROUPED_MIN_M: usize = 8;

fn unsupported_node(t: &Tensor, why: &str) -> LlamaError {
    LlamaError::unsupported(format!(
        "CUDA executor cannot run node '{}' ({:?}): {}",
        t.name().unwrap_or("<unnamed>"),
        t.op,
        why
    ))
}

/// Destination over source extent per axis, and the bilinear sample offset, as
/// Metal's `dispatch_upscale` computes them.
fn upscale_factors(t: &Tensor, s: &Tensor) -> ([f32; 4], f32) {
    let mut sf: [f32; 4] = std::array::from_fn(|i| t.ne[i] as f32 / s.ne[i] as f32);
    if (t.op_param_i32(0) & crate::core::GGML_SCALE_FLAG_ALIGN_CORNERS) == 0 {
        return (sf, 0.5);
    }
    for i in 0..2 {
        if t.ne[i] > 1 && s.ne[i] > 1 {
            sf[i] = (t.ne[i] - 1) as f32 / (s.ne[i] - 1) as f32;
        }
    }
    (sf, 0.0)
}

/// The extents as the kernels take them.
fn extents_i32(t: &Tensor) -> Result<[i32; 4]> {
    let mut out = [0; 4];
    for (out, &ne) in out.iter_mut().zip(&t.ne) {
        *out = i32::try_from(ne).map_err(|_| unsupported_node(t, &format!("extent {ne} exceeds i32")))?;
    }
    Ok(out)
}

fn select_kernel(
    tensors: &[Tensor],
    t: &Tensor,
    options: super::CudaGraphOptions,
) -> Result<KernelSel> {
    let src = |i: usize| -> Result<&Tensor> {
        t.src[i]
            .and_then(|id| tensors.get(id))
            .ok_or_else(|| unsupported_node(t, &format!("missing src{i}")))
    };
    Ok(match t.op {
        Op::None | Op::View | Op::Reshape | Op::Permute | Op::Transpose => KernelSel::Skip,
        Op::Cont | Op::Cpy | Op::Dup => {
            let s = src(0)?;
            if s.desc.ty == TensorType::Q8_0 && t.desc.ty == TensorType::F16 {
                if s.ne[0] % 32 != 0 || t.ne != s.ne || !t.is_contiguous() {
                    return Err(unsupported_node(t, "q8_0 -> f16 copy shape"));
                }
                return Ok(KernelSel::DequantQ8);
            }
            if s.desc.ty != t.desc.ty {
                let kind = |ty| match ty {
                    TensorType::F32 => Some(0), TensorType::F16 => Some(1),
                    TensorType::BF16 => Some(2), _ => None,
                };
                if let (Some(src_type), Some(dst_type)) = (kind(s.desc.ty), kind(t.desc.ty)) {
                    if s.is_contiguous() && t.is_contiguous() && s.nelements() == t.nelements() {
                        return Ok(KernelSel::CastContiguous { src_type, dst_type });
                    }
                }
                return Err(unsupported_node(t, "strided or unsupported type-converting copy"));
            }
            match t.desc.ty {
                TensorType::F32 | TensorType::F16 | TensorType::BF16 => KernelSel::CopyStrided,
                other => return Err(unsupported_node(t, &format!("copy of {}", other.name()))),
            }
        }
        Op::Concat => {
            if t.desc.ty != TensorType::F32 {
                return Err(unsupported_node(t, "non-f32 concat"));
            }
            KernelSel::Concat
        }
        Op::GetRows => {
            let s = src(0)?;
            let rows = src(1)?;
            if rows.desc.ty != TensorType::I32 {
                return Err(unsupported_node(t, "non-i32 row indices"));
            }
            match s.desc.ty {
                TensorType::F32 => {
                    if s.ne[2] > 1
                        || s.ne[3] > 1
                        || rows.ne[1] > 1
                        || rows.ne[2] > 1
                        || !rows.is_contiguous()
                        || !t.is_contiguous()
                    {
                        if s.nb[0] != 4
                            || t.nb[0] != 4
                            || t.desc.ty != TensorType::F32
                            || rows.ne[3] != 1
                            || [
                                s.nb[1], s.nb[2], s.nb[3], rows.nb[0], rows.nb[1], rows.nb[2],
                                t.nb[1], t.nb[2], t.nb[3],
                            ]
                            .iter()
                            .any(|&b| b % 4 != 0)
                        {
                            return Err(unsupported_node(t, "strided 4D f32 get_rows layout"));
                        }
                        KernelSel::GetRowsF32_4d
                    } else {
                        KernelSel::GetRowsF32
                    }
                }
                TensorType::F16 | TensorType::BF16 => {
                    if s.nb[0] != 2 || s.ne[2] != 1 || s.ne[3] != 1
                        || !rows.is_contiguous() || !t.is_contiguous() || t.desc.ty != TensorType::F32
                    {
                        return Err(unsupported_node(t, "16-bit get_rows requires a 2D source with contiguous rows"));
                    }
                    KernelSel::GetRows16 { bf16: s.desc.ty == TensorType::BF16 }
                }
                TensorType::F8E4M3 => {
                    if s.nb[0] != 1
                        || s.ne[2] != 1
                        || s.ne[3] != 1
                        || s.nb[1] != s.ne[0] as usize
                        || !rows.is_contiguous()
                        || !t.is_contiguous()
                        || t.desc.ty != TensorType::F32
                    {
                        return Err(unsupported_node(t, "f8_e4m3 get_rows requires a contiguous 2D source"));
                    }
                    KernelSel::GetRowsF8E4M3
                }
                ty => match quant_kind(ty) {
                    Some(kind) => KernelSel::GetRowsQuant(kind),
                    None => {
                        return Err(unsupported_node(
                            t,
                            &format!("get_rows from {}", ty.name()),
                        ))
                    }
                },
            }
        }
        Op::SetRows => {
            let s = src(0)?;
            let rows = src(1)?;
            if rows.desc.ty != TensorType::I32 {
                return Err(unsupported_node(t, "non-i32 row indices"));
            }
            if s.desc.ty != TensorType::F32 {
                return Err(unsupported_node(t, "non-f32 source rows"));
            }
            if t.ne[2] != 1 || t.ne[3] != 1 {
                return Err(unsupported_node(t, "batched set_rows"));
            }
            match t.desc.ty {
                TensorType::F16 => KernelSel::SetRows { f16: true },
                TensorType::F32 => KernelSel::SetRows { f16: false },
                TensorType::Q8_0 if s.ne[0] % 32 == 0 => KernelSel::SetRowsQ8,
                TensorType::F8E4M3 => {
                    let width = s.ne[0] as usize;
                    let headers = t.nb[1].saturating_sub(width);
                    let heads = headers / 4;
                    let (root, offset) = resolve_root(tensors, t.id)?;
                    if heads == 0 || headers % 4 != 0 || width == 0 || width % (4 * heads) != 0
                        || s.nb[0] != 4 || s.nb[1] % 4 != 0 || rows.nb[0] != 4
                        || offset != 0 || tensors[root].nbytes() / t.nb[1] < t.ne[1] as usize
                    {
                        return Err(unsupported_node(t, "invalid scaled FP8 row layout"));
                    }
                    KernelSel::SetRowsFp8 { d: width / heads, heads }
                }
                other => {
                    return Err(unsupported_node(
                        t,
                        &format!("set_rows into {}", other.name()),
                    ))
                }
            }
        }
        Op::SoftMax => {
            if t.op_param_f32(1) != 0.0 {
                return Err(unsupported_node(t, "ALiBi max_bias"));
            }
            if let Some(mask_id) = t.src[1] {
                let mask = tensors
                    .get(mask_id)
                    .ok_or_else(|| unsupported_node(t, "missing mask"))?;
                if mask.desc.ty != TensorType::F32 {
                    return Err(unsupported_node(t, "non-f32 softmax mask"));
                }
            }
            KernelSel::SoftMaxMasked
        }
        Op::FlashAttnExt => {
            let q = src(0)?;
            let k = src(1)?;
            let v = src(2)?;
            if t.src[4].is_some() {
                return Err(unsupported_node(t, "flash attention sinks"));
            }
            if t.op_param_f32(1) != 0.0 || t.op_param_f32(2) != 0.0 {
                return Err(unsupported_node(t, "flash max_bias/softcap"));
            }
            if q.desc.ty != TensorType::F32 {
                return Err(unsupported_node(t, "non-f32 flash Q"));
            }
            if q.ne[2] % k.ne[2] != 0 {
                return Err(unsupported_node(t, "non-integer GQA ratio"));
            }
            // The maskless all-f32 shape (BS-RoFormer axial attention) is a
            // different kernel family: no KV cache, a real batch axis, and
            // f32 K/V because the parity gate is measured in f32. Route it
            // before the decode-shaped selection below, which assumes the
            // opposite of every one of those.
            if t.src[3].is_none() {
                if k.desc.ty != TensorType::F32 || v.desc.ty != TensorType::F32 {
                    return Err(unsupported_node(t, "maskless flash attention needs f32 K/V"));
                }
                if v.ne[0] != q.ne[0] {
                    return Err(unsupported_node(t, "maskless flash attention needs Dv == D"));
                }
                if !attn_head_dim_supported(q.ne[0]) {
                    return Err(unsupported_node(
                        t,
                        &format!("maskless flash attention head dim {}", q.ne[0]),
                    ));
                }
                if k.ne[1] != v.ne[1] {
                    return Err(unsupported_node(t, "flash K/V disagree on key count"));
                }
                if k.ne[3] != q.ne[3] || v.ne[3] != q.ne[3] {
                    return Err(unsupported_node(t, "flash q/k/v disagree on batch"));
                }
                if !t.is_contiguous() {
                    return Err(unsupported_node(t, "strided flash attention output"));
                }
                // dim-0 must be the contiguous f32 axis for every operand.
                for (name, operand) in [("q", q), ("k", k), ("v", v)] {
                    if operand.nb[0] != 4 {
                        return Err(unsupported_node(
                            t,
                            &format!("flash {name} has a strided head dimension"),
                        ));
                    }
                }
                return Ok(KernelSel::RoformerAttn);
            }
            if k.desc.ty == TensorType::F8E4M3 && v.desc.ty == TensorType::F8E4M3 {
                let mask = src(3)?;
                if q.ne[3] != 1 || q.ne[0] != k.ne[0] || k.ne[1..] != v.ne[1..]
                    || k.ne[3] != 1 || q.nb[0] != 4 || !t.is_contiguous()
                    || !matches!(mask.desc.ty, TensorType::F16 | TensorType::F32)
                    || mask.ne[0] < k.ne[1] || mask.ne[1] < q.ne[1]
                    || t.nelements() != q.ne[1] * q.ne[2] * v.ne[0]
                {
                    return Err(unsupported_node(t, "invalid scaled FP8 attention shape"));
                }
                for cache in [k, v] {
                    let (root, offset) = resolve_root(tensors, cache.id)?;
                    if cache.ne[0] % 4 != 0 || cache.nb[0] != 1
                        || cache.nb[2] != cache.ne[0] as usize + 4
                        || cache.nb[1] < cache.nb[2] * cache.ne[2] as usize
                        || offset.checked_add(cache.nbytes()).and_then(|n| n.checked_add(4))
                            .is_none_or(|end| end > tensors[root].nbytes())
                    {
                        return Err(unsupported_node(t, "FP8 attention requires scaled KV heads"));
                    }
                }
                return Ok(KernelSel::FlashFp8);
            }
            // A q8_0 cache is attended in place: every kernel below reads
            // the blocks and works on the f16 values a q8_0 -> f16 copy
            // would hold, with the f16 kernel's own arithmetic.
            let kv_q8 = match (k.desc.ty, v.desc.ty) {
                (TensorType::F16, TensorType::F16) => false,
                (TensorType::Q8_0, TensorType::Q8_0) => true,
                _ => return Err(unsupported_node(t, "flash K/V must use matching f16, q8_0 or scaled E4M3")),
            };
            let q8_block = ggml_type_size_for_type(TensorType::Q8_0);
            if kv_q8 && (k.nb[0] != q8_block || v.nb[0] != q8_block) {
                return Err(unsupported_node(t, "q8_0 flash K/V split inside a head row"));
            }
            if q.ne[3] != 1 {
                return Err(unsupported_node(t, "multi-stream flash attention"));
            }
            // llama.cpp fattn.cu get_best_fattn_kernel + switch_ncols*:
            // D=256 Turing+: MMA_F16; GQA>4 + n_tokens>4 -> ncols1=8,ncols2=8.
            // Ada+ n_q==1 F16 K/V, not (GQA>4 && KV>=8192) -> VEC cols=1
            // (fattn.cu:402-404, fattn-vec.cuh:543-547).
            // K.ne[1] must be the live padded n_kv (llama-kv-cache.cpp:1121),
            // not the 8192 allocation, or this falls through to FlashDecode.
            let gqa = q.ne[2] / k.ne[2];
            // The tile loaders copy K/V rows in 16-byte granules; a q8_0
            // row of D=128 (4 blocks, 136 bytes) only keeps 8.
            let kv_row = ggml_row_size_for_type(k.desc.ty, k.ne[0])
                .map_err(|why| unsupported_node(t, &why))?;
            let kv_granule = if kv_q8 && kv_row % 16 != 0 { 8 } else { 16 };
            let aligned = k.ne[1] % 256 == 0
                && q.nb[1] % 16 == 0
                && q.nb[2] % 16 == 0
                && k.nb[1] % kv_granule == 0
                && k.nb[2] % kv_granule == 0
                && v.nb[1] % kv_granule == 0
                && v.nb[2] % kv_granule == 0;
            if matches!(q.ne[0], 128 | 256) && v.ne[0] == q.ne[0] && aligned {
                if q.ne[1] == 1
                    && q.ne[3] == 1
                    && !(gqa > 4 && k.ne[1] >= 8192)
                {
                    KernelSel::FlashVec
                } else if gqa % 2 == 0 {
                    // llama.cpp fattn.cu get_best_fattn_kernel: for D=256 on
                    // Turing+ everything that is not the n_q==1 VEC case goes
                    // to MMA_F16. The old `q.ne[1] >= 20` threshold sent two
                    // very common shapes to the generic FlashDecode instead:
                    // any 2..19-token batch (speculative verify, small
                    // prefill chunks) and — because VEC is skipped once
                    // GQA>4 and KV>=8192 — ordinary single-token decode past
                    // 8k context. FlashDecode is ~10x slower per layer here,
                    // which is exactly the long-context decode cliff.
                    //
                    // `gqa > 4` was the second half of that same mistake. It
                    // was not a claim about the kernel family but about the
                    // one tile shape the launcher had compiled — 8 query
                    // heads per KV head — which a 4-to-1 model cannot use.
                    // The launcher now also carries the 16x4 tile, so a ratio
                    // of exactly 4 gets MMA too. That is the whole of the
                    // Chandra 2 / Qwen3.5-9B prefill: 16 heads over 4 KV
                    // heads, 84% of it in the generic kernel at ~1.1 TFLOPS.
                    //
                    // And the 32x2 tile serves every remaining EVEN ratio —
                    // `gqa % 4 == 0` here was the widening for 16/4 that
                    // narrowed the gate away from Qwen3.8-27B (24 heads over
                    // 4, ratio 6): its every prefill chunk and long-context
                    // decode step fell to FlashDecode, measured 11-20x
                    // slower past 8k tokens with word-identical output.
                    //
                    // A q8_0 cache expands its tiles in shared memory behind
                    // the cp.async pipeline, which every device the PTX driver
                    // accepts (sm_80 and up) has.
                    KernelSel::FlashMma
                } else {
                    KernelSel::FlashDecode
                }
            } else {
                KernelSel::FlashDecode
            }
        }
        Op::Norm => {
            let s0 = src(0)?;
            if s0.desc.ty != TensorType::F32 || t.desc.ty != TensorType::F32 {
                return Err(unsupported_node(t, "non-f32 layer norm"));
            }
            KernelSel::LayerNorm
        }
        Op::Upscale => {
            let s0 = src(0)?;
            if s0.desc.ty != TensorType::F32 || t.desc.ty != TensorType::F32 {
                return Err(unsupported_node(t, "non-f32 upscale"));
            }
            // The kernels write packed rows and address both sides in floats.
            if t.nb[0] != 4 || s0.nb.iter().chain(&t.nb).any(|nb| nb % 4 != 0) {
                return Err(unsupported_node(t, "upscale into strided rows or with unaligned strides"));
            }
            let mode_flags = t.op_param_i32(0);
            let known = 0xFF | crate::core::GGML_SCALE_FLAG_ALIGN_CORNERS | crate::core::GGML_SCALE_FLAG_ANTIALIAS;
            if mode_flags & !known != 0 {
                return Err(unsupported_node(t, &format!("upscale flags {mode_flags:#x}")));
            }
            match mode_flags & 0xFF {
                m if m == crate::core::ScaleMode::Nearest as i32 => KernelSel::UpscaleNearest,
                m if m == crate::core::ScaleMode::Bilinear as i32 => KernelSel::UpscaleBilinear {
                    aa: (mode_flags & crate::core::GGML_SCALE_FLAG_ANTIALIAS) != 0,
                },
                m => return Err(unsupported_node(t, &format!("upscale mode {m}"))),
            }
        }
        Op::RmsNorm => KernelSel::Norm { l2: false },
        Op::L2Norm => KernelSel::Norm { l2: true },
        Op::Rope => {
            // Official ggml_cuda_should_fuse_rope_set_rows (ggml-cuda.cu:3157)
            // only accepts NORMAL/NEOX. Qwen3.5 is IMROPE, so they also emit
            // rope_multi then SET_ROWS. Do not invent an IMROPE+SET_ROWS fuse.
            let mode = t.op_param_i32(2);
            if t.src[2].is_some() {
                return Err(unsupported_node(t, "rope freq_factors"));
            }
            if t.desc.ty != TensorType::F32 {
                return Err(unsupported_node(t, "non-f32 rope"));
            }
            if mode == GGML_ROPE_TYPE_NORMAL {
                // `rope_multi` rotates `(x[ic], x[ic + n_dims/2])`; NORMAL
                // rotates `(x[2i], x[2i+1])`. They are not the same kernel
                // with a flag, and mixing them up is silent, not fatal.
                if t.op_param_f32(7) != 0.0 {
                    return Err(unsupported_node(t, "NORMAL rope with yarn ext_factor"));
                }
                if t.op_param_f32(8) != 1.0 {
                    return Err(unsupported_node(t, "NORMAL rope with attn_factor != 1"));
                }
                if t.ne[0] % 2 != 0 {
                    return Err(unsupported_node(t, "NORMAL rope with an odd ne0"));
                }
                return Ok(KernelSel::RopeNormal);
            }
            // VISION carries the MROPE bit but is a different kernel; it must
            // be tested BEFORE the mrope check or it silently runs mrope math.
            if mode == GGML_ROPE_TYPE_VISION {
                return Ok(KernelSel::RopeVision);
            }
            if mode == GGML_ROPE_TYPE_NEOX {
                let n_dims = t.op_param_i32(1);
                let positions = src(1)?;
                if n_dims <= 0 || n_dims % 2 != 0 || t.ne[0] % 2 != 0 || i64::from(n_dims) > t.ne[0]
                    || src(0)?.nb[0] != 4 || t.nb[0] != 4
                    || positions.desc.ty != TensorType::I32 || !positions.is_contiguous()
                    || positions.nelements() < t.ne[2]
                {
                    return Err(unsupported_node(t, "NEOX rope dimensions/positions"));
                }
            }
            if mode != GGML_ROPE_TYPE_NEOX && mode != GGML_ROPE_TYPE_IMROPE && (mode & GGML_ROPE_TYPE_MROPE) == 0 {
                return Err(unsupported_node(t, &format!("rope mode {mode}")));
            }
            KernelSel::RopeMulti
        }
        Op::Unary => {
            let op = t.op_param_i32(0);
            if !(0..=16).contains(&op) {
                return Err(unsupported_node(t, &format!("unary op {op}")));
            }
            let s = src(0)?;
            if !s.is_contiguous() || !t.is_contiguous() {
                return Err(unsupported_node(t, "strided unary"));
            }
            KernelSel::Unary(op)
        }
        // Standalone elementwise ops, run on the unary kernel (llm_ops codes).
        Op::Sin | Op::Cos | Op::Sqr => {
            let s = src(0)?;
            if s.desc.ty != TensorType::F32 || t.desc.ty != TensorType::F32 {
                return Err(unsupported_node(t, "non-f32 elementwise op"));
            }
            if !s.is_contiguous() || !t.is_contiguous() {
                return Err(unsupported_node(t, "strided elementwise op"));
            }
            KernelSel::Unary(match t.op {
                Op::Sin => UNARY_SIN,
                Op::Cos => UNARY_COS,
                _ => UNARY_SQR,
            })
        }
        Op::Im2col => {
            let input = src(1)?;
            let is_2d = t.op_param_i32(6);
            if !matches!(is_2d, 0 | 1) {
                return Err(unsupported_node(t, &format!("im2col is_2d flag {is_2d}")));
            }
            if is_2d == 1 {
                if input.desc.ty != TensorType::F32 || !matches!(t.desc.ty, TensorType::F32 | TensorType::F16) {
                    return Err(unsupported_node(t, "2D im2col needs f32 input and f32 or f16 output"));
                }
                // As on Metal, planes may be strided but rows are packed.
                let packed_rows = input.nb[0] == 4 && input.nb[1] as i64 == 4 * input.ne[0];
                if !packed_rows || input.nb[2] % 4 != 0 || input.nb[3] % 4 != 0 || !t.is_contiguous() {
                    return Err(unsupported_node(t, "2D im2col with strided rows"));
                }
                // The output is [IC * KH * KW, OW, OH, N].
                let kernel = src(0)?;
                let cols = input.ne[2].checked_mul(kernel.ne[1]).and_then(|n| n.checked_mul(kernel.ne[0]));
                if kernel.ne[2] != input.ne[2]
                    || cols != Some(t.ne[0])
                    || t.ne[3] != input.ne[3]
                    || t.ne[1] < 0
                    || t.ne[2] < 0
                {
                    return Err(unsupported_node(t, "2D im2col shape"));
                }
                return Ok(KernelSel::Im2col2d);
            }
            if input.desc.ty != TensorType::F32 || t.desc.ty != TensorType::F32 {
                return Err(unsupported_node(t, "im2col needs f32 input and output"));
            }
            if !input.is_contiguous() || !t.is_contiguous() || input.ne[3] != 1 {
                return Err(unsupported_node(t, "strided or 4D im2col"));
            }
            KernelSel::Im2col1d
        }
        Op::Glu => {
            if t.src[1].is_none() {
                return Err(unsupported_node(t, "fused-split glu"));
            }
            let op = t.op_param_i32(0);
            let s0 = src(0)?;
            let s1 = src(1)?;
            if s0.desc.ty != TensorType::F32
                || s1.desc.ty != TensorType::F32
                || t.desc.ty != TensorType::F32
            {
                return Err(unsupported_node(t, "non-f32 glu"));
            }
            if s0.is_contiguous() && s1.is_contiguous() && t.is_contiguous() {
                KernelSel::Glu(op)
            } else if matches!(op, 0 | 1 | 2 | 4 | 5)
                && s0.ne == t.ne
                && s1.ne == t.ne
                && s0.nb.iter().chain(s1.nb.iter()).chain(t.nb.iter()).all(|&b| b % 4 == 0)
            {
                KernelSel::GluStrided(op)
            } else {
                return Err(unsupported_node(t, "strided glu"));
            }
        }
        Op::SumRows => {
            let s = src(0)?;
            if s.desc.ty != TensorType::F32 || t.desc.ty != TensorType::F32 || t.ne[0] != 1 {
                return Err(unsupported_node(t, "sum_rows requires f32 input/output with ne0=1"));
            }
            if s.ne[1..] != t.ne[1..]
                || s.nb.iter().chain(t.nb[1..].iter()).any(|&b| b % 4 != 0)
            {
                return Err(unsupported_node(t, "sum_rows shape or stride mismatch"));
            }
            KernelSel::SumRows
        }
        Op::Clamp => {
            let s = src(0)?;
            if s.desc.ty != TensorType::F32 || t.desc.ty != TensorType::F32 || s.ne != t.ne {
                return Err(unsupported_node(t, "clamp requires matching f32 tensors"));
            }
            if s.nb.iter().chain(t.nb.iter()).any(|&b| b % 4 != 0) {
                return Err(unsupported_node(t, "clamp unaligned strides"));
            }
            KernelSel::Clamp
        }
        Op::Scale => {
            let s = src(0)?;
            if s.desc.ty != TensorType::F32 || t.desc.ty != TensorType::F32 || s.ne != t.ne {
                return Err(unsupported_node(t, "scale requires matching f32 tensors"));
            }
            if t.op_param_f32(2) != 0.0 {
                return Err(unsupported_node(t, "scale with non-zero bias"));
            }
            if s.nb.iter().chain(t.nb.iter()).any(|&b| b % 4 != 0) {
                return Err(unsupported_node(t, "scale unaligned strides"));
            }
            KernelSel::Scale
        }
        Op::Repeat => {
            let s = src(0)?;
            if s.desc.ty != TensorType::F32 || t.desc.ty != TensorType::F32 {
                return Err(unsupported_node(t, "repeat requires f32 tensors"));
            }
            if (0..4).any(|d| s.ne[d] <= 0 || t.ne[d] < 0 || t.ne[d] % s.ne[d] != 0)
                || s.nb.iter().chain(t.nb.iter()).any(|&b| b % 4 != 0)
            {
                return Err(unsupported_node(t, "repeat shape or stride mismatch"));
            }
            KernelSel::Repeat
        }
        Op::Argsort => {
            let s = src(0)?;
            if s.desc.ty != TensorType::F32 || t.desc.ty != TensorType::I32 || s.ne != t.ne {
                return Err(unsupported_node(t, "argsort requires f32 -> i32 with matching shape"));
            }
            if s.ne[0] <= 0 || s.ne[0] as usize > ARGSORT_MAX_NE0 {
                return Err(unsupported_node(t, "argsort ne0 exceeds ARGSORT_MAX_NE0"));
            }
            if s.nb[0] != 4
                || t.nb[0] != 4
                || s.nb[1..].iter().chain(t.nb[1..].iter()).any(|&b| b % 4 != 0)
            {
                return Err(unsupported_node(t, "argsort unaligned strides"));
            }
            let order = t.op_param_i32(0);
            let desc = if order == SortOrder::Asc as i32 {
                false
            } else if order == SortOrder::Desc as i32 {
                true
            } else {
                return Err(unsupported_node(t, &format!("unknown argsort order {order}")));
            };
            KernelSel::Argsort { desc }
        }
        Op::TopK => {
            let s = src(0)?;
            if s.desc.ty != TensorType::F32 || t.desc.ty != TensorType::I32 {
                return Err(unsupported_node(t, "top_k requires f32 -> i32"));
            }
            if t.ne[0] <= 0
                || t.ne[0] > s.ne[0]
                || t.ne[0] as usize > MOE_MAX_TOP_K
                || t.ne[1..] != s.ne[1..]
            {
                return Err(unsupported_node(t, "top_k shape out of supported range"));
            }
            if s.nb[0] != 4
                || t.nb[0] != 4
                || s.nb[1..].iter().chain(t.nb[1..].iter()).any(|&b| b % 4 != 0)
            {
                return Err(unsupported_node(t, "top_k unaligned strides"));
            }
            KernelSel::TopK
        }
        Op::MulMatId => {
            let a = src(0)?;
            let b = src(1)?;
            let ids = src(2)?;
            let kind = moe_weight_kind(a.desc.ty).ok_or_else(|| {
                unsupported_node(t, &format!("mul_mat_id with {} weights", a.desc.ty.name()))
            })?;
            if b.desc.ty != TensorType::F32
                || ids.desc.ty != TensorType::I32
                || t.desc.ty != TensorType::F32
            {
                return Err(unsupported_node(t, "mul_mat_id requires f32 activations/dst and i32 ids"));
            }
            if a.ne[3] != 1 || b.ne[3] != 1 || ids.ne[2] != 1 || ids.ne[3] != 1 || t.ne[3] != 1 {
                return Err(unsupported_node(t, "4D mul_mat_id"));
            }
            let (blk_bytes, blk_elems, unit) = kind.layout();
            let k = a.ne[0];
            let n = a.ne[1];
            let n_experts = a.ne[2];
            let ne11 = b.ne[1];
            let m = b.ne[2];
            let top_k = ids.ne[0];
            if k <= 0
                || n <= 0
                || n_experts <= 0
                || ne11 <= 0
                || m <= 0
                || top_k <= 0
                || b.ne[0] != k
                || ids.ne[1] != m
                || t.ne[0] != n
                || t.ne[1] != top_k
                || t.ne[2] != m
                || top_k % ne11 != 0
            {
                return Err(unsupported_node(t, "mul_mat_id shape mismatch"));
            }
            if (k as usize) % blk_elems != 0
                || a.nb[1] < (k as usize / blk_elems) * blk_bytes
                || a.nb[1] % unit != 0
                || a.nb[2] % unit != 0
                || b.nb[0] != 4
                || b.nb[1] % 4 != 0
                || b.nb[2] % 4 != 0
                || ids.nb[0] != 4
                || ids.nb[1] % 4 != 0
                || t.nb[0] != 4
                || t.nb[1] % 4 != 0
                || t.nb[2] % 4 != 0
            {
                return Err(unsupported_node(t, "mul_mat_id layout/alignment"));
            }
            KernelSel::MulMatId { kind }
        }
        Op::Add | Op::Sub | Op::Mul | Op::Div => {
            let s0 = src(0)?;
            let s1 = src(1)?;
            if t.desc.ty != TensorType::F32
                || s0.desc.ty != TensorType::F32
                || s1.desc.ty != TensorType::F32
            {
                return Err(unsupported_node(t, "non-f32 binary op"));
            }
            KernelSel::Binary(match t.op {
                Op::Add => BIN_ADD,
                Op::Sub => BIN_SUB,
                Op::Mul => BIN_MUL,
                _ => BIN_DIV,
            })
        }
        Op::MulMat => {
            let a = src(0)?;
            let b = src(1)?;
            if b.desc.ty != TensorType::F32 {
                return Err(unsupported_node(t, "non-f32 activations"));
            }
            let m_total = (b.ne[1] * b.ne[2] * b.ne[3]) as usize;
            match a.desc.ty {
                TensorType::F8E4M3 => {
                    if a.ne[2] != 1
                        || a.ne[3] != 1
                        || b.ne[2] != 1
                        || b.ne[3] != 1
                        || a.ne[0] != b.ne[0]
                        || a.nb[0] != 1
                        || b.nb[0] != 4
                        || t.nb[0] != 4
                        || t.desc.ty != TensorType::F32
                    {
                        return Err(unsupported_node(t, "f8_e4m3 matmul requires 2D tensors"));
                    }
                    if m_total <= MMV_MAX_COLUMNS {
                        KernelSel::MmvF8E4M3
                    } else if a.is_contiguous() && b.is_contiguous() && t.is_contiguous() {
                        KernelSel::GemmF8E4M3
                    } else {
                        return Err(unsupported_node(t, "strided f8_e4m3 prefill matmul"));
                    }
                }
                TensorType::BF16 => {
                    if a.ne[2] != 1 || a.ne[3] != 1 || !a.is_contiguous()
                        || !b.is_contiguous() || !t.is_contiguous()
                        || a.ne[0] != b.ne[0] || t.desc.ty != TensorType::F32
                    {
                        return Err(unsupported_node(t, "BF16 matmul requires a contiguous 2D weight"));
                    }
                    KernelSel::GemmBf16
                }
                TensorType::F16 => {
                    // An f16 weight against a wide activation is a plain GEMM
                    // and belongs on cuBLAS' tensor cores. The fallback below
                    // is a dot-product-per-output-element kernel: one warp per
                    // (row, column) re-reading both operands with no reuse
                    // beyond L2, which measured 3.1 TFLOPS on a 24 GB card — 62% of
                    // the whole Qwen3-VL vision encode. Casting the
                    // activations to f16 (the weight already is) and handing
                    // the pair to cublasGemmEx is the same arithmetic the
                    // quantized path above already runs in bf16.
                    //
                    // The narrow case stays on the fallback: below a few
                    // columns the cast plus a GEMM launch costs more than the
                    // dot-product kernel, which is fine at that width.
                    let a_2d = a.ne[2] == 1 && a.ne[3] == 1;
                    if options.use_f16_gemm
                        && a_2d
                        && m_total >= GEMM_F16_MIN_COLUMNS
                        && a.is_contiguous()
                        && b.is_contiguous()
                        && t.is_contiguous()
                    {
                        KernelSel::GemmF16
                    } else {
                        KernelSel::MulMatBatched { a_f16: true }
                    }
                }
                TensorType::F32 => {
                    let a_2d = a.ne[2] == 1 && a.ne[3] == 1;
                    let b_2d = b.ne[2] == 1 && b.ne[3] == 1;
                    if a_2d && b_2d {
                        if m_total <= MMV_MAX_COLUMNS {
                            KernelSel::MmvF32
                        } else {
                            KernelSel::GemmF32
                        }
                    } else if a_2d
                        && a.is_contiguous()
                        && b.is_contiguous()
                        && t.is_contiguous()
                    {
                        // One 2D weight against a contiguous batched
                        // activation: the batch axes are just more columns,
                        // so this is a single GEMM rather than N_batch
                        // launches of the per-output-row fallback kernel
                        // (which re-reads the activations once per output
                        // row and is bandwidth-bound by two orders).
                        KernelSel::GemmF32
                    } else {
                        KernelSel::MulMatBatched { a_f16: false }
                    }
                }
                ty => {
                    let kind = quant_kind(ty).ok_or_else(|| {
                        unsupported_node(t, &format!("matmul with {} weights", ty.name()))
                    })?;
                    if a.ne[2] != 1 || a.ne[3] != 1 || b.ne[2] != 1 || b.ne[3] != 1 {
                        return Err(unsupported_node(t, "batched quantized matmul"));
                    }
                    if a.ne[0] % 256 != 0 {
                        return Err(unsupported_node(t, "K not a multiple of the superblock"));
                    }
                    if m_total <= MMV_MAX_COLUMNS {
                        KernelSel::MmvQuant(kind)
                    } else {
                        KernelSel::GemmQuant(kind)
                    }
                }
            }
        }
        Op::SsmConv => KernelSel::SsmConv,
        Op::GatedDeltaNet => {
            let g = src(3)?;
            let beta = src(4)?;
            let v = src(2)?;
            let sv = v.ne[0];
            let g_n = g.ne.iter().product::<i64>();
            let b_n = beta.ne.iter().product::<i64>();
            if g_n != b_n && g_n != b_n * sv {
                return Err(unsupported_node(t, "unrecognized gate layout"));
            }
            KernelSel::GatedDeltaNet
        }
        other => {
            return Err(unsupported_node(
                t,
                &format!("op {other:?} has no CUDA kernel"),
            ))
        }
    })
}

const GLU_SWIGLU: i32 = 2;

// `dst` is the fused GLU output; the multi-column kernel indexes it as
// `dst[col*n + row]`, so both it and the activations must be contiguous.
fn mmvq_q81_shape_ok(t: &Tensor, act: &Tensor, dst: &Tensor, kind: i32) -> bool {
    let k = t.ne[0];
    let n = t.ne[1];
    let m = act.ne[1] * act.ne[2] * act.ne[3];
    m >= 1
        && m <= MMV_MAX_COLUMNS as i64
        && (m == 1 || (act.nb[1] == 4 * k as usize && dst.nb[1] == 4 * n as usize))
        && k % 256 == 0
        && t.ne[2] == 1
        && t.ne[3] == 1
        && act.ne[2] == 1
        && act.ne[3] == 1
        && act.nb[0] == 4
        && mmvq_q81_kind_ok(kind)
}

/// Whether a node leaves the quantized activations in `scratch_acts` good for
/// the next `mul_mat_vec_q` over the same source. Only those matmuls do: any
/// other node may write the scratch (a dequant slab, an MMQ tile) or the source
/// address itself, and a stale hit reads as a model that talks nonsense. A
/// file that keeps to one weight type never showed it; Qwen3.5 9B's mix of
/// Q4_K, Q5_K, Q6_K, Q8_0 and IQ4_XS did.
fn keeps_quantized_activations(kernel: KernelSel) -> bool {
    match kernel {
        KernelSel::Skip | KernelSel::MmvqFusedSwiglu { .. } => true,
        KernelSel::MmvQuant(kind) => mmvq_q81_kind_ok(kind),
        _ => false,
    }
}

/// Kinds the official `mul_mat_vec_q` route is *verified* for. The table lives
/// on the CUDA side (`llm_ops::quant_kind_routes`) next to the kernels it describes,
/// so enabling a route is a one-line change in one file. Q8_0 is absent here
/// because its decode runs the hand-written `mmv_quant` kernel instead.
fn mmvq_q81_kind_ok(kind: i32) -> bool {
    unsafe { quant_kind_routes(kind) & ROUTE_MMVQ != 0 }
}

/// Same for the J=128 MMQ prefill tiles.
fn mmq_kind_ok(kind: i32) -> bool {
    unsafe { quant_kind_routes(kind) & ROUTE_MMQ != 0 }
}

/// The nodes that name each tensor as a source, built once per plan: the
/// fusion passes ask "does anything else read this" once per candidate, and a
/// walk over the graph each time made them quadratic in its size.
struct Readers(HashMap<TensorId, Vec<TensorId>>);

impl Readers {
    fn new(tensors: &[Tensor], graph_nodes: &[TensorId]) -> Self {
        let mut readers: HashMap<TensorId, Vec<TensorId>> = HashMap::new();
        for &node_id in graph_nodes {
            if let Some(t) = tensors.get(node_id) {
                for &src in t.src.iter().flatten() {
                    readers.entry(src).or_default().push(node_id);
                }
            }
        }
        Self(readers)
    }

    /// Whether a node other than `except` takes `id` as a source.
    fn used_elsewhere(&self, id: TensorId, except: TensorId) -> bool {
        self.0.get(&id).is_some_and(|nodes| nodes.iter().any(|&node| node != except))
    }
}

// ggml-cuda.cu:3678 skips VIEW/RESHAPE/TRANSPOSE/PERMUTE/NONE before fusion.
// Official qwen35 FFN is adjacent MUL_MAT+MUL_MAT+GLU; our expand inserts
// those noops between compute nodes. Walk past Skip only — never past a
// launched kernel. ggml_can_fuse (ggml-impl.h:693) still requires the
// compute ops themselves to be the next launched nodes.
fn next_compute(nodes: &[PlannedNode], from: usize) -> Option<usize> {
    (from + 1..nodes.len()).find(|&i| !matches!(nodes[i].kernel, KernelSel::Skip))
}

// llama.cpp ggml_cuda_should_fuse_mul_mat_vec_q: MUL_MAT + MUL_MAT + GLU
// with shared activations, same weight type/shape, SiLU/SwiGLU, M=1.
// Evaluate: ggml-cuda.cu:3887-3921.
fn fuse_mmvq_swiglu(tensors: &[Tensor], readers: &Readers, nodes: &mut [PlannedNode]) -> usize {
    let mut fused = 0usize;
    let mut i = 0;
    while i < nodes.len() {
        let KernelSel::MmvQuant(kind0) = nodes[i].kernel else {
            i += 1;
            continue;
        };
        let Some(j) = next_compute(nodes, i) else {
            break;
        };
        let Some(k) = next_compute(nodes, j) else {
            break;
        };
        let (kind1, glu_op) = match (nodes[j].kernel, nodes[k].kernel) {
            (KernelSel::MmvQuant(kind1), KernelSel::Glu(op)) => (kind1, op),
            _ => {
                i += 1;
                continue;
            }
        };
        if kind0 != kind1 || glu_op != GLU_SWIGLU {
            i += 1;
            continue;
        }
        let a_id = nodes[i].node_id;
        let b_id = nodes[j].node_id;
        let glu_id = nodes[k].node_id;
        let glu = &tensors[glu_id];
        if glu.op_param_i32(1) != 0 {
            i += 1;
            continue;
        }
        let (gate_id, up_id) = match (glu.src[0], glu.src[1]) {
            (Some(g), Some(u)) if g == a_id && u == b_id => (a_id, b_id),
            (Some(g), Some(u)) if g == b_id && u == a_id => (b_id, a_id),
            _ => {
                i += 1;
                continue;
            }
        };
        let gate = &tensors[gate_id];
        let up = &tensors[up_id];
        let (Some(gate_w), Some(gate_act)) = (gate.src[0], gate.src[1]) else {
            i += 1;
            continue;
        };
        let (Some(up_w), Some(up_act)) = (up.src[0], up.src[1]) else {
            i += 1;
            continue;
        };
        if gate_act != up_act {
            i += 1;
            continue;
        }
        let gate_w_t = &tensors[gate_w];
        let up_w_t = &tensors[up_w];
        let act = &tensors[up_act];
        if gate_w_t.ne != up_w_t.ne
            || gate_w_t.nb != up_w_t.nb
            || !mmvq_q81_shape_ok(up_w_t, act, glu, kind0)
        {
            i += 1;
            continue;
        }
        if readers.used_elsewhere(gate_id, glu_id)
            || readers.used_elsewhere(up_id, glu_id)
        {
            i += 1;
            continue;
        }
        nodes[i].kernel = KernelSel::Skip;
        nodes[j].kernel = KernelSel::Skip;
        nodes[k].kernel = KernelSel::MmvqFusedSwiglu { kind: kind0 };
        fused += 1;
        i = k + 1;
    }
    fused
}

const UNARY_SIGMOID: i32 = 7;
const UNARY_SILU: i32 = 10;
const UNARY_SOFTPLUS: i32 = 15;

// llama.cpp ggml-cuda.cu:3371-3410 / 3994-4004: RMS_NORM + MUL (+ ADD).
// Intermediate nodes must have a single use (ggml_can_fuse_ext n_uses==1).
fn fuse_rms_norm_mul(tensors: &[Tensor], readers: &Readers, nodes: &mut [PlannedNode]) -> usize {
    let mut fused = 0usize;
    let mut i = 0;
    while i < nodes.len() {
        if !matches!(nodes[i].kernel, KernelSel::Norm { l2: false }) {
            i += 1;
            continue;
        }
        let Some(j) = next_compute(nodes, i) else {
            break;
        };
        if !matches!(nodes[j].kernel, KernelSel::Binary(BIN_MUL)) {
            i += 1;
            continue;
        }
        let rms_id = nodes[i].node_id;
        let mul_id = nodes[j].node_id;
        let mul = &tensors[mul_id];
        let (Some(a), Some(b)) = (mul.src[0], mul.src[1]) else {
            i += 1;
            continue;
        };
        let (other_id, rms_is_b) = if a == rms_id {
            (b, false)
        } else if b == rms_id {
            (a, true)
        } else {
            i += 1;
            continue;
        };
        let other = &tensors[other_id];
        if rms_is_b && !other.are_same_shape(&tensors[rms_id]) {
            i += 1;
            continue;
        }
        if !tensors[a].is_contiguous_rows() || !tensors[b].is_contiguous_rows() {
            i += 1;
            continue;
        }
        if readers.used_elsewhere(rms_id, mul_id) {
            i += 1;
            continue;
        }
        let add_idx = next_compute(nodes, j).filter(|&k| {
            matches!(nodes[k].kernel, KernelSel::Binary(BIN_ADD)) && {
                let add_id = nodes[k].node_id;
                let add = &tensors[add_id];
                match (add.src[0], add.src[1]) {
                    (Some(aa), Some(ab)) if aa == mul_id || ab == mul_id => {
                        let add0 = &tensors[aa];
                        let add1 = &tensors[ab];
                        add0.is_contiguous()
                            && add1.is_contiguous_rows()
                            && !readers.used_elsewhere(mul_id, add_id)
                    }
                    _ => false,
                }
            }
        });
        nodes[i].kernel = KernelSel::Skip;
        if let Some(k) = add_idx {
            nodes[j].kernel = KernelSel::Skip;
            nodes[k].kernel = KernelSel::NormMul { add: true };
            fused += 1;
            i = k + 1;
        } else {
            nodes[j].kernel = KernelSel::NormMul { add: false };
            fused += 1;
            i = j + 1;
        }
    }
    fused
}

// llama.cpp ggml-cuda.cu:3425-3450 / 4012-4017: UNARY + MUL.
fn fuse_unary_mul(tensors: &[Tensor], readers: &Readers, nodes: &mut [PlannedNode]) -> usize {
    let mut fused = 0usize;
    let mut i = 0;
    while i < nodes.len() {
        let op = match nodes[i].kernel {
            KernelSel::Unary(op)
                if op == UNARY_SILU || op == UNARY_SIGMOID || op == UNARY_SOFTPLUS =>
            {
                op
            }
            _ => {
                i += 1;
                continue;
            }
        };
        let Some(j) = next_compute(nodes, i) else {
            break;
        };
        if !matches!(nodes[j].kernel, KernelSel::Binary(BIN_MUL)) {
            i += 1;
            continue;
        }
        let unary_id = nodes[i].node_id;
        let mul_id = nodes[j].node_id;
        let unary = &tensors[unary_id];
        let mul = &tensors[mul_id];
        let Some(unary_src_id) = unary.src[0] else {
            i += 1;
            continue;
        };
        let (Some(a), Some(b)) = (mul.src[0], mul.src[1]) else {
            i += 1;
            continue;
        };
        if a != unary_id && b != unary_id {
            i += 1;
            continue;
        }
        let other_id = if a == unary_id { b } else { a };
        let unary_src = &tensors[unary_src_id];
        let other = &tensors[other_id];
        if !unary_src.is_contiguous_1()
            || !other.is_contiguous_1()
            || !other.are_same_shape(unary)
            || readers.used_elsewhere(unary_id, mul_id)
        {
            i += 1;
            continue;
        }
        nodes[i].kernel = KernelSel::Skip;
        nodes[j].kernel = KernelSel::UnaryMul(op);
        fused += 1;
        i = j + 1;
    }
    fused
}

// llama.cpp ggml-cuda.cu:3413-3423 / 4006-4009: SSM_CONV + SILU.
//
// DEFAULT-OFF: with this fusion enabled the Qwen3.8-27B forward pass is
// run-to-run NONDETERMINISTIC on sm120a (a 96 GB card's hammer census: 20 identical
// temp-0 prefills produced 5 distinct first tokens, ~45% instant-EOS — the
// qwen-chat empty-reply bug). With it disabled the same census is 20/20
// identical and the first token is sane. Kernel + dispatch wiring have been
// audited without finding the mechanism, so the fusion stays opt-in
// (MKLLM_ENABLE_SSM_SILU_FUSION=1) until the root cause is nailed; it only
// saves one elementwise SiLU launch per recurrent layer.
fn fuse_ssm_conv_silu(tensors: &[Tensor], readers: &Readers, nodes: &mut [PlannedNode]) -> usize {
    let force_on = std::env::var_os("MKLLM_ENABLE_SSM_SILU_FUSION")
        .map(|v| v == "1")
        .unwrap_or(false);
    if !force_on {
        return 0;
    }
    let mut fused = 0usize;
    let mut i = 0;
    while i < nodes.len() {
        if !matches!(nodes[i].kernel, KernelSel::SsmConv) {
            i += 1;
            continue;
        }
        let Some(j) = next_compute(nodes, i) else {
            break;
        };
        if !matches!(nodes[j].kernel, KernelSel::Unary(UNARY_SILU)) {
            i += 1;
            continue;
        }
        let conv_id = nodes[i].node_id;
        let silu_id = nodes[j].node_id;
        let silu = &tensors[silu_id];
        if silu.src[0] != Some(conv_id)
            || readers.used_elsewhere(conv_id, silu_id)
        {
            i += 1;
            continue;
        }
        nodes[i].kernel = KernelSel::Skip;
        nodes[j].kernel = KernelSel::SsmConvSilu;
        fused += 1;
        i = j + 1;
    }
    fused
}

/// The bytes a tensor covers: its storage and its byte range there.
///
/// Two tensors can share bytes only in the same storage: the same root, or
/// two resident roots, which can alias through their context offsets. So a
/// resident tensor's range is in context offsets (storage `None`), and any
/// other tensor's is within its root (storage `Some(root)`).
fn extent(tensors: &[Tensor], id: TensorId) -> Result<(Option<TensorId>, usize, usize)> {
    let (root, offset) = resolve_root(tensors, id)?;
    let (storage, start) = match tensors[root].data_offset {
        Some(base) => (None, base + offset),
        None => (Some(root), offset),
    };
    Ok((storage, start, start + tensors[id].nbytes()))
}

/// A node that only re-describes bytes. Every other node counts as touching
/// its sources, launched or not: a fused-away node's reads happen in its
/// partner.
fn metadata_only(t: &Tensor) -> bool {
    matches!(t.op, Op::None | Op::View | Op::Reshape | Op::Permute | Op::Transpose)
}

/// One way the graph touches bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Touch {
    /// A node's own bytes, which it writes.
    Output(TensorId),
    /// A source of a node, which it reads.
    Source(TensorId),
    /// A graph output, read after the graph.
    Pinned(TensorId),
}

/// The byte ranges in one storage, sorted by start.
#[derive(Default)]
struct Spans {
    spans: Vec<(usize, usize, Touch)>,
    /// `reach[i]`: the furthest end among `spans[..=i]`.
    reach: Vec<usize>,
}

/// Every byte range the graph touches, built once per plan: each node's
/// output and sources (metadata-only nodes touch nothing of their own) and
/// each pinned output.
///
/// The fusion passes ask "what else touches these bytes" once per
/// candidate. A walk over the graph each time made planning quadratic in its
/// size, and every new shape pays for its plan before it runs.
struct Touches(HashMap<Option<TensorId>, Spans>);

impl Touches {
    fn new(tensors: &[Tensor], graph_nodes: &[TensorId], pinned: &[TensorId]) -> Result<Self> {
        let mut storages: HashMap<Option<TensorId>, Spans> = HashMap::new();
        let mut add = |id: TensorId, touch: Touch| -> Result<()> {
            let (storage, start, end) = extent(tensors, id)?;
            storages.entry(storage).or_default().spans.push((start, end, touch));
            Ok(())
        };
        for &node_id in graph_nodes {
            let t = &tensors[node_id];
            if metadata_only(t) {
                continue;
            }
            add(node_id, Touch::Output(node_id))?;
            for &src in t.src.iter().flatten() {
                add(src, Touch::Source(node_id))?;
            }
        }
        for &id in pinned {
            add(id, Touch::Pinned(id))?;
        }
        for spans in storages.values_mut() {
            spans.spans.sort_unstable();
            let mut reach = 0;
            spans.reach = spans
                .spans
                .iter()
                .map(|&(_, end, _)| {
                    reach = reach.max(end);
                    reach
                })
                .collect();
        }
        Ok(Self(storages))
    }

    /// Every touch of bytes `id` covers.
    fn of(&self, tensors: &[Tensor], id: TensorId) -> Result<impl Iterator<Item = Touch> + '_> {
        static NONE: Spans = Spans { spans: Vec::new(), reach: Vec::new() };
        let (storage, start, end) = extent(tensors, id)?;
        let spans = self.0.get(&storage).unwrap_or(&NONE);
        // Spans that start before `end`, walked back for as long as one of
        // them can still reach past `start`.
        let before_end = spans.spans.partition_point(|&(span_start, ..)| span_start < end);
        Ok((0..before_end)
            .rev()
            .take_while(move |&i| spans.reach[i] > start)
            .filter(move |&i| spans.spans[i].1 > start)
            .map(move |i| spans.spans[i].2))
    }

    /// Whether nothing but `allowed` reads bytes of `id`: no other node's
    /// source and no pinned output covers any of them.
    fn read_only_by(&self, tensors: &[Tensor], id: TensorId, allowed: &[TensorId]) -> Result<bool> {
        Ok(!self.of(tensors, id)?.any(|touch| match touch {
            Touch::Source(by) | Touch::Pinned(by) => !allowed.contains(&by),
            Touch::Output(_) => false,
        }))
    }

    /// Whether no node but `allowed` reads or writes bytes of `id`.
    fn private_to(&self, tensors: &[Tensor], id: TensorId, allowed: &[TensorId]) -> Result<bool> {
        Ok(!self.of(tensors, id)?.any(|touch| match touch {
            Touch::Output(by) | Touch::Source(by) => !allowed.contains(&by),
            Touch::Pinned(_) => false,
        }))
    }
}

/// The layout the official scan kernel takes (`llm_ops::gated_delta_net`'s
/// `official_ok`); only it works in the state cache.
fn gated_delta_net_official(q: &Tensor, k: &Tensor, g: &Tensor, sv: i64) -> bool {
    matches!(sv, 16 | 32 | 64 | 128)
        && q.ne[1] == k.ne[1]
        && q.nb[1..4] == k.nb[1..4]
        && (g.ne[0] == 1 || g.ne[0] == sv)
}

/// A delta-net scan whose state goes get_rows -> scan -> set_rows on one
/// cache becomes one kernel that reads and writes the cache rows itself.
///
/// The graph moves every state plane through an activation and back: the
/// gather copies the resume rows out, the scan writes its planes, and the
/// scatter reads them again to write the cache. At a width-4 verify that is
/// four planes per token written twice and read once per recurrent layer,
/// ~1.2 GB a round on the production model; in the cache it is written once.
///
/// Fused only when nothing else can see the difference: the gathered rows
/// feed only the scan, the planes feed only the scatter, nothing else touches
/// the cache, and the row selectors are inputs. Each thread reads its own
/// state elements before writing any, so a resume row may also be a write row.
fn fuse_gated_delta_state(tensors: &[Tensor], touches: &Touches, nodes: &mut [PlannedNode]) -> Result<usize> {
    let mut fused = 0usize;
    for i in 0..nodes.len() {
        if !matches!(nodes[i].kernel, KernelSel::GatedDeltaNet) {
            continue;
        }
        let scan_id = nodes[i].node_id;
        let scan = &tensors[scan_id];
        let (Some(q), Some(k), Some(v), Some(g), Some(state)) =
            (scan.src[0], scan.src[1], scan.src[2], scan.src[3], scan.src[5])
        else {
            continue;
        };
        let (q, k, v, g, state_t) = (&tensors[q], &tensors[k], &tensors[v], &tensors[g], &tensors[state]);
        let [sv, h, n_tokens, n_seqs] = v.ne;
        if !gated_delta_net_official(q, k, g, sv) {
            continue;
        }
        let s_width = sv * sv * h;
        let planes = if scan.op_param_i32(0) != 0 { n_tokens * n_seqs } else { n_seqs };
        let outputs_bytes = (sv * h * n_tokens * n_seqs) as usize * 4;

        let (get, state_offset) = resolve_root(tensors, state)?;
        let Some(gi) = (0..i).find(|&j| nodes[j].node_id == get) else {
            continue;
        };
        let get_t = &tensors[get];
        let (Some(cache), Some(read_rows)) = (get_t.src[0], get_t.src[1]) else {
            continue;
        };
        let cache_t = &tensors[cache];
        let rows_ok = |rows: TensorId, n: i64| {
            let t = &tensors[rows];
            t.desc.ty == TensorType::I32
                && t.ne == [n, 1, 1, 1]
                && t.is_contiguous()
                && resolve_root(tensors, rows).is_ok_and(|(root, _)| tensors[root].op == Op::None)
        };
        if !matches!(nodes[gi].kernel, KernelSel::GetRowsF32)
            || get_t.op != Op::GetRows
            || state_offset != 0
            || state_t.ne != [sv, sv, h, n_seqs]
            || !state_t.is_contiguous()
            || get_t.ne != [s_width, n_seqs, 1, 1]
            || !get_t.is_contiguous()
            || cache_t.desc.ty != TensorType::F32
            || cache_t.ne[0] != s_width
            || cache_t.ne[2..] != [1, 1]
            || cache_t.nb[0] != 4
            || cache_t.nb[1] % 4 != 0
            || !rows_ok(read_rows, n_seqs)
            || !resolve_root(tensors, cache).is_ok_and(|(root, _)| tensors[root].op == Op::None)
            || !touches.read_only_by(tensors, get, &[scan_id])?
        {
            continue;
        }

        let set = (i + 1..nodes.len()).find(|&j| {
            let set = &tensors[nodes[j].node_id];
            matches!(nodes[j].kernel, KernelSel::SetRows { f16: false })
                && set.src[0].is_some_and(|src| {
                    resolve_root(tensors, src).ok() == Some((scan_id, outputs_bytes))
                })
        });
        let Some(si) = set else {
            continue;
        };
        let set_id = nodes[si].node_id;
        let set_t = &tensors[set_id];
        let (Some(planes_id), Some(write_rows), Some(dst)) = (set_t.src[0], set_t.src[1], set_t.src[2]) else {
            continue;
        };
        let planes_t = &tensors[planes_id];
        if planes_t.ne != [s_width, planes, 1, 1]
            || !planes_t.is_contiguous()
            || !rows_ok(write_rows, planes)
            || resolve_root(tensors, dst).ok() != resolve_root(tensors, cache).ok()
            || resolve_root(tensors, set_id).ok() != resolve_root(tensors, cache).ok()
            || set_t.ne != cache_t.ne
            || set_t.nb != cache_t.nb
            || !touches.read_only_by(tensors, planes_id, &[set_id])?
        {
            continue;
        }
        // Nothing but the gather and the scatter may touch the cache: the
        // scan now reads it where the gather ran and writes it where the
        // scatter would have.
        if !touches.private_to(tensors, cache, &[get, set_id])? {
            continue;
        }
        nodes[gi].kernel = KernelSel::Skip;
        nodes[si].kernel = KernelSel::Skip;
        nodes[i].kernel = KernelSel::GatedDeltaNetInCache { get, set: set_id };
        fused += 1;
    }
    Ok(fused)
}

// llama.cpp writes recurrent conv state with one CPY into a cache view
// (qwen35.cpp:267-276, ggml-cuda.cu:2520). We still build CONT+SET_ROWS;
// collapse that pair to the same single strided copy.
fn fuse_cont_set_rows(tensors: &[Tensor], readers: &Readers, nodes: &mut [PlannedNode]) {
    let mut i = 0;
    while i + 1 < nodes.len() {
        match (nodes[i].kernel, nodes[i + 1].kernel) {
            (KernelSel::CopyStrided, KernelSel::SetRows { .. }) => {}
            _ => {
                i += 1;
                continue;
            }
        }
        let cont_id = nodes[i].node_id;
        let set_id = nodes[i + 1].node_id;
        let set = &tensors[set_id];
        if set.src[0] != Some(cont_id) {
            i += 1;
            continue;
        }
        let cont = &tensors[cont_id];
        if cont.src[0].is_none()
            || cont.desc.ty != set.desc.ty
            || readers.used_elsewhere(cont_id, set_id)
        {
            i += 1;
            continue;
        }
        let src_elems = cont.ne.iter().product::<i64>();
        let dst_elems = set.ne.iter().product::<i64>();
        if src_elems != dst_elems || src_elems <= 0 {
            i += 1;
            continue;
        }
        nodes[i].kernel = KernelSel::Skip;
        nodes[i + 1].kernel = KernelSel::CopyViewTo;
        i += 2;
    }
}

// llama.cpp writes recurrent S-state with one CPY into a cache view
// (qwen35.cpp:346, ggml-cuda.cu:2520). We still build SET_ROWS of that
// view; collapse a same-type same-size F32 write to the same single copy.
// Official SET_ROWS remains only the attn K/V f16 path.
fn fuse_set_rows_cpy(tensors: &[Tensor], nodes: &mut [PlannedNode]) {
    for node in nodes.iter_mut() {
        let KernelSel::SetRows { f16: false } = node.kernel else {
            continue;
        };
        let set = &tensors[node.node_id];
        let Some(src_id) = set.src[0] else {
            continue;
        };
        let src = &tensors[src_id];
        if src.desc.ty != set.desc.ty {
            continue;
        }
        let src_elems = src.ne.iter().product::<i64>();
        let dst_elems = set.ne.iter().product::<i64>();
        if src_elems != dst_elems || src_elems <= 0 {
            continue;
        }
        node.kernel = KernelSel::CopyViewTo;
    }
}

fn fuse_moe_router(
    tensors: &[Tensor],
    readers: &Readers,
    pinned: &[TensorId],
    nodes: &mut [PlannedNode],
) -> usize {
    let pin_set: HashSet<TensorId> = pinned.iter().copied().collect();
    let idx_of: HashMap<TensorId, usize> = nodes
        .iter()
        .enumerate()
        .map(|(i, n)| (n.node_id, i))
        .collect();
    let mut fused = 0usize;
    for i in 0..nodes.len() {
        let KernelSel::Argsort { desc: true } = nodes[i].kernel else {
            continue;
        };
        let argsort_id = nodes[i].node_id;
        if pin_set.contains(&argsort_id) {
            continue;
        }
        let argsort_t = &tensors[argsort_id];
        let Some(probs_id) = argsort_t.src[0] else {
            continue;
        };
        let probs_t = &tensors[probs_id];
        if probs_t.desc.ty != TensorType::F32
            || probs_t.ne[2] != 1
            || probs_t.ne[3] != 1
            || !probs_t.is_contiguous()
        {
            continue;
        }
        let n_experts = probs_t.ne[0];
        let n_tokens = probs_t.ne[1];
        if n_experts <= 0 || n_tokens <= 0 {
            continue;
        }

        // Identify gating mode and upstream logits tensor.
        let (gating, logits_id, skip_probs) = match probs_t.op {
            Op::SoftMax
                if probs_t.src[1].is_none()
                    && probs_t.op_param_f32(0) == 1.0
                    && probs_t.op_param_f32(1) == 0.0 =>
            {
                let Some(l) = probs_t.src[0] else { continue };
                (MoeGatingMode::SoftMax, l, true)
            }
            Op::Unary if probs_t.op_param_i32(0) == UNARY_SIGMOID => {
                let Some(l) = probs_t.src[0] else { continue };
                (MoeGatingMode::Sigmoid, l, true)
            }
            _ => (MoeGatingMode::Identity, probs_id, false),
        };
        let logits_t = &tensors[logits_id];
        if logits_t.desc.ty != TensorType::F32
            || logits_t.ne != probs_t.ne
            || !logits_t.is_contiguous()
        {
            continue;
        }

        // Argsort must feed only `selected_ids` (a offset-0 top_k view).
        let Some(argsort_readers) = readers.0.get(&argsort_id) else {
            continue;
        };
        if argsort_readers.len() != 1 {
            continue;
        }
        let selected_ids = argsort_readers[0];
        let selected_t = &tensors[selected_ids];
        if selected_t.op != Op::View
            || selected_t.view_src != Some(argsort_id)
            || selected_t.view_offs != 0
            || selected_t.ne[0] <= 0
            || selected_t.ne[0] > n_experts
            || selected_t.ne[0] as usize > MOE_MAX_TOP_K
            || selected_t.ne[1] != n_tokens
            || selected_t.ne[2] != 1
            || selected_t.ne[3] != 1
            || selected_t.nb[0] != 4
            || selected_t.nb[1] % 4 != 0
        {
            continue;
        }
        let top_k = selected_t.ne[0];

        // Find `weights_3d = GetRows(probs_3d, selected_ids)`.
        let Some(sel_readers) = readers.0.get(&selected_ids) else {
            continue;
        };
        let mut weights_3d_opt = None;
        for &r in sel_readers {
            let rt = &tensors[r];
            if rt.op == Op::GetRows && rt.src[1] == Some(selected_ids) {
                if let Some(p3d) = rt.src[0] {
                    let p3d_t = &tensors[p3d];
                    if p3d_t.op == Op::Reshape
                        && p3d_t.view_src == Some(probs_id)
                        && p3d_t.ne == [1, n_experts, n_tokens, 1]
                    {
                        weights_3d_opt = Some((r, p3d));
                        break;
                    }
                }
            }
        }
        let Some((weights_3d, probs_3d)) = weights_3d_opt else {
            continue;
        };
        if pin_set.contains(&probs_3d) || readers.used_elsewhere(probs_3d, weights_3d) {
            continue;
        }
        if skip_probs {
            if pin_set.contains(&probs_id) {
                continue;
            }
            let Some(pr) = readers.0.get(&probs_id) else {
                continue;
            };
            if pr.iter().any(|&r| r != argsort_id && r != probs_3d) {
                continue;
            }
        }
        let Some(&w3d_idx) = idx_of.get(&weights_3d) else {
            continue;
        };

        let mut to_skip: Vec<usize> = Vec::new();
        if skip_probs {
            if let Some(&pi) = idx_of.get(&probs_id) {
                to_skip.push(pi);
            } else {
                continue;
            }
        }
        let mut cur_id = weights_3d;
        let mut cur_compute_idx = w3d_idx;

        // Follow single-reader contiguous Reshape links (without skipping a pinned tensor).
        let follow_reshapes = |mut id: TensorId| -> TensorId {
            loop {
                if pin_set.contains(&id) {
                    return id;
                }
                let Some(rs) = readers.0.get(&id) else {
                    return id;
                };
                if rs.len() == 1 {
                    let next = rs[0];
                    let nt = &tensors[next];
                    if nt.op == Op::Reshape && nt.view_src == Some(id) && nt.is_contiguous() {
                        id = next;
                        continue;
                    }
                }
                return id;
            }
        };

        // Identity gating applies SoftMax AFTER selecting top_k weights.
        if matches!(gating, MoeGatingMode::Identity) {
            let shaped = follow_reshapes(cur_id);
            if pin_set.contains(&shaped) {
                continue;
            }
            let Some(rs) = readers.0.get(&shaped) else {
                continue;
            };
            if rs.len() != 1 {
                continue;
            }
            let sm_id = rs[0];
            let sm_t = &tensors[sm_id];
            if sm_t.op != Op::SoftMax
                || sm_t.src[0] != Some(shaped)
                || sm_t.src[1].is_some()
                || sm_t.op_param_f32(0) != 1.0
                || sm_t.op_param_f32(1) != 0.0
                || sm_t.ne[0] != top_k
                || sm_t.ne[1] != n_tokens
            {
                continue;
            }
            let Some(&sm_idx) = idx_of.get(&sm_id) else {
                continue;
            };
            to_skip.push(cur_compute_idx);
            cur_id = sm_id;
            cur_compute_idx = sm_idx;
        }

        // Optional normalization: SumRows -> Clamp(2^-14, +inf) -> Div.
        let mut normalize = false;
        let norm_in = follow_reshapes(cur_id);
        if !pin_set.contains(&norm_in) {
            if let Some(rs) = readers.0.get(&norm_in) {
                if rs.len() == 2 {
                    let (sum_id, div_id) = if tensors[rs[0]].op == Op::SumRows
                        && tensors[rs[1]].op == Op::Div
                    {
                        (Some(rs[0]), Some(rs[1]))
                    } else if tensors[rs[1]].op == Op::SumRows && tensors[rs[0]].op == Op::Div {
                        (Some(rs[1]), Some(rs[0]))
                    } else {
                        (None, None)
                    };
                    if let (Some(sum_id), Some(div_id)) = (sum_id, div_id) {
                        if !pin_set.contains(&sum_id) {
                            if let Some(sum_rs) = readers.0.get(&sum_id) {
                                if sum_rs.len() == 1 {
                                    let clamp_id = sum_rs[0];
                                    let clamp_t = &tensors[clamp_id];
                                    let div_t = &tensors[div_id];
                                    if !pin_set.contains(&clamp_id)
                                        && clamp_t.op == Op::Clamp
                                        && clamp_t.src[0] == Some(sum_id)
                                        && clamp_t.op_param_f32(4) == 6.103_515_6e-5
                                        && clamp_t.op_param_f32(5) == f32::INFINITY
                                        && !readers.used_elsewhere(clamp_id, div_id)
                                        && div_t.src[0] == Some(norm_in)
                                        && div_t.src[1] == Some(clamp_id)
                                        && tensors[norm_in].ne[0] == top_k
                                    {
                                        if let (Some(&si), Some(&ci), Some(&di)) = (
                                            idx_of.get(&sum_id),
                                            idx_of.get(&clamp_id),
                                            idx_of.get(&div_id),
                                        ) {
                                            to_skip.push(cur_compute_idx);
                                            to_skip.push(si);
                                            to_skip.push(ci);
                                            cur_id = div_id;
                                            cur_compute_idx = di;
                                            normalize = true;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        // Optional trailing Scale(weight_scale).
        let mut weight_scale = 1.0f32;
        let scale_in = follow_reshapes(cur_id);
        if !pin_set.contains(&scale_in) {
            if let Some(rs) = readers.0.get(&scale_in) {
                if rs.len() == 1 {
                    let scale_id = rs[0];
                    let scale_t = &tensors[scale_id];
                    if scale_t.op == Op::Scale
                        && scale_t.src[0] == Some(scale_in)
                        && scale_t.op_param_f32(2) == 0.0
                    {
                        if let Some(&sci) = idx_of.get(&scale_id) {
                            to_skip.push(cur_compute_idx);
                            cur_id = scale_id;
                            cur_compute_idx = sci;
                            weight_scale = scale_t.op_param_f32(1);
                        }
                    }
                }
            }
        }

        // Place MoeRouterFused at the Argsort node `i` (which always precedes every
        // consumer of both `selected_ids` and `cur_id`), skipping the original
        // downstream weight-computation nodes.
        let out_t = &tensors[cur_id];
        if out_t.desc.ty != TensorType::F32
            || out_t.view_src.is_some()
            || !out_t.is_contiguous()
            || out_t.nelements() != top_k * n_tokens
        {
            continue;
        }
        to_skip.push(cur_compute_idx);
        if to_skip.iter().any(|&si| si == i) {
            continue;
        }
        if to_skip[..to_skip.len() - 1]
            .iter()
            .any(|&si| pin_set.contains(&nodes[si].node_id))
        {
            continue;
        }

        for si in to_skip {
            nodes[si].kernel = KernelSel::Skip;
        }
        nodes[i].kernel = KernelSel::MoeRouterFused {
            logits: logits_id,
            selected_ids,
            out_weights: cur_id,
            gating,
            normalize,
            weight_scale,
        };
        fused += 1;
    }
    fused
}

/// Fuse MoE expert `MulMatId` + `Op::Glu(SwiGLU)` into a single
/// `MulMatIdFusedSwiglu` launch — supporting both merged `gate_up` weight packs
/// (`qwen35moe`, `Qwen4-35B-A3B`) and split `gate`/`up` packs (`MiniMax-M3`).
fn fuse_moe_mul_mat_id_swiglu(
    tensors: &[Tensor],
    readers: &Readers,
    pinned: &[TensorId],
    nodes: &mut [PlannedNode],
) -> usize {
    let pin_set: HashSet<TensorId> = pinned.iter().copied().collect();
    let idx_of: HashMap<TensorId, usize> = nodes
        .iter()
        .enumerate()
        .map(|(i, n)| (n.node_id, i))
        .collect();
    let mut fused = 0usize;
    for k in 0..nodes.len() {
        let glu_op = match nodes[k].kernel {
            KernelSel::Glu(op) | KernelSel::GluStrided(op) => op,
            _ => continue,
        };
        if glu_op != GLU_SWIGLU {
            continue;
        }
        let glu_id = nodes[k].node_id;
        let glu = &tensors[glu_id];
        if glu.op_param_i32(1) != 0
            || glu.desc.ty != TensorType::F32
            || glu.ne[3] != 1
            || glu.nb[0] != 4
            || glu.nb[1] % 4 != 0
            || glu.nb[2] % 4 != 0
        {
            continue;
        }
        let (Some(gate_id), Some(up_id)) = (glu.src[0], glu.src[1]) else {
            continue;
        };
        let gate_t = &tensors[gate_id];
        let up_t = &tensors[up_id];
        let ff = glu.ne[0];

        // Case A: merged `gate_up = MulMatId(merged_w, act, ids)` sliced via two views.
        if gate_t.op == Op::View
            && up_t.op == Op::View
            && gate_t.view_src.is_some()
            && gate_t.view_src == up_t.view_src
        {
            let mm_id = gate_t.view_src.unwrap();
            let Some(&mm_idx) = idx_of.get(&mm_id) else {
                continue;
            };
            let KernelSel::MulMatId { kind } = nodes[mm_idx].kernel else {
                continue;
            };
            let mm_t = &tensors[mm_id];
            if pin_set.contains(&mm_id)
                || pin_set.contains(&gate_id)
                || pin_set.contains(&up_id)
                || mm_t.ne[0] != 2 * ff
                || mm_t.ne[1] != glu.ne[1]
                || mm_t.ne[2] != glu.ne[2]
                || mm_t.ne[3] != 1
                || gate_t.view_offs != 0
                || up_t.view_offs != (ff as usize) * 4
                || readers.used_elsewhere(gate_id, glu_id)
                || readers.used_elsewhere(up_id, glu_id)
            {
                continue;
            }
            let mm_only_views = readers
                .0
                .get(&mm_id)
                .is_some_and(|rs| rs.iter().all(|&r| r == gate_id || r == up_id));
            if !mm_only_views {
                continue;
            }
            let (Some(w_id), Some(act_id), Some(ids_id)) = (mm_t.src[0], mm_t.src[1], mm_t.src[2])
            else {
                continue;
            };
            nodes[mm_idx].kernel = KernelSel::Skip;
            nodes[k].kernel = KernelSel::MulMatIdFusedSwiglu {
                kind,
                up_w: w_id,
                gate_w: w_id,
                act: act_id,
                ids: ids_id,
                merged: true,
            };
            fused += 1;
            continue;
        }

        // Case B: split `gate = MulMatId(gate_w, act, ids)` and `up = MulMatId(up_w, act, ids)`.
        let (Some(&gate_idx), Some(&up_idx)) = (idx_of.get(&gate_id), idx_of.get(&up_id)) else {
            continue;
        };
        let (KernelSel::MulMatId { kind: k_gate }, KernelSel::MulMatId { kind: k_up }) =
            (nodes[gate_idx].kernel, nodes[up_idx].kernel)
        else {
            continue;
        };
        if k_gate != k_up
            || pin_set.contains(&gate_id)
            || pin_set.contains(&up_id)
            || readers.used_elsewhere(gate_id, glu_id)
            || readers.used_elsewhere(up_id, glu_id)
        {
            continue;
        }
        let (Some(gate_w), Some(gate_act), Some(gate_ids)) =
            (gate_t.src[0], gate_t.src[1], gate_t.src[2])
        else {
            continue;
        };
        let (Some(up_w), Some(up_act), Some(up_ids)) = (up_t.src[0], up_t.src[1], up_t.src[2])
        else {
            continue;
        };
        if gate_act != up_act
            || gate_ids != up_ids
            || tensors[gate_w].ne != tensors[up_w].ne
            || tensors[gate_w].nb != tensors[up_w].nb
        {
            continue;
        }
        nodes[gate_idx].kernel = KernelSel::Skip;
        nodes[up_idx].kernel = KernelSel::Skip;
        nodes[k].kernel = KernelSel::MulMatIdFusedSwiglu {
            kind: k_up,
            up_w,
            gate_w,
            act: up_act,
            ids: up_ids,
            merged: false,
        };
        fused += 1;
    }
    fused
}

fn qsa_kv_format(ty: TensorType) -> Option<QsaKvFormat> {
    match ty {
        TensorType::F32 => Some(QsaKvFormat::F32),
        TensorType::F16 => Some(QsaKvFormat::F16),
        TensorType::Q8_0 => Some(QsaKvFormat::Q80),
        TensorType::F8E4M3 => Some(QsaKvFormat::F8E4M3),
        _ => None,
    }
}

fn qsa_sparse_scratch_bytes(t: &Tensor, q: &Tensor, k: &Tensor) -> Option<usize> {
    let block_size = usize::try_from(t.op_param_i32(4)).ok().filter(|&v| v > 0)?;
    let top_blocks = usize::try_from(t.op_param_i32(5)).ok().filter(|&v| v > 0)?;
    let sink_blocks = usize::try_from(t.op_param_i32(6)).ok()?;
    let local_window = usize::try_from(t.op_param_i32(7)).ok()?;
    let d = usize::try_from(q.ne[0]).ok()?;
    let n_q = usize::try_from(q.ne[1]).ok()?;
    let n_kv = usize::try_from(k.ne[1]).ok()?;
    if d == 0 || d > QSA_MAX_HEAD_DIM || top_blocks > QSA_MAX_TOP_BLOCKS || n_q == 0 || n_kv == 0 {
        return None;
    }
    let n_blocks = n_kv.div_ceil(block_size);
    let local_blocks = local_window.div_ceil(block_size);
    let max_sel = (sink_blocks + top_blocks + local_blocks).min(n_blocks).max(1);
    let k_blk_bytes = align_256(n_blocks.checked_mul(d)?.checked_mul(4)?);
    let scores_bytes = align_256(n_q.checked_mul(n_blocks)?.checked_mul(4)?);
    let sel_bytes = align_256(n_q.checked_mul(max_sel)?.checked_mul(4)?);
    let cnt_bytes = align_256(n_q.checked_mul(4)?);
    k_blk_bytes
        .checked_add(scores_bytes)?
        .checked_add(sel_bytes)?
        .checked_add(cnt_bytes)
}

fn can_use_qsa_sparse(tensors: &[Tensor], t: &Tensor) -> Option<usize> {
    if t.op != Op::FlashAttnExt || t.op_param_i32(4) <= 0 {
        return None;
    }
    let q = tensors.get(t.src[0]?)?;
    let k = tensors.get(t.src[1]?)?;
    let v = tensors.get(t.src[2]?)?;
    if q.desc.ty != TensorType::F32
        || q.ne[3] != 1
        || v.ne[0] != q.ne[0]
        || k.ne[1] != v.ne[1]
        || k.ne[2] != v.ne[2]
        || q.ne[2] % k.ne[2] != 0
        || q.nb[0] != 4
        || q.nb[1] % 4 != 0
        || q.nb[2] % 4 != 0
        || !t.is_contiguous()
    {
        return None;
    }
    let kv_fmt = qsa_kv_format(k.desc.ty)?;
    if v.desc.ty != k.desc.ty {
        return None;
    }
    let unit = kv_fmt.unit_bytes();
    if (kv_fmt == QsaKvFormat::Q80 && q.ne[0] % 32 != 0)
        || k.nb[1] % unit != 0
        || k.nb[2] % unit != 0
        || v.nb[1] % unit != 0
        || v.nb[2] % unit != 0
    {
        return None;
    }
    qsa_sparse_scratch_bytes(t, q, k)
}

fn plan_graph(ctx: &Context, decode: &HybridDecodeGraph, qsa_bounds: Option<TensorId>) -> Result<GraphPlan> {
    let mut pinned = vec![decode.result_logits, decode.result_hidden];
    pinned.extend(decode.moe_selected_experts.iter().map(|s| s.selected_experts));
    pinned.extend(decode.state_updates.iter().copied());
    let qsa_q_pos_id = decode.input_attention_write_indices;
    pinned.extend(qsa_bounds);
    if let Some(q_pos_id) = qsa_q_pos_id {
        pinned.push(q_pos_id);
    }
    let mut plan = plan_raw_graph(
        ctx,
        &decode.graph,
        &pinned,
        super::CudaGraphOptions::default(),
    )?;
    if let Some(q_pos_id) = qsa_q_pos_id {
        let tensors = ctx.tensors();
        for node in &mut plan.nodes {
            if matches!(
                node.kernel,
                KernelSel::FlashDecode | KernelSel::FlashMma | KernelSel::FlashVec | KernelSel::FlashFp8
            ) {
                let t = &tensors[node.node_id];
                if let Some(scratch) = can_use_qsa_sparse(tensors, t) {
                    let q_pos_id = if matches!(node.kernel, KernelSel::FlashFp8) {
                        qsa_bounds.ok_or_else(|| LlamaError::format("missing FP8 QSA window bounds"))?
                    } else { q_pos_id };
                    node.kernel = KernelSel::QsaSparse { q_pos_id };
                    plan.moe_scratch_bytes = plan.moe_scratch_bytes.max(scratch);
                }
            }
        }
    }
    Ok(plan)
}

fn plan_raw_graph(
    ctx: &Context,
    graph: &crate::Graph,
    pinned: &[TensorId],
    options: super::CudaGraphOptions,
) -> Result<GraphPlan> {
    let started = Instant::now();
    let tensors = ctx.tensors();

    // Kernel selection + validation first: fail closed before any memory
    // planning if an op/layout/type is not executable.
    let mut nodes = Vec::with_capacity(graph.nodes.len());
    for &node_id in &graph.nodes {
        let t = tensors
            .get(node_id)
            .ok_or_else(|| LlamaError::format(format!("invalid graph node {node_id}")))?;
        nodes.push(PlannedNode {
            node_id,
            kernel: select_kernel(tensors, t, options)?,
        });
    }
    // Who reads and touches what never changes while the passes pick kernels.
    let readers = Readers::new(tensors, &graph.nodes);
    let touches = Touches::new(tensors, &graph.nodes, pinned)?;
    let fused_mmvq = fuse_mmvq_swiglu(tensors, &readers, &mut nodes);
    let fused_moe_router = fuse_moe_router(tensors, &readers, pinned, &mut nodes);
    let fused_moe_swiglu = fuse_moe_mul_mat_id_swiglu(tensors, &readers, pinned, &mut nodes);
    let fused_rms = fuse_rms_norm_mul(tensors, &readers, &mut nodes);
    let fused_unary = fuse_unary_mul(tensors, &readers, &mut nodes);
    let fused_ssm = fuse_ssm_conv_silu(tensors, &readers, &mut nodes);
    let fused_gdn_state = fuse_gated_delta_state(tensors, &touches, &mut nodes)?;
    fuse_cont_set_rows(tensors, &readers, &mut nodes);
    fuse_set_rows_cpy(tensors, &mut nodes);

    // Peak MoE scratch (q8_1 activation buffer + GPU token-grouping workspace)
    // reserved ahead of CUDA Graph capture so zero reallocs occur during capture.
    let mut moe_scratch_bytes = 0usize;
    for node in &nodes {
        let (kind, w_id, act_id, ids_id) = match node.kernel {
            KernelSel::MulMatId { kind } => {
                let t = &tensors[node.node_id];
                let (Some(w), Some(a), Some(i)) = (t.src[0], t.src[1], t.src[2]) else {
                    continue;
                };
                (kind, w, a, i)
            }
            KernelSel::MulMatIdFusedSwiglu {
                kind,
                up_w,
                act,
                ids,
                ..
            } => (kind, up_w, act, ids),
            _ => continue,
        };
        let w = &tensors[w_id];
        let act = &tensors[act_id];
        let ids = &tensors[ids_id];
        let k = w.ne[0] as usize;
        let n_experts = w.ne[2] as usize;
        let ne11 = act.ne[1] as usize;
        let m = act.ne[2] as usize;
        let top_k = ids.ne[0] as usize;
        let q81_bytes = if kind.is_quantized() {
            align_256(moe_q81_scratch_bytes(k, ne11, m))
        } else {
            0
        };
        let ws_bytes = if m >= MOE_GROUPED_MIN_M && n_experts <= MOE_MAX_EXPERTS {
            align_256(moe_group_scratch_bytes(n_experts, m * top_k))
        } else {
            0
        };
        moe_scratch_bytes = moe_scratch_bytes.max(q81_bytes + ws_bytes);
    }

    // Lifetimes over root storage: def = first producing node, last_use =
    // last reading node; graph outputs are pinned alive to the end.
    let mut needed: Vec<TensorId> = graph.nodes.clone();
    needed.extend(graph.leafs.iter().copied());
    needed.sort_unstable();
    needed.dedup();

    let mut last_use: BTreeMap<TensorId, usize> = BTreeMap::new();
    let mut def: BTreeMap<TensorId, usize> = BTreeMap::new();
    for (index, &node_id) in graph.nodes.iter().enumerate() {
        let t = &tensors[node_id];
        for src in t.src.iter().flatten() {
            let (root, _) = resolve_root(tensors, *src)?;
            last_use.insert(root, index);
        }
        let (out_root, _) = resolve_root(tensors, node_id)?;
        def.entry(out_root).or_insert(index);
        // A node writing through a view also READS the root layout; keep
        // the root alive through this node.
        last_use.insert(out_root, index.max(last_use.get(&out_root).copied().unwrap_or(0)));
    }
    let end = graph.nodes.len();
    for &pin in pinned {
        let (root, _) = resolve_root(tensors, pin)?;
        last_use.insert(root, end);
    }
    // CopyViewTo reads the CONT source view at the SET_ROWS index; fused MoE
    // nodes read upstream inputs (and write selected_ids) at the fused index.
    for (index, node) in nodes.iter().enumerate() {
        match node.kernel {
            KernelSel::CopyViewTo => {
                let set = &tensors[node.node_id];
                let Some(cont_id) = set.src[0] else {
                    continue;
                };
                let Some(view_id) = tensors[cont_id].src[0] else {
                    continue;
                };
                let (root, _) = resolve_root(tensors, view_id)?;
                last_use.insert(root, index.max(last_use.get(&root).copied().unwrap_or(0)));
            }
            KernelSel::MoeRouterFused {
                logits,
                selected_ids,
                out_weights,
                ..
            } => {
                for id in [logits, selected_ids] {
                    let (root, _) = resolve_root(tensors, id)?;
                    last_use.insert(root, index.max(last_use.get(&root).copied().unwrap_or(0)));
                }
                // `out_weights` is now written at the fused argsort index `index`,
                // so move its birth (`def`) up to `index` to allocate it before launch.
                let (out_w_root, _) = resolve_root(tensors, out_weights)?;
                let prev_def = def.get(&out_w_root).copied().unwrap_or(index);
                def.insert(out_w_root, index.min(prev_def));
                last_use.insert(
                    out_w_root,
                    index.max(last_use.get(&out_w_root).copied().unwrap_or(0)),
                );
            }
            KernelSel::MulMatIdFusedSwiglu {
                up_w,
                gate_w,
                act,
                ids,
                ..
            } => {
                for id in [up_w, gate_w, act, ids] {
                    let (root, _) = resolve_root(tensors, id)?;
                    last_use.insert(root, index.max(last_use.get(&root).copied().unwrap_or(0)));
                }
            }
            _ => {}
        }
    }

    // Offset assignment: resident tensors keep their logical offsets; leaf
    // inputs allocate up front; node outputs allocate at their def index
    // with first-fit reuse of blocks whose lifetime ended strictly before.
    let base = align_up(ctx.used_mem());
    let mut cursor = base;
    let mut max_end = ctx.used_mem();
    let mut free: Vec<(usize, usize)> = Vec::new(); // (offset, size)
    let mut planned: BTreeMap<TensorId, usize> = BTreeMap::new();

    let allocate = |root: TensorId,
                        size: usize,
                        free: &mut Vec<(usize, usize)>,
                        cursor: &mut usize,
                        max_end: &mut usize,
                        planned: &mut BTreeMap<TensorId, usize>| {
        let size = align_up(size);
        // Best-fit over freed blocks.
        let mut best: Option<usize> = None;
        for (index, &(_, free_size)) in free.iter().enumerate() {
            if free_size >= size && best.map_or(true, |b| free[b].1 > free_size) {
                best = Some(index);
            }
        }
        let offset = if let Some(index) = best {
            let (offset, free_size) = free.remove(index);
            if free_size > size {
                free.push((offset + size, free_size - size));
            }
            offset
        } else {
            let offset = *cursor;
            *cursor += size;
            offset
        };
        *max_end = (*max_end).max(offset + size);
        planned.insert(root, offset);
        offset
    };

    // Leaf inputs (token ids, positions, masks, ...) with no resident data.
    for &leaf_id in &graph.leafs {
        let (root, _) = resolve_root(tensors, leaf_id)?;
        let root_t = &tensors[root];
        // A leaf a node fills (the destination of a cast copy) lives from that
        // node to its last reader, like any node output: allocated up front it
        // would hold one buffer per layer for the whole graph.
        if root_t.data_offset.is_none() && !planned.contains_key(&root) && !def.contains_key(&root) {
            allocate(
                root,
                root_t.nbytes(),
                &mut free,
                &mut cursor,
                &mut max_end,
                &mut planned,
            );
        }
    }

    // Birth and expiry indices: node index -> roots whose lifetime starts/ends there.
    let mut defs_at: BTreeMap<usize, Vec<TensorId>> = BTreeMap::new();
    for (&root, &start) in &def {
        defs_at.entry(start).or_default().push(root);
    }
    let mut expiry: BTreeMap<usize, Vec<TensorId>> = BTreeMap::new();
    for (&root, &use_end) in &last_use {
        expiry.entry(use_end).or_default().push(root);
    }

    for (index, &_node_id) in graph.nodes.iter().enumerate() {
        if let Some(born) = defs_at.get(&index) {
            for &out_root in born {
                let root_t = &tensors[out_root];
                if root_t.data_offset.is_none() && !planned.contains_key(&out_root) {
                    allocate(
                        out_root,
                        root_t.nbytes(),
                        &mut free,
                        &mut cursor,
                        &mut max_end,
                        &mut planned,
                    );
                }
            }
        }
        // Free blocks that die at this node (after its output allocation so
        // outputs never alias this node's own inputs).
        if let Some(dead) = expiry.get(&index) {
            for root in dead {
                if let Some(&offset) = planned.get(root) {
                    let size = align_up(tensors[*root].nbytes());
                    free.push((offset, size));
                }
            }
        }
    }

    // Final logical offsets for every needed tensor (views resolved).
    let mut bindings = BTreeMap::new();
    for tensor_id in needed {
        let t = &tensors[tensor_id];
        let (root, view_extra) = resolve_root(tensors, tensor_id)?;
        let root_t = &tensors[root];
        let root_offset = if let Some(offset) = root_t.data_offset {
            offset
        } else if let Some(&offset) = planned.get(&root) {
            offset
        } else {
            return Err(LlamaError::format(format!(
                "tensor '{}' has no planned storage",
                t.name().unwrap_or("<unnamed>")
            )));
        };
        bindings.insert(tensor_id, root_offset + view_extra);
    }

    Ok(GraphPlan {
        nodes,
        bindings,
        required_size: align_up(max_end),
        moe_scratch_bytes,
        fused_mmvq,
        fused_rms,
        fused_unary,
        fused_ssm,
        fused_gdn_state,
        fused_moe_router,
        fused_moe_swiglu,
        plan_ms: started.elapsed().as_secs_f64() * 1e3,
        options,
    })
}

fn align_up(v: usize) -> usize {
    (v + 63) & !63
}

// ---------------------------------------------------------------------------
// Compiled graph + execution
// ---------------------------------------------------------------------------

struct ArenaRef {
    ro_dev: *mut c_void,
    ro_split: usize,
    main_dev: *mut c_void,
    main_size: usize,
    _keep: Rc<DeviceState>,
}

impl ArenaRef {
    fn ptr_at(&self, offset: usize, len: usize) -> Result<*mut c_void> {
        if offset < self.ro_split {
            if offset + len > self.ro_split {
                return Err(LlamaError::format(
                    "device range straddles the read-only weight region",
                ));
            }
            Ok(unsafe { (self.ro_dev as *mut u8).add(offset) } as *mut c_void)
        } else {
            let rel = offset - self.ro_split;
            if rel + len > self.main_size {
                return Err(LlamaError::format(format!(
                    "device range [{}..+{}) exceeds arena size {}",
                    offset, len, self.main_size
                )));
            }
            Ok(unsafe { (self.main_dev as *mut u8).add(rel) } as *mut c_void)
        }
    }
}

/// A graph compiled once and executed many times, without the hybrid-decode
/// machinery: the model owns the `Context`, hands in one plain ggml `Graph`,
/// writes its inputs and reads its outputs by `TensorId`.
///
/// Deliberately mirrors `MetalGraphSession::execute` so a device-neutral model
/// (BS-RoFormer today) is one enum away from running on either store.
pub(super) struct RawSession {
    state: Rc<DeviceState>,
    // Owns the device allocations; `arena` below is the borrowed view the
    // dispatcher resolves offsets against. Field order matters for drop: the
    // view's `_keep` clone must not be the last reference.
    _arena: Rc<Arena>,
    arena: ArenaRef,
    plan: GraphPlan,
}

impl RawSession {
    pub(super) fn execute(
        &self,
        ctx: &Context,
        writes: &[(TensorId, &[u8])],
        wanted: &[TensorId],
    ) -> Result<BTreeMap<TensorId, Vec<u8>>> {
        let view = ExecView {
            state: &self.state,
            arena: &self.arena,
            ctx,
            plan: &self.plan,
        };
        view.run_borrowed(writes, wanted)
    }

    pub(super) fn device_bytes(&self) -> usize {
        self.arena.ro_split + self.arena.main_size
    }

    pub(super) fn node_count(&self) -> usize {
        self.plan.nodes.len()
    }
}

/// Byte offsets of the sampler's scratch, laid out once per call.
struct SamplerLayout {
    w: usize,
    cmax: usize,
    csum: usize,
    /// The inputs, one contiguous block in the same order on both sides:
    /// temperatures, logit-row map, penalty offsets, tokens, values.
    inputs: usize,
    input_bytes: usize,
    out: usize,
    out_stride: usize,
    device_bytes: usize,
}

fn align_256(bytes: usize) -> usize {
    bytes.next_multiple_of(256)
}

/// Hand back the rows of a device logits tensor as `readout` asks.
///
/// Weighed rows go through `llm_ops::sample_weigh` (one launch for all of them)
/// and come back as their heaviest tokens; a row whose nucleus reaches past
/// those, by the reference's own test, also brings every weight back. Raw rows
/// are copied as they are. Everything is queued behind the forward and the
/// host waits once.
fn read_rows(
    state: &DeviceState,
    logits: *const c_void,
    vocab: usize,
    stride: usize,
    readout: &[RowReadout],
) -> Result<Vec<RowOut>> {
    let stream = state.stream;
    let weighed: Vec<(usize, &crate::sampler::WeighSpec)> = readout
        .iter()
        .enumerate()
        .filter_map(|(row, out)| match out {
            RowReadout::Weights(spec) => Some((row, spec)),
            RowReadout::Logits => None,
        })
        .collect();
    let raw: Vec<usize> = readout
        .iter()
        .enumerate()
        .filter_map(|(row, out)| matches!(out, RowReadout::Logits).then_some(row))
        .collect();
    let n = weighed.len();
    let nchunks = vocab.div_ceil(WEIGH_CHUNK);
    let cap = WEIGH_CANDIDATES.min(vocab);
    let penalties: usize = weighed.iter().map(|(_, spec)| spec.penalties.len()).sum();
    let out_stride = 16 + 8 * WEIGH_CANDIDATES;
    let mut cursor = 0usize;
    let mut take = |bytes: usize| {
        let at = cursor;
        cursor = align_256(cursor + bytes);
        at
    };
    let w = take(n * vocab * 4);
    let cmax = take(n * nchunks * 4);
    let csum = take(n * nchunks * 4);
    let input_bytes = 4 * (n + n + (n + 1) + 2 * penalties);
    let inputs = take(input_bytes);
    let out = take(n * out_stride);
    let layout = SamplerLayout {
        w,
        cmax,
        csum,
        inputs,
        input_bytes,
        out,
        out_stride,
        device_bytes: cursor,
    };
    let raw_bytes = raw.len() * vocab * 4;
    let host_out = align_256(layout.input_bytes);
    let host_raw = align_256(host_out + n * out_stride);
    let pinned = state
        .sampler_host
        .borrow_mut()
        .ensure((host_raw + raw_bytes).max(1), stream, "sampler host staging")?;
    let device = if n > 0 {
        state
            .sampler_dev
            .borrow_mut()
            .ensure(layout.device_bytes, "sampler device scratch")? as *mut u8
    } else {
        std::ptr::null_mut()
    };
    unsafe {
        if n > 0 {
            // Inputs: temperatures, row map, CSR offsets, tokens, values.
            let mut words: Vec<u32> = Vec::with_capacity(layout.input_bytes / 4);
            words.extend(weighed.iter().map(|(_, spec)| spec.temperature.to_bits()));
            words.extend(weighed.iter().map(|&(row, _)| row as u32));
            let mut offset = 0u32;
            words.push(0);
            for (_, spec) in &weighed {
                offset += spec.penalties.len() as u32;
                words.push(offset);
            }
            for (_, spec) in &weighed {
                words.extend(spec.penalties.iter().map(|&(token, _)| token));
            }
            for (_, spec) in &weighed {
                words.extend(spec.penalties.iter().map(|&(_, value)| value.to_bits()));
            }
            debug_assert_eq!(words.len() * 4, layout.input_bytes);
            std::ptr::copy_nonoverlapping(
                words.as_ptr() as *const u8,
                pinned,
                layout.input_bytes,
            );
            check(
                cudaMemcpyAsync(
                    device.add(layout.inputs) as *mut c_void,
                    pinned as *const c_void,
                    layout.input_bytes,
                    CUDA_MEMCPY_HOST_TO_DEVICE,
                    stream,
                ),
                "sampler inputs",
            )?;
            let temps = device.add(layout.inputs) as *const f32;
            let row_idx = temps.add(n) as *const i32;
            let pen_off = row_idx.add(n);
            let pen_tok = pen_off.add(n + 1) as *const u32;
            let pen_val = pen_tok.add(penalties) as *const f32;
            check(
                sample_weigh(
                    logits,
                    stride,
                    row_idx,
                    vocab as i32,
                    n as i32,
                    pen_off,
                    pen_tok,
                    pen_val,
                    temps,
                    device.add(layout.w) as *mut f32,
                    vocab,
                    device.add(layout.cmax) as *mut f32,
                    device.add(layout.csum) as *mut f32,
                    cap as i32,
                    device.add(layout.out) as *mut c_void,
                    layout.out_stride,
                    stream,
                ),
                "sampler weighing",
            )?;
            check(
                cudaMemcpyAsync(
                    pinned.add(host_out) as *mut c_void,
                    device.add(layout.out) as *const c_void,
                    n * out_stride,
                    CUDA_MEMCPY_DEVICE_TO_HOST,
                    stream,
                ),
                "sampler readback",
            )?;
        }
        for (index, &row) in raw.iter().enumerate() {
            check(
                cudaMemcpyAsync(
                    pinned.add(host_raw + index * vocab * 4) as *mut c_void,
                    (logits as *const u8).add(row * stride * 4) as *const c_void,
                    vocab * 4,
                    CUDA_MEMCPY_DEVICE_TO_HOST,
                    stream,
                ),
                "logit row readback",
            )?;
        }
        check(cudaStreamSynchronize(stream), "sampled rows sync")?;
    }
    let mut outs: Vec<Option<RowOut>> = (0..readout.len()).map(|_| None).collect();
    let mut wide: Vec<(usize, usize)> = Vec::new();
    for (k, &(row, spec)) in weighed.iter().enumerate() {
        let record = unsafe { std::slice::from_raw_parts(pinned.add(host_out + k * out_stride), out_stride) };
        let word = |at: usize| u32::from_le_bytes([record[at], record[at + 1], record[at + 2], record[at + 3]]);
        let sum = f32::from_bits(word(0));
        let max = f32::from_bits(word(4));
        let count = word(8) as usize;
        if !max.is_finite() {
            return Err(LlamaError::format("logits contain no finite value"));
        }
        if count != cap {
            return Err(LlamaError::format(format!(
                "the device weighed {count} candidates where {cap} were asked for"
            )));
        }
        let top: Vec<(u32, f32)> = (0..count)
            .map(|j| {
                let at = 16 + 8 * j;
                let key = u64::from_le_bytes(record[at..at + 8].try_into().expect("8 bytes"));
                (u32::MAX - key as u32, f32::from_bits((key >> 32) as u32))
            })
            .collect();
        if needs_all(&top, sum, vocab, spec) {
            wide.push((k, row));
        }
        outs[row] = Some(RowOut::Weights(RowWeights {
            vocab,
            sum,
            top,
            all: None,
        }));
    }
    for (index, &row) in raw.iter().enumerate() {
        let bytes = unsafe { std::slice::from_raw_parts(pinned.add(host_raw + index * vocab * 4), vocab * 4) };
        let values = bytes
            .chunks_exact(4)
            .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
            .collect();
        outs[row] = Some(RowOut::Logits(values));
    }
    if !wide.is_empty() {
        // The nucleus reaches past the candidates: fetch these rows' weights
        // exactly, from the scratch the weighing just wrote.
        let bytes = wide.len() * vocab * 4;
        let pinned = state
            .sampler_host
            .borrow_mut()
            .ensure(bytes, stream, "sampler wide rows")?;
        unsafe {
            for (index, &(k, _)) in wide.iter().enumerate() {
                check(
                    cudaMemcpyAsync(
                        pinned.add(index * vocab * 4) as *mut c_void,
                        device.add(layout.w + k * vocab * 4) as *const c_void,
                        vocab * 4,
                        CUDA_MEMCPY_DEVICE_TO_HOST,
                        stream,
                    ),
                    "sampler wide row",
                )?;
            }
            check(cudaStreamSynchronize(stream), "sampler wide rows sync")?;
        }
        for (index, &(_, row)) in wide.iter().enumerate() {
            let bytes = unsafe { std::slice::from_raw_parts(pinned.add(index * vocab * 4), vocab * 4) };
            let all = bytes
                .chunks_exact(4)
                .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
                .collect();
            if let Some(RowOut::Weights(weights)) = outs[row].as_mut() {
                weights.all = Some(all);
            }
        }
    }
    outs.into_iter()
        .map(|out| out.ok_or_else(|| LlamaError::format("a sampled row was not read back")))
        .collect()
}

pub(super) struct Compiled {
    state: Rc<DeviceState>,
    arena: ArenaRef,
    spec: HybridDecodeSpec,
    ctx: Context,
    decode: HybridDecodeGraph,
    qsa_bounds: Option<TensorId>,
    plan: GraphPlan,
    graph_exec: RefCell<Option<CudaGraphExec>>,
    /// The scratch epoch `graph_exec` was captured at. The scratch buffers are
    /// shared with every other `Compiled` on the same `DeviceState` and their
    /// pointers are baked into the capture, so a capture from before a scratch
    /// realloc must never be replayed. Meaningless while `graph_exec` is None.
    graph_scratch_epoch: Cell<(ScratchEpoch, ScratchEpoch)>,
    graph_disabled: Cell<bool>,
    // ggml-cuda.cu:4125-4133: first matching call is eager so cuBLAS can
    // allocate workspace; the next identical call is captured.
    graph_warmup: Cell<bool>,
}

impl Compiled {
    fn input_writes(
        &self, input: LogitsProbeInput<'_>, layout: &HybridDecodeBatchLayout,
    ) -> Result<Vec<(TensorId, Vec<u8>)>> {
        validate_hybrid_decode_layout(&self.ctx, &self.spec, &self.decode, layout)?;
        let mut writes = build_hybrid_decode_writes(&self.ctx, &self.spec, &self.decode, input, layout)?;
        if let Some(bounds) = self.qsa_bounds {
            let base = i32::try_from(self.decode.attention_cache_views[0].graph_key_base)
                .map_err(|_| LlamaError::format("QSA window base exceeds i32"))?;
            let n = layout.attention_write_indices.len();
            let mut rows = Vec::with_capacity(n * 8);
            for &row in layout.attention_write_indices.iter().chain(&layout.attention_key_lower_bounds) {
                if row < base { return Err(LlamaError::format("QSA row below attention window")) }
                rows.extend_from_slice(&(row - base).to_le_bytes());
            }
            if layout.attention_key_lower_bounds.is_empty() {
                rows.resize(n * 8, 0);
            }
            if rows.len() != self.ctx.tensors()[bounds].nbytes() {
                return Err(LlamaError::format("QSA window bounds length mismatch"));
            }
            writes.push((bounds, rows));
        }
        Ok(writes)
    }

    pub(super) fn decode(&self) -> &HybridDecodeGraph {
        &self.decode
    }

    pub(super) fn execute(
        &mut self,
        input: LogitsProbeInput<'_>,
        layout: &HybridDecodeBatchLayout,
        capture_hidden: bool,
        skip_logits_readback: bool,
    ) -> Result<HybridDecodeRun> {
        let split = host_split_enabled();
        let t_wall = split.then(Instant::now);
        let t_pre = split.then(Instant::now);
        let writes = self.input_writes(input, layout)?;
        let host_pre_ms = t_pre
            .map(|start| start.elapsed().as_secs_f64() * 1e3)
            .unwrap_or(0.0);
        let write_bytes: u64 = writes.iter().map(|(_, bytes)| bytes.len() as u64).sum();

        let view = ExecView {
            state: &self.state,
            arena: &self.arena,
            ctx: &self.ctx,
            plan: &self.plan,
        };
        let mut wanted = vec![self.decode.result_logits];
        if capture_hidden {
            wanted.push(self.decode.result_hidden);
        }
        let skip_logits = !capture_hidden && skip_logits_readback;
        let wanted_read = if skip_logits { &[][..] } else { wanted.as_slice() };
        let outputs = if self.graph_disabled.get() {
            view.run(&writes, wanted_read)?
        } else {
            Self::execute_with_graph(self, &view, &writes, Some(wanted_read))?
        };

        if skip_logits {
            if split {
                let wall_ms = t_wall
                    .map(|start| start.elapsed().as_secs_f64() * 1e3)
                    .unwrap_or(0.0);
                HOST_SPLIT.with(|slot| {
                    let mut acc = slot.borrow_mut();
                    acc.tokens += 1;
                    acc.write_bytes += write_bytes;
                    acc.host_pre_ms += host_pre_ms;
                    acc.wall_ms += wall_ms;
                });
            }
            return Ok(HybridDecodeRun {
                hidden: Vec::new(),
                logits: Vec::new(),
                n_tokens: layout.positions.len().max(1),
                hidden_size: 0,
                vocab_size: 0,
                selected_experts: Vec::new(),
            });
        }

        let output_config = if capture_hidden {
            HybridDecodeOutputConfig::FULL
        } else {
            HybridDecodeOutputConfig::LOGITS_ONLY
        };
        let t_collect = split.then(Instant::now);
        let run = collect_hybrid_decode_run(&self.ctx, &self.decode, output_config, &outputs)?;
        if split {
            let host_collect_ms = t_collect
                .map(|start| start.elapsed().as_secs_f64() * 1e3)
                .unwrap_or(0.0);
            let wall_ms = t_wall
                .map(|start| start.elapsed().as_secs_f64() * 1e3)
                .unwrap_or(0.0);
            HOST_SPLIT.with(|slot| {
                let mut acc = slot.borrow_mut();
                acc.tokens += 1;
                acc.write_bytes += write_bytes;
                acc.host_pre_ms += host_pre_ms;
                acc.host_collect_ms += host_collect_ms;
                acc.wall_ms += wall_ms;
            });
        }
        Ok(run)
    }

    /// Run the graph and hand back its output rows as `readout` asks: raw
    /// logits, or weighed for the sampler on the device. One stream sync for
    /// the lot, after the weighing.
    pub(super) fn execute_rows(
        &mut self,
        input: LogitsProbeInput<'_>,
        layout: &HybridDecodeBatchLayout,
        readout: &[RowReadout],
    ) -> Result<Vec<RowOut>> {
        let writes = self.input_writes(input, layout)?;
        let view = ExecView {
            state: &self.state,
            arena: &self.arena,
            ctx: &self.ctx,
            plan: &self.plan,
        };
        if self.graph_disabled.get() {
            view.write_inputs(&writes)?;
            view.dispatch_all()?;
        } else {
            Self::execute_with_graph(self, &view, &writes, None)?;
        }
        let logits = view.tensor(self.decode.result_logits)?;
        if logits.desc.ty != TensorType::F32
            || logits.nb[0] != 4
            || logits.nb[1] % 4 != 0
            || logits.ne[2] != 1
            || logits.ne[3] != 1
        {
            return Err(LlamaError::format("sampled rows need f32 logits rows of contiguous floats"));
        }
        let vocab = usize::try_from(logits.ne[0])
            .map_err(|_| LlamaError::format("logit row width does not fit in usize"))?;
        let rows = usize::try_from(logits.ne[1])
            .map_err(|_| LlamaError::format("logit row count does not fit in usize"))?;
        let stride = logits.nb[1] / 4;
        if readout.len() != rows {
            return Err(LlamaError::format(format!(
                "{} row readouts for a forward of {rows} logit rows",
                readout.len()
            )));
        }
        let base = view.ptr_of(self.decode.result_logits)?;
        read_rows(&self.state, base, vocab, stride, readout)
    }

    /// Run the graph through its capture. With `wanted`, those tensors are
    /// read back; with `None`, nothing is read back and the host does not
    /// wait for the device.
    fn execute_with_graph(
        &self,
        view: &ExecView<'_>,
        writes: &[(TensorId, Vec<u8>)],
        wanted: Option<&[TensorId]>,
    ) -> Result<BTreeMap<TensorId, Vec<u8>>> {
        let split = host_split_enabled();
        let ev0 = self.state.split_ev0.get();
        let ev1 = self.state.split_ev1.get();
        let ev2 = self.state.split_ev2.get();
        let can_events = split && !ev0.is_null() && !ev1.is_null() && !ev2.is_null();
        let t_h2d = split.then(Instant::now);
        view.write_inputs(writes)?;
        let host_h2d_ms = t_h2d
            .map(|start| start.elapsed().as_secs_f64() * 1e3)
            .unwrap_or(0.0);
        self.state
            .scratch_acts
            .borrow_mut()
            .ensure(
                act_scratch_bytes(self.state.features.sm_count, CudaScratchSpec::default())
                    .max(self.plan.moe_scratch_bytes),
                "graph act scratch",
            )?;
        self.state
            .scratch_weights
            .borrow_mut()
            .ensure(GRAPH_WEIGHT_SCRATCH, "graph weight scratch")?;
        let stream = self.state.stream;

        // The scratch buffers are shared by every compiled shape on this
        // device state, but a captured CUDA graph is per-shape and has their
        // pointers baked in. If any other shape grew a scratch buffer since
        // this graph was captured, the pointers in it were freed — replaying
        // would read (and write) released device memory, silently. Throw the
        // capture away instead; the branch below re-captures it against the
        // live pointers on this very call.
        let scratch_epoch = self.state.scratch_epoch();
        let captured_at = self.graph_scratch_epoch.get();
        let stale_capture = {
            let guard = self.graph_exec.borrow();
            guard.is_some()
                && (scratch_epoch.0.is_stale(captured_at.0)
                    || scratch_epoch.1.is_stale(captured_at.1))
        };
        if stale_capture {
            // Nothing may still be reading the old capture when it is
            // destroyed, and the re-capture below dispatches on this stream.
            check(
                unsafe { cudaStreamSynchronize(stream) },
                "graph recapture drain",
            )?;
            *self.graph_exec.borrow_mut() = None;
            eprintln!(
                "cuda.graph: device scratch moved since capture; re-capturing this shape"
            );
        }
        let t_launch = split.then(Instant::now);
        let replayed = {
            let guard = self.graph_exec.borrow();
            if let Some(exec) = guard.as_ref() {
                if can_events {
                    check(
                        unsafe { cudaEventRecord(ev0, stream) },
                        "host split ev0",
                    )?;
                }
                exec.launch(stream)
                    .map_err(|err| LlamaError::format(format!("cuda graph launch: {err}")))?;
                if can_events {
                    check(
                        unsafe { cudaEventRecord(ev1, stream) },
                        "host split ev1",
                    )?;
                }
                true
            } else {
                false
            }
        };
        let host_launch_cpu_ms = t_launch
            .map(|start| start.elapsed().as_secs_f64() * 1e3)
            .unwrap_or(0.0);
        if !replayed {
            // ggml-cuda.cu:4125-4133: first call after compile is eager.
            if !self.graph_warmup.get() {
                view.dispatch_all()?;
                self.graph_warmup.set(true);
            } else {
                // last_q81 reuse is CPU-side; a leftover hit from the warmup
                // token would omit quantize from the captured graph.
                self.state.last_q81_src.set(std::ptr::null());
                self.state.last_q81_k.set(0);
                self.state.last_q81_m.set(0);
                begin_stream_capture(stream, CUDA_STREAM_CAPTURE_MODE_RELAXED)
                    .map_err(|err| LlamaError::format(format!("cuda graph begin capture: {err}")))?;
                // Refuses a scratch realloc for as long as the capture is open
                // (see `Scratch::ensure`); cleared on every exit path.
                let capture_guard = GraphCaptureGuard::open();
                let dispatch = view.dispatch_all();
                if let Err(err) = dispatch {
                    let _ = end_stream_capture(stream);
                    return Err(err);
                }
                let capture = end_stream_capture(stream);
                drop(capture_guard);
                match capture.and_then(makepad_ai_cuda::CudaGraph::instantiate) {
                    Ok(exec) => {
                        exec.launch(stream).map_err(|err| {
                            LlamaError::format(format!("cuda graph first launch: {err}"))
                        })?;
                        let launched = self
                            .plan
                            .nodes
                            .iter()
                            .filter(|node| !matches!(node.kernel, KernelSel::Skip))
                            .count();
                        let mut extras: BTreeMap<String, usize> = BTreeMap::new();
                        for node in &self.plan.nodes {
                            match node.kernel {
                                KernelSel::Skip => {}
                                KernelSel::CopyStrided
                                | KernelSel::CopyViewTo
                                | KernelSel::SetRows { .. }
                                | KernelSel::SetRowsQ8
                                | KernelSel::SetRowsFp8 { .. }
                                | KernelSel::DequantQ8
                                | KernelSel::Unary(_)
                                | KernelSel::Glu(_)
                                | KernelSel::Norm { .. }
                                | KernelSel::LayerNorm
                                | KernelSel::UpscaleBilinear { .. }
                                | KernelSel::UpscaleNearest
                                | KernelSel::Concat
                                | KernelSel::GetRowsF32
                                | KernelSel::GetRowsQuant(_) => {
                                    *extras.entry(format!("{:?}", node.kernel)).or_default() += 1;
                                }
                                _ => {}
                            }
                        }
                        let mut glu_prev = Vec::new();
                        for (index, node) in self.plan.nodes.iter().enumerate() {
                            if !matches!(node.kernel, KernelSel::Glu(_)) || glu_prev.len() >= 4 {
                                continue;
                            }
                            let prev: Vec<String> = self.plan.nodes[..index]
                                .iter()
                                .rev()
                                .filter(|n| !matches!(n.kernel, KernelSel::Skip))
                                .take(2)
                                .map(|n| format!("{:?}", n.kernel))
                                .collect();
                            glu_prev.push(prev);
                        }
                        eprintln!(
                            "cuda.graph: captured launched={} plan_nodes={} \
                             fused_mmvq={} fused_rms={} fused_unary={} fused_ssm={} \
                             fused_gdn_state={} fused_moe_router={} fused_moe_swiglu={} \
                             plan_ms={:.1} extras={:?} glu_prev={:?}",
                            launched,
                            self.plan.nodes.len(),
                            self.plan.fused_mmvq,
                            self.plan.fused_rms,
                            self.plan.fused_unary,
                            self.plan.fused_ssm,
                            self.plan.fused_gdn_state,
                            self.plan.fused_moe_router,
                            self.plan.fused_moe_swiglu,
                            self.plan.plan_ms,
                            extras,
                            glu_prev
                        );
                        // Record which scratch pointers this capture baked in,
                        // so a later realloc by another shape invalidates it.
                        self.graph_scratch_epoch.set(self.state.scratch_epoch());
                        *self.graph_exec.borrow_mut() = Some(exec);
                    }
                    Err(err) => {
                        eprintln!("cuda.graph: capture failed ({err}); staying on eager dispatch");
                        self.graph_disabled.set(true);
                        view.dispatch_all()?;
                    }
                }
            }
        }
        let Some(wanted) = wanted else {
            return Ok(BTreeMap::new());
        };
        let after_copy = if can_events && replayed {
            Some(ev2)
        } else {
            None
        };
        let outputs = view.read_outputs(wanted, after_copy)?;
        if can_events && replayed {
            let mut graph_ms = 0.0f32;
            let mut d2h_ms = 0.0f32;
            check(
                unsafe { cudaEventElapsedTime(&mut graph_ms, ev0, ev1) },
                "host split graph elapsed",
            )?;
            check(
                unsafe { cudaEventElapsedTime(&mut d2h_ms, ev1, ev2) },
                "host split d2h elapsed",
            )?;
            HOST_SPLIT.with(|slot| {
                let mut acc = slot.borrow_mut();
                acc.host_h2d_ms += host_h2d_ms;
                acc.host_launch_cpu_ms += host_launch_cpu_ms;
                acc.gpu_graph_ms += f64::from(graph_ms);
                acc.gpu_d2h_ms += f64::from(d2h_ms);
            });
        }
        Ok(outputs)
    }
}

/// Borrowed execution view shared by the session path and the raw-graph
/// test path — one dispatch implementation, byte-identical behavior.
struct ExecView<'a> {
    state: &'a DeviceState,
    arena: &'a ArenaRef,
    ctx: &'a Context,
    plan: &'a GraphPlan,
}

impl ExecView<'_> {
    fn write_inputs(&self, writes: &[(TensorId, Vec<u8>)]) -> Result<()> {
        let borrowed: Vec<(TensorId, &[u8])> = writes
            .iter()
            .map(|(tensor_id, bytes)| (*tensor_id, bytes.as_slice()))
            .collect();
        self.write_inputs_borrowed(&borrowed)
    }

    /// The owning form above exists for the hybrid-decode path, whose writes
    /// are built into fresh `Vec`s anyway. Graph inputs that already live in a
    /// caller-owned buffer (a whole chunk spectrum, tens of MB per execution)
    /// take this one and are staged straight into pinned memory.
    fn write_inputs_borrowed(&self, writes: &[(TensorId, &[u8])]) -> Result<()> {
        let stream = self.state.stream;
        let total: usize = writes.iter().map(|(_, bytes)| bytes.len()).sum();
        if total == 0 {
            return Ok(());
        }
        // llama.cpp host inputs live in cudaMallocHost buffers
        // (ggml-cuda.cu:1147). Pageable Vec H2D is a WDDM bounce; stage
        // through the same pinned host scratch used for logits D2H.
        let pinned = self
            .state
            .scratch_host
            .borrow_mut()
            .ensure(total, stream, "pinned input host")?;
        unsafe {
            // The same pinned buffer carried the previous step's staged
            // inputs / logits; overwriting it is only safe once every queued
            // copy that touches it has drained. read_outputs syncs on the
            // paths that read logits, but not every execute reads outputs —
            // pay the (idle-stream, ~µs) sync unconditionally.
            check(cudaStreamSynchronize(stream), "pinned stage drain")?;
            let mut cursor = 0usize;
            for (_, bytes) in writes {
                if !bytes.is_empty() {
                    std::ptr::copy_nonoverlapping(
                        bytes.as_ptr(),
                        pinned.add(cursor),
                        bytes.len(),
                    );
                    cursor += bytes.len();
                }
            }
            cursor = 0;
            for (tensor_id, bytes) in writes {
                if bytes.is_empty() {
                    continue;
                }
                let offset = self.binding(*tensor_id)?;
                check(
                    cudaMemcpyAsync(
                        self.arena.ptr_at(offset, bytes.len())?,
                        pinned.add(cursor) as *const c_void,
                        bytes.len(),
                        CUDA_MEMCPY_HOST_TO_DEVICE,
                        stream,
                    ),
                    "input write",
                )?;
                cursor += bytes.len();
            }
        }
        Ok(())
    }

    fn dispatch_all(&self) -> Result<()> {
        // The q8_1 activation reuse below is keyed on a raw DEVICE ADDRESS plus
        // (k, m). That is exactly right inside one graph — the fused gate/up
        // pair reads the same activations twice — but across graph executions
        // the allocator hands out the same address again with the same shape
        // while the contents have changed, and the stale quantization is then
        // reused. (Found by the IQ canary: two weight types whose row byte
        // size happens to match put their activations at the same address, and
        // the second matmul silently consumed the first one's activations.)
        // The capture path already clears it at line ~2190; clear it here so
        // the eager path cannot carry a hit across an execution boundary.
        self.state.last_q81_src.set(std::ptr::null());
        self.state.last_q81_k.set(0);
        self.state.last_q81_m.set(0);
        for index in 0..self.plan.nodes.len() {
            self.dispatch_node(index)
                .map_err(|err| LlamaError::format(format!("node {index}: {err:?}")))?;
        }
        Ok(())
    }

    fn read_outputs(
        &self,
        wanted: &[TensorId],
        after_copy: Option<CudaEvent>,
    ) -> Result<BTreeMap<TensorId, Vec<u8>>> {
        let stream = self.state.stream;
        let mut outputs: BTreeMap<TensorId, Vec<u8>> = BTreeMap::new();
        let total: usize = wanted
            .iter()
            .map(|&tensor_id| {
                self.ctx
                    .tensor(tensor_id)
                    .map(|t| t.nbytes())
                    .unwrap_or(0)
            })
            .sum();
        let pinned = self
            .state
            .scratch_host
            .borrow_mut()
            .ensure(total.max(1), stream, "pinned logits host")?;
        unsafe {
            let mut cursor = 0usize;
            for &tensor_id in wanted {
                let t = self
                    .ctx
                    .tensor(tensor_id)
                    .ok_or_else(|| LlamaError::format("invalid output tensor"))?;
                let len = t.nbytes();
                let offset = self.binding(tensor_id)?;
                check(
                    cudaMemcpyAsync(
                        pinned.add(cursor) as *mut c_void,
                        self.arena.ptr_at(offset, len)?,
                        len,
                        CUDA_MEMCPY_DEVICE_TO_HOST,
                        stream,
                    ),
                    "output read",
                )?;
                cursor += len;
            }
            if let Some(event) = after_copy {
                check(cudaEventRecord(event, stream), "host split ev2")?;
            }
            check(cudaStreamSynchronize(stream), "execute sync")?;
            cursor = 0;
            for &tensor_id in wanted {
                let t = self
                    .ctx
                    .tensor(tensor_id)
                    .ok_or_else(|| LlamaError::format("invalid output tensor"))?;
                let len = t.nbytes();
                let mut host = Vec::with_capacity(len);
                if len > 0 {
                    std::ptr::copy_nonoverlapping(pinned.add(cursor), host.as_mut_ptr(), len);
                    host.set_len(len);
                }
                outputs.insert(tensor_id, host);
                cursor += len;
            }
        }
        Ok(outputs)
    }

    fn run(
        &self,
        writes: &[(TensorId, Vec<u8>)],
        wanted: &[TensorId],
    ) -> Result<BTreeMap<TensorId, Vec<u8>>> {
        let borrowed: Vec<(TensorId, &[u8])> = writes
            .iter()
            .map(|(tensor_id, bytes)| (*tensor_id, bytes.as_slice()))
            .collect();
        self.run_borrowed(&borrowed, wanted)
    }

    fn run_borrowed(
        &self,
        writes: &[(TensorId, &[u8])],
        wanted: &[TensorId],
    ) -> Result<BTreeMap<TensorId, Vec<u8>>> {
        self.write_inputs_borrowed(writes)?;
        if self.plan.moe_scratch_bytes > 0 {
            self.state
                .scratch_acts
                .borrow_mut()
                .ensure(self.plan.moe_scratch_bytes, "moe act scratch")?;
        }
        for index in 0..self.plan.nodes.len() {
            self.dispatch_node(index)
                .map_err(|err| LlamaError::format(format!("node {index}: {err:?}")))?;
        }
        self.read_outputs(wanted, None)
    }

    fn binding(&self, tensor_id: TensorId) -> Result<usize> {
        self.plan.bindings.get(&tensor_id).copied().ok_or_else(|| {
            LlamaError::format(format!("tensor {tensor_id} has no device binding"))
        })
    }

    fn tensor(&self, id: TensorId) -> Result<&Tensor> {
        self.ctx
            .tensor(id)
            .ok_or_else(|| LlamaError::format(format!("invalid tensor id {id}")))
    }

    fn src_id(&self, t: &Tensor, index: usize) -> Result<TensorId> {
        t.src[index]
            .ok_or_else(|| LlamaError::format(format!("node is missing src{index}")))
    }

    fn ptr_of(&self, id: TensorId) -> Result<*mut c_void> {
        let t = self.tensor(id)?;
        let len = t.nbytes();
        self.arena.ptr_at(self.binding(id)?, len)
    }

    fn dispatch_node(&self, index: usize) -> Result<()> {
        let PlannedNode { node_id, kernel } = self.plan.nodes[index];
        if !keeps_quantized_activations(kernel) {
            self.forget_quantized_activations();
        }
        self.dispatch_kernel(node_id, kernel)?;
        // A mat-vec that keeps them can still land on their source once the
        // planner has freed it: a fused FFN's output often takes the block of
        // the activations it just read.
        if !matches!(kernel, KernelSel::Skip) {
            let src = self.state.last_q81_src.get() as usize;
            let src_end = src + self.state.last_q81_k.get() * self.state.last_q81_m.get() * 4;
            let dst = self.ptr_of(node_id)? as usize;
            if dst < src_end && src < dst + self.tensor(node_id)?.nbytes() {
                self.forget_quantized_activations();
            }
        }
        Ok(())
    }

    fn forget_quantized_activations(&self) {
        self.state.last_q81_src.set(std::ptr::null());
        self.state.last_q81_k.set(0);
        self.state.last_q81_m.set(0);
    }

    fn dispatch_kernel(&self, node_id: TensorId, kernel: KernelSel) -> Result<()> {
        let stream = self.state.stream;
        let t = self.tensor(node_id)?.clone();
        let tensors = self.ctx.tensors();

        match kernel {
            KernelSel::Skip => Ok(()),
            KernelSel::CastContiguous { src_type, dst_type } => check(unsafe {
                cast_contiguous(src_type, dst_type, self.ptr_of(self.src_id(&t, 0)?)?,
                    self.ptr_of(node_id)?, t.nelements() as usize, stream)
            }, "cast_contiguous"),
            KernelSel::CopyStrided | KernelSel::CopyViewTo => {
                let (s, src_ptr) = if matches!(kernel, KernelSel::CopyViewTo) {
                    let mid_id = self.src_id(&t, 0)?;
                    let mid = &tensors[mid_id];
                    // CONT+SET_ROWS: skip the CONT and copy the view
                    // (qwen35.cpp:276). S-state SET_ROWS src is already
                    // the view (qwen35.cpp:346).
                    let src_id = match mid.op {
                        Op::Cont | Op::Cpy | Op::Dup => mid.src[0].ok_or_else(|| {
                            LlamaError::format("fused cpy missing view source")
                        })?,
                        _ => mid_id,
                    };
                    (&tensors[src_id], self.ptr_of(src_id)?)
                } else {
                    let s_id = self.src_id(&t, 0)?;
                    (&tensors[s_id], self.ptr_of(s_id)?)
                };
                let dst_ptr = self.ptr_of(node_id)?;
                let label = if matches!(kernel, KernelSel::CopyViewTo) {
                    "copy_view_to"
                } else {
                    "copy_strided"
                };
                // llama.cpp cpy.cu:410-418: same-type contiguous -> memcpy.
                if s.desc.ty == t.desc.ty && s.is_contiguous() && t.is_contiguous() {
                    let bytes = s.nbytes();
                    if bytes != t.nbytes() {
                        return Err(LlamaError::format(format!(
                            "{label}: contiguous cpy size mismatch {bytes} vs {}",
                            t.nbytes()
                        )));
                    }
                    return check(
                        unsafe {
                            cudaMemcpyAsync(
                                dst_ptr,
                                src_ptr,
                                bytes,
                                CUDA_MEMCPY_DEVICE_TO_DEVICE,
                                stream,
                            )
                        },
                        label,
                    );
                }
                let elem = if matches!(t.desc.ty, TensorType::F16 | TensorType::BF16) { 2 } else { 4 };
                check(
                    unsafe {
                        copy_strided(
                            elem,
                            src_ptr,
                            dst_ptr,
                            s.ne[0] as i32,
                            s.ne[1] as i32,
                            s.ne[2] as i32,
                            s.ne[3] as i32,
                            t.ne[0] as i32,
                            t.ne[1] as i32,
                            t.ne[2] as i32,
                            t.ne[3] as i32,
                            s.nb[0],
                            s.nb[1],
                            s.nb[2],
                            s.nb[3],
                            t.nb[0],
                            t.nb[1],
                            t.nb[2],
                            t.nb[3],
                            stream,
                        )
                    },
                    label,
                )
            }
            KernelSel::Concat => {
                // Lowered to two strided copies into the destination halves.
                let a_id = self.src_id(&t, 0)?;
                let b_id = self.src_id(&t, 1)?;
                let a = tensors[a_id].clone();
                let b = tensors[b_id].clone();
                let mut axis = None;
                for dim in 0..4 {
                    if a.ne[dim] + b.ne[dim] == t.ne[dim] {
                        axis = Some(dim);
                        break;
                    }
                }
                let axis = axis
                    .ok_or_else(|| LlamaError::format("concat axis could not be derived"))?;
                for (part, part_id) in [(&a, a_id), (&b, b_id)] {
                    let dst_extra = if std::ptr::eq(part, &b) {
                        a.ne[axis] as usize * t.nb[axis]
                    } else {
                        0
                    };
                    let dst_ptr =
                        unsafe { (self.ptr_of(node_id)? as *mut u8).add(dst_extra) } as *mut c_void;
                    check(
                        unsafe {
                            copy_strided(
                                4,
                                self.ptr_of(part_id)?,
                                dst_ptr,
                                part.ne[0] as i32,
                                part.ne[1] as i32,
                                part.ne[2] as i32,
                                part.ne[3] as i32,
                                part.ne[0] as i32,
                                part.ne[1] as i32,
                                part.ne[2] as i32,
                                part.ne[3] as i32,
                                part.nb[0],
                                part.nb[1],
                                part.nb[2],
                                part.nb[3],
                                t.nb[0],
                                t.nb[1],
                                t.nb[2],
                                t.nb[3],
                                stream,
                            )
                        },
                        "concat copy",
                    )?;
                }
                Ok(())
            }
            KernelSel::GetRowsF32 | KernelSel::GetRows16 { .. } | KernelSel::GetRowsQuant(_) => {
                let s_id = self.src_id(&t, 0)?;
                let rows_id = self.src_id(&t, 1)?;
                let s = &tensors[s_id];
                let rows = &tensors[rows_id];
                let nrows = (rows.ne[0] * rows.ne[1] * rows.ne[2]) as i32;
                let err = unsafe {
                    match kernel {
                        KernelSel::GetRows16 { bf16 } => get_rows_16(
                            i32::from(bf16), self.ptr_of(s_id)?, self.ptr_of(rows_id)? as *const i32,
                            self.ptr_of(node_id)?, t.ne[0] as i32, nrows, s.nb[1], t.nb[1], stream,
                        ),
                        KernelSel::GetRowsF32 => get_rows_f32(
                            self.ptr_of(s_id)?,
                            self.ptr_of(rows_id)? as *const i32,
                            self.ptr_of(node_id)?,
                            t.ne[0] as i32,
                            nrows,
                            s.nb[1],
                            t.nb[1],
                            stream,
                        ),
                        KernelSel::GetRowsQuant(kind) => get_rows_quant(
                            kind,
                            self.ptr_of(s_id)?,
                            self.ptr_of(rows_id)? as *const i32,
                            self.ptr_of(node_id)?,
                            t.ne[0] as i32,
                            nrows,
                            s.nb[1],
                            t.nb[1],
                            stream,
                        ),
                        _ => unreachable!(),
                    }
                };
                check(err, "get_rows")
            }
            KernelSel::GetRowsF32_4d => {
                let s_id = self.src_id(&t, 0)?;
                let rows_id = self.src_id(&t, 1)?;
                let s = &tensors[s_id];
                let rows = &tensors[rows_id];
                check(
                    unsafe {
                        try_get_rows_f32_4d(
                            self.ptr_of(s_id)? as *const f32,
                            self.ptr_of(rows_id)? as *const i32,
                            self.ptr_of(node_id)? as *mut f32,
                            s.ne,
                            rows.ne,
                            s.nb,
                            rows.nb,
                            t.nb,
                            stream,
                        )
                    },
                    "get_rows_f32_4d",
                )
            }
            KernelSel::GetRowsF8E4M3 => {
                let s_id = self.src_id(&t, 0)?;
                let rows_id = self.src_id(&t, 1)?;
                let rows = &tensors[rows_id];
                let nrows = (rows.ne[0] * rows.ne[1] * rows.ne[2]) as u32;
                check(
                    unsafe {
                        get_rows_f8_e4m3_f32(
                            self.ptr_of(s_id)?,
                            self.ptr_of(rows_id)?,
                            self.ptr_of(node_id)?,
                            t.ne[0] as u32,
                            nrows,
                            stream,
                        )
                    },
                    "get_rows_f8_e4m3",
                )
            }
            KernelSel::SetRowsFp8 { d, heads } => {
                let src = self.src_id(&t, 0)?;
                let rows = self.src_id(&t, 1)?;
                // SAFETY: the planner checked the scale headers and source
                // stride. The session validates absolute scatter indices.
                check(unsafe {
                    makepad_ai_cuda::splash_llm::decode::set_rows_fp8(
                        self.ptr_of(src)?, self.ptr_of(rows)?.cast(), self.ptr_of(node_id)?,
                        d, heads, tensors[src].ne[1] as usize, tensors[src].nb[1], stream,
                    )
                }, "set_rows E4M3")
            }
            KernelSel::SetRowsQ8 => {
                let s_id = self.src_id(&t, 0)?;
                let rows_id = self.src_id(&t, 1)?;
                let s = &tensors[s_id];
                check(
                    unsafe {
                        set_rows(
                            2,
                            self.ptr_of(s_id)?,
                            self.ptr_of(rows_id)? as *const i32,
                            self.ptr_of(node_id)?,
                            s.ne[0] as i32,
                            s.ne[1] as i32,
                            s.nb[1],
                            t.nb[1],
                            stream,
                        )
                    },
                    "set_rows q8_0",
                )
            }
            KernelSel::DequantQ8 => {
                let s_id = self.src_id(&t, 0)?;
                let s = &tensors[s_id];
                check(
                    unsafe {
                        dequant_q8_0_f16(
                            self.ptr_of(s_id)?,
                            self.ptr_of(node_id)?,
                            s.ne[0] as i32,
                            s.ne[1] as i32,
                            (s.ne[2] * s.ne[3]) as i32,
                            s.nb[1],
                            s.nb[2],
                            stream,
                        )
                    },
                    "dequant q8_0",
                )
            }
            KernelSel::SetRows { f16 } => {
                let s_id = self.src_id(&t, 0)?;
                let rows_id = self.src_id(&t, 1)?;
                let s = &tensors[s_id];
                check(
                    unsafe {
                        set_rows(
                            i32::from(f16),
                            self.ptr_of(s_id)?,
                            self.ptr_of(rows_id)? as *const i32,
                            self.ptr_of(node_id)?,
                            s.ne[0] as i32,
                            s.ne[1] as i32,
                            s.nb[1],
                            t.nb[1],
                            stream,
                        )
                    },
                    "set_rows",
                )
            }
            KernelSel::SoftMaxMasked => {
                let x_id = self.src_id(&t, 0)?;
                let x = &tensors[x_id];
                let scale = t.op_param_f32(0);
                let (mask_ptr, mask_nb1) = if let Some(mask_id) = t.src[1] {
                    let mask = &tensors[mask_id];
                    (self.ptr_of(mask_id)?, mask.nb[1])
                } else {
                    (std::ptr::null_mut(), 0)
                };
                check(
                    unsafe {
                        softmax_mask(
                            self.ptr_of(x_id)?,
                            mask_ptr,
                            self.ptr_of(node_id)?,
                            x.ne[0] as i32,
                            x.ne[1] as i32,
                            (x.ne[2] * x.ne[3]) as i32,
                            scale,
                            x.nb[1],
                            x.nb[2],
                            mask_nb1,
                            t.nb[1],
                            t.nb[2],
                            stream,
                        )
                    },
                    "softmax",
                )
            }
            KernelSel::FlashMma => {
                let q_id = self.src_id(&t, 0)?;
                let k_id = self.src_id(&t, 1)?;
                let v_id = self.src_id(&t, 2)?;
                let m_id = self.src_id(&t, 3)?;
                let q = &tensors[q_id];
                let k = &tensors[k_id];
                let v = &tensors[v_id];
                let mask = &tensors[m_id];
                let scale = t.op_param_f32(0);
                let nsm = i32::try_from(self.state.features.sm_count.max(1))
                    .map_err(|_| LlamaError::format("fattn nsm exceeds i32"))?;
                let cc = (self.state.features.compute_capability.0 as i32) * 100
                    + (self.state.features.compute_capability.1 as i32) * 10;
                let fixup_bytes = fattn_mma_fixup_bytes(nsm);
                let scratch = self
                    .state
                    .scratch_acts
                    .borrow_mut()
                    .ensure(fixup_bytes.max(1), "fattn mma fixup")?;
                check(
                    unsafe {
                        fattn_mma(
                            self.ptr_of(q_id)?,
                            self.ptr_of(k_id)?,
                            self.ptr_of(v_id)?,
                            self.ptr_of(m_id)?,
                            self.ptr_of(node_id)?,
                            q.ne[0] as i32,
                            v.ne[0] as i32,
                            k.ne[1] as i32,
                            q.ne[1] as i32,
                            q.ne[2] as i32,
                            k.ne[2] as i32,
                            scale,
                            q.nb[1],
                            q.nb[2],
                            k.nb[1],
                            k.nb[2],
                            v.nb[1],
                            v.nb[2],
                            mask.nb[1],
                            t.nb[1],
                            t.nb[2],
                            nsm,
                            cc,
                            (k.desc.ty == TensorType::Q8_0) as i32,
                            scratch as *mut f32,
                            stream,
                        )
                    },
                    "fattn_mma",
                )
            }
            KernelSel::FlashFp8 => {
                let q = &tensors[self.src_id(&t, 0)?];
                let k = &tensors[self.src_id(&t, 1)?];
                let v = &tensors[self.src_id(&t, 2)?];
                let mask = &tensors[self.src_id(&t, 3)?];
                let scratch = self.state.scratch_acts.borrow();
                // SAFETY: the planner checked all shapes and window extents.
                // The shared scratch allocation is stable throughout capture.
                check(unsafe {
                    makepad_ai_cuda::splash_llm_fattn::try_fattn_fp8(
                        self.ptr_of(q.id)?, self.ptr_of(k.id)?, self.ptr_of(v.id)?,
                        self.ptr_of(mask.id)?, self.ptr_of(node_id)?,
                        q.ne[0] as usize, v.ne[0] as usize, k.ne[1] as usize,
                        q.ne[1] as usize, q.ne[2] as usize, k.ne[2] as usize,
                        t.op_param_f32(0), q.nb[1], q.nb[2], k.nb[1], v.nb[1],
                        mask.nb[1], mask.desc.ty == TensorType::F32,
                        scratch.ptr.cast(), scratch.size, stream,
                    )
                }, "fattn E4M3")
            }
            KernelSel::FlashVec => {
                let q_id = self.src_id(&t, 0)?;
                let k_id = self.src_id(&t, 1)?;
                let v_id = self.src_id(&t, 2)?;
                let m_id = self.src_id(&t, 3)?;
                let q = &tensors[q_id];
                let k = &tensors[k_id];
                let v = &tensors[v_id];
                let mask = &tensors[m_id];
                let scale = t.op_param_f32(0);
                let nsm = i32::try_from(self.state.features.sm_count.max(1))
                    .map_err(|_| LlamaError::format("fattn vec nsm exceeds i32"))?;
                let tmp_bytes =
                    fattn_vec_tmp_bytes(q.ne[1] as i32, q.ne[2] as i32, k.ne[1] as i32);
                let scratch = self
                    .state
                    .scratch_acts
                    .borrow_mut()
                    .ensure(tmp_bytes.max(1), "fattn vec tmp")?;
                check(
                    unsafe {
                        fattn_vec(
                            self.ptr_of(q_id)?,
                            self.ptr_of(k_id)?,
                            self.ptr_of(v_id)?,
                            self.ptr_of(m_id)?,
                            self.ptr_of(node_id)?,
                            q.ne[0] as i32,
                            v.ne[0] as i32,
                            k.ne[1] as i32,
                            q.ne[1] as i32,
                            q.ne[2] as i32,
                            k.ne[2] as i32,
                            scale,
                            q.nb[1],
                            q.nb[2],
                            k.nb[1],
                            k.nb[2],
                            v.nb[1],
                            v.nb[2],
                            mask.nb[1],
                            t.nb[1],
                            t.nb[2],
                            nsm,
                            (k.desc.ty == TensorType::Q8_0) as i32,
                            scratch as *mut f32,
                            stream,
                        )
                    },
                    "fattn_vec",
                )
            }
            KernelSel::QsaSparse { q_pos_id } => {
                let q_id = self.src_id(&t, 0)?;
                let k_id = self.src_id(&t, 1)?;
                let v_id = self.src_id(&t, 2)?;
                let q = &tensors[q_id];
                let k = &tensors[k_id];
                let v = &tensors[v_id];
                let scale = t.op_param_f32(0);
                let block_size = t.op_param_i32(4).max(1) as usize;
                let top_blocks = t.op_param_i32(5).max(1) as usize;
                let sink_blocks = t.op_param_i32(6).max(0) as usize;
                let local_window = t.op_param_i32(7).max(0) as usize;
                let d = q.ne[0] as usize;
                let n_q = q.ne[1] as usize;
                let h_q = q.ne[2] as usize;
                let n_kv = k.ne[1] as usize;
                let h_kv = k.ne[2] as usize;
                let n_blocks = n_kv.div_ceil(block_size);
                let local_blocks = local_window.div_ceil(block_size);
                let max_sel = (sink_blocks + top_blocks + local_blocks).min(n_blocks).max(1);
                let kv_fmt = qsa_kv_format(k.desc.ty).ok_or_else(|| {
                    LlamaError::format(format!("qsa unsupported KV format {}", k.desc.ty.name()))
                })?;
                let k_blk_bytes = align_256(n_blocks * d * 4);
                let scores_bytes = align_256(n_q * n_blocks * 4);
                let sel_bytes = align_256(n_q * max_sel * 4);
                let cnt_bytes = align_256(n_q * 4);
                let total_bytes = k_blk_bytes + scores_bytes + sel_bytes + cnt_bytes;
                let base = self
                    .state
                    .scratch_acts
                    .borrow_mut()
                    .ensure(total_bytes.max(1), "qsa sparse scratch")?
                    as *mut u8;
                let k_blk_ptr = base as *mut c_void;
                let scores_ptr = unsafe { base.add(k_blk_bytes) as *mut c_void };
                let sel_ptr = unsafe { base.add(k_blk_bytes + scores_bytes) as *mut c_void };
                let cnt_ptr =
                    unsafe { base.add(k_blk_bytes + scores_bytes + sel_bytes) as *mut c_void };
                let q_ptr = self.ptr_of(q_id)?;
                let k_ptr = self.ptr_of(k_id)?;
                let v_ptr = self.ptr_of(v_id)?;
                let q_pos_ptr = self.ptr_of(q_pos_id)?;
                let q_lower = if kv_fmt == QsaKvFormat::F8E4M3 {
                    // SAFETY: the bounds input contains two n_q-element i32 arrays.
                    unsafe { q_pos_ptr.byte_add(n_q * 4).cast_const() }
                } else { std::ptr::null() };
                let dst_ptr = self.ptr_of(node_id)?;
                check(
                    try_qsa_update_block_keys_f32(
                        kv_fmt,
                        k_ptr,
                        k_blk_ptr,
                        d,
                        h_kv,
                        n_kv,
                        block_size,
                        0,
                        n_blocks,
                        k.nb[1],
                        k.nb[2],
                        stream,
                    ),
                    "qsa_update_block_keys",
                )?;
                check(
                    try_qsa_score_blocks_strided_f32(
                        q_ptr,
                        k_blk_ptr,
                        q_pos_ptr,
                        q_lower,
                        scores_ptr,
                        d,
                        q.nb[1],
                        n_q,
                        n_blocks,
                        block_size,
                        scale,
                        stream,
                    ),
                    "qsa_score_blocks",
                )?;
                check(
                    try_qsa_select_blocks_i32(
                        scores_ptr,
                        q_pos_ptr,
                        q_lower,
                        sel_ptr,
                        cnt_ptr,
                        n_q,
                        n_blocks,
                        block_size,
                        sink_blocks,
                        top_blocks,
                        local_blocks,
                        max_sel,
                        stream,
                    ),
                    "qsa_select_blocks",
                )?;
                check(
                    try_qsa_fattn_sparse(
                        kv_fmt,
                        q_ptr,
                        k_ptr,
                        v_ptr,
                        sel_ptr,
                        cnt_ptr,
                        q_pos_ptr,
                        q_lower,
                        dst_ptr,
                        d,
                        h_q,
                        h_kv,
                        n_q,
                        n_kv,
                        block_size,
                        max_sel,
                        scale,
                        q.nb[2],
                        q.nb[1],
                        k.nb[1],
                        k.nb[2],
                        v.nb[1],
                        v.nb[2],
                        stream,
                    ),
                    "qsa_fattn_sparse",
                )
            }
            KernelSel::FlashDecode => {
                let q_id = self.src_id(&t, 0)?;
                let k_id = self.src_id(&t, 1)?;
                let v_id = self.src_id(&t, 2)?;
                let m_id = self.src_id(&t, 3)?;
                let q = &tensors[q_id];
                let k = &tensors[k_id];
                let v = &tensors[v_id];
                let mask = &tensors[m_id];
                let scale = t.op_param_f32(0);
                check(
                    unsafe {
                        flash_decode(
                            self.ptr_of(q_id)?,
                            self.ptr_of(k_id)?,
                            self.ptr_of(v_id)?,
                            self.ptr_of(m_id)?,
                            self.ptr_of(node_id)?,
                            q.ne[0] as i32,
                            v.ne[0] as i32,
                            k.ne[1] as i32,
                            q.ne[1] as i32,
                            q.ne[2] as i32,
                            k.ne[2] as i32,
                            scale,
                            q.nb[1],
                            q.nb[2],
                            k.nb[1],
                            k.nb[2],
                            v.nb[1],
                            v.nb[2],
                            mask.nb[1],
                            t.nb[1],
                            t.nb[2],
                            (k.desc.ty == TensorType::Q8_0) as i32,
                            stream,
                        )
                    },
                    "flash_decode",
                )
            }
            KernelSel::RoformerAttn => {
                let q_id = self.src_id(&t, 0)?;
                let k_id = self.src_id(&t, 1)?;
                let v_id = self.src_id(&t, 2)?;
                let q = &tensors[q_id];
                let k = &tensors[k_id];
                let v = &tensors[v_id];
                let scale = t.op_param_f32(0);
                let dims = |what: &str, value: i64| -> Result<i32> {
                    i32::try_from(value).map_err(|_| {
                        LlamaError::format(format!("roformer attention {what} exceeds i32"))
                    })
                };
                // Two kernels, same arithmetic, different cut of the work:
                // the register-tiled one pays off only over a long key axis,
                // which is the vision tower and never the stems lane, so
                // BS-RoFormer keeps running on exactly the kernel its parity
                // gate was measured on. `d % 8` is the tiled kernel's own
                // extra constraint (its accumulator split); 72 and 64 satisfy
                // it, and anything that does not falls back rather than
                // failing.
                let tiled = self.plan.options.tiled_roformer
                    && k.ne[1] >= ATTN_TILED_MIN_KEYS
                    && q.ne[0] % 8 == 0;
                let (attn, label): (RoformerAttnFn, &str) = if tiled {
                    (roformer_attn_f32_tiled, "roformer_attn_tiled")
                } else {
                    (roformer_attn_f32, "roformer_attn")
                };
                check(
                    unsafe {
                        attn(
                            self.ptr_of(q_id)?,
                            self.ptr_of(k_id)?,
                            self.ptr_of(v_id)?,
                            self.ptr_of(node_id)?,
                            dims("head dim", q.ne[0])?,
                            dims("query count", q.ne[1])?,
                            dims("key count", k.ne[1])?,
                            dims("head count", q.ne[2])?,
                            dims("kv head count", k.ne[2])?,
                            dims("batch", q.ne[3])?,
                            scale,
                            q.nb[1],
                            q.nb[2],
                            q.nb[3],
                            k.nb[1],
                            k.nb[2],
                            k.nb[3],
                            v.nb[1],
                            v.nb[2],
                            v.nb[3],
                            t.nb[1],
                            t.nb[2],
                            t.nb[3],
                            stream,
                        )
                    },
                    label,
                )
            }
            KernelSel::RopeNormal => {
                let s_id = self.src_id(&t, 0)?;
                let pos_id = self.src_id(&t, 1)?;
                let s = &tensors[s_id];
                check(
                    unsafe {
                        roformer_rope_normal_f32(
                            self.ptr_of(s_id)?,
                            self.ptr_of(pos_id)? as *const i32,
                            self.ptr_of(node_id)?,
                            s.ne[0] as i32,
                            s.ne[1] as i32,
                            s.ne[2] as i32,
                            s.ne[3] as i32,
                            t.op_param_i32(1),
                            t.op_param_f32(5),
                            t.op_param_f32(6),
                            s.nb[0],
                            s.nb[1],
                            s.nb[2],
                            s.nb[3],
                            t.nb[0],
                            t.nb[1],
                            t.nb[2],
                            t.nb[3],
                            stream,
                        )
                    },
                    "rope_normal",
                )
            }
            KernelSel::Norm { l2 } => {
                let s_id = self.src_id(&t, 0)?;
                let s = &tensors[s_id];
                let eps = t.op_param_f32(0);
                check(
                    unsafe {
                        norm(
                            i32::from(l2),
                            self.ptr_of(s_id)?,
                            self.ptr_of(node_id)?,
                            s.ne[0] as i32,
                            s.ne[1] as i32,
                            s.ne[2] as i32,
                            s.ne[3] as i32,
                            eps,
                            s.nb[1],
                            s.nb[2],
                            s.nb[3],
                            t.nb[1],
                            t.nb[2],
                            t.nb[3],
                            stream,
                        )
                    },
                    "norm",
                )
            }
            KernelSel::LayerNorm => {
                let s_id = self.src_id(&t, 0)?;
                let s = &tensors[s_id];
                let eps = t.op_param_f32(0);
                check(
                    unsafe {
                        layer_norm(
                            self.ptr_of(s_id)?,
                            self.ptr_of(node_id)?,
                            s.ne[0] as i32,
                            s.ne[1] as i32,
                            s.ne[2] as i32,
                            s.ne[3] as i32,
                            eps,
                            s.nb[1],
                            s.nb[2],
                            s.nb[3],
                            t.nb[1],
                            t.nb[2],
                            t.nb[3],
                            stream,
                        )
                    },
                    "layer_norm",
                )
            }
            KernelSel::UpscaleBilinear { aa } => {
                let s_id = self.src_id(&t, 0)?;
                let s = &tensors[s_id];
                let ([sf0, sf1, sf2, sf3], poffs) = upscale_factors(&t, s);
                check(
                    unsafe {
                        upscale_bilinear(
                            self.ptr_of(s_id)?,
                            self.ptr_of(node_id)?,
                            s.ne[0] as i32,
                            s.ne[1] as i32,
                            t.ne[0] as i32,
                            t.ne[1] as i32,
                            t.ne[2] as i32,
                            t.ne[3] as i32,
                            sf2,
                            sf3,
                            sf0,
                            sf1,
                            poffs,
                            i32::from(aa),
                            s.nb[0],
                            s.nb[1],
                            s.nb[2],
                            s.nb[3],
                            t.nb[1],
                            t.nb[2],
                            t.nb[3],
                            stream,
                        )
                    },
                    "upscale_bilinear",
                )
            }
            KernelSel::UpscaleNearest => {
                let s_id = self.src_id(&t, 0)?;
                let s = &tensors[s_id];
                let (sf, _) = upscale_factors(&t, s);
                let (s_ne, t_ne) = (extents_i32(s)?, extents_i32(&t)?);
                check(
                    unsafe {
                        upscale_nearest(
                            self.ptr_of(s_id)?,
                            self.ptr_of(node_id)?,
                            s_ne,
                            t_ne,
                            sf,
                            s.nb,
                            t.nb[1],
                            t.nb[2],
                            t.nb[3],
                            stream,
                        )
                    },
                    "upscale_nearest",
                )
            }
            KernelSel::RopeVision => {
                let s_id = self.src_id(&t, 0)?;
                let pos_id = self.src_id(&t, 1)?;
                let s = &tensors[s_id];
                let n_dims = t.op_param_i32(1);
                let n_ctx_orig = t.op_param_i32(4);
                let freq_base = t.op_param_f32(5);
                let freq_scale = t.op_param_f32(6);
                let ext_factor = t.op_param_f32(7);
                let attn_factor = t.op_param_f32(8);
                let beta_fast = t.op_param_f32(9);
                let beta_slow = t.op_param_f32(10);
                let sect_0 = t.op_param_i32(11);
                let sect_1 = t.op_param_i32(12);
                let corr_factor = |n_rot: f32| -> f32 {
                    n_dims as f32
                        * ((n_ctx_orig as f32 / (n_rot * 2.0 * std::f32::consts::PI)).ln())
                        / (2.0 * freq_base.ln())
                };
                let corr0 = corr_factor(beta_fast).floor().max(0.0);
                let corr1 = corr_factor(beta_slow).ceil().min(n_dims as f32 - 1.0);
                check(
                    unsafe {
                        rope_vision(
                            self.ptr_of(s_id)?,
                            self.ptr_of(pos_id)? as *const i32,
                            self.ptr_of(node_id)?,
                            s.ne[0] as i32,
                            s.ne[1] as i32,
                            s.ne[2] as i32,
                            s.ne[3] as i32,
                            n_dims,
                            sect_0,
                            sect_1,
                            freq_base,
                            freq_scale,
                            ext_factor,
                            attn_factor,
                            corr0,
                            corr1,
                            s.nb[0],
                            s.nb[1],
                            s.nb[2],
                            s.nb[3],
                            t.nb[0],
                            t.nb[1],
                            t.nb[2],
                            t.nb[3],
                            stream,
                        )
                    },
                    "rope_vision",
                )
            }
            KernelSel::NormMul { add } => {
                self.rms_norm_mul(&t, tensors, add)
            }
            KernelSel::RopeMulti => {
                let s_id = self.src_id(&t, 0)?;
                let pos_id = self.src_id(&t, 1)?;
                let s = &tensors[s_id];
                let n_dims = t.op_param_i32(1);
                let mode = t.op_param_i32(2);
                let n_ctx_orig = t.op_param_i32(4);
                let freq_base = t.op_param_f32(5);
                let freq_scale = t.op_param_f32(6);
                let ext_factor = t.op_param_f32(7);
                let attn_factor = t.op_param_f32(8);
                let beta_fast = t.op_param_f32(9);
                let beta_slow = t.op_param_f32(10);
                let mut sections = [
                    t.op_param_i32(11),
                    t.op_param_i32(12),
                    t.op_param_i32(13),
                    t.op_param_i32(14),
                ];
                // NEOX uses the same split-half rotation with just position
                // row 0. A nonzero single section avoids modulo-by-zero and
                // never reads the three MROPE-only position rows.
                if mode == GGML_ROPE_TYPE_NEOX { sections = [n_dims / 2, 0, 0, 0]; }
                let corr_factor = |n_rot: f32| -> f32 {
                    n_dims as f32
                        * ((n_ctx_orig as f32 / (n_rot * 2.0 * std::f32::consts::PI)).ln())
                        / (2.0 * freq_base.ln())
                };
                let corr0 = corr_factor(beta_fast).floor().max(0.0);
                let corr1 = corr_factor(beta_slow).ceil().min(n_dims as f32 - 1.0);
                check(
                    unsafe {
                        rope_multi(
                            self.ptr_of(s_id)?,
                            self.ptr_of(pos_id)? as *const i32,
                            self.ptr_of(node_id)?,
                            s.ne[0] as i32,
                            s.ne[1] as i32,
                            s.ne[2] as i32,
                            s.ne[3] as i32,
                            i32::from(mode == GGML_ROPE_TYPE_IMROPE),
                            n_dims,
                            sections[0],
                            sections[1],
                            sections[2],
                            sections[3],
                            freq_base,
                            freq_scale,
                            ext_factor,
                            attn_factor,
                            corr0,
                            corr1,
                            s.nb[0],
                            s.nb[1],
                            s.nb[2],
                            s.nb[3],
                            t.nb[0],
                            t.nb[1],
                            t.nb[2],
                            t.nb[3],
                            stream,
                        )
                    },
                    "rope",
                )
            }
            KernelSel::Unary(op) => {
                let s_id = self.src_id(&t, 0)?;
                check(
                    unsafe {
                        unary(
                            self.ptr_of(s_id)?,
                            self.ptr_of(node_id)?,
                            t.ne.iter().product::<i64>() as usize,
                            op,
                            stream,
                        )
                    },
                    "unary",
                )
            }
            KernelSel::Im2col1d => {
                // src0 is the convolution kernel (only its width is read),
                // src1 the [IW, IC, N] input.
                let k_id = self.src_id(&t, 0)?;
                let x_id = self.src_id(&t, 1)?;
                let kernel_width = tensors[k_id].ne[0] as i32;
                let x = &tensors[x_id];
                check(
                    unsafe {
                        im2col_1d_f32(
                            self.ptr_of(x_id)?,
                            self.ptr_of(node_id)?,
                            x.ne[0] as i32,
                            x.ne[1] as i32,
                            x.ne[2] as i32,
                            kernel_width,
                            t.ne[1] as i32,
                            t.op_param_i32(0),
                            t.op_param_i32(2),
                            t.op_param_i32(4),
                            stream,
                        )
                    },
                    "im2col",
                )
            }
            KernelSel::Im2col2d => {
                // src0 is the convolution kernel (only its extents are read),
                // src1 the [IW, IH, IC, N] input.
                let k_id = self.src_id(&t, 0)?;
                let x_id = self.src_id(&t, 1)?;
                let x = &tensors[x_id];
                let [kw, kh, ..] = extents_i32(&tensors[k_id])?;
                let [iw, ih, ic, n] = extents_i32(x)?;
                let [_, ow, oh, _] = extents_i32(&t)?;
                check(
                    unsafe {
                        im2col_2d_f32(
                            self.ptr_of(x_id)?,
                            self.ptr_of(node_id)?,
                            iw,
                            ih,
                            ic,
                            n,
                            kw,
                            kh,
                            ow,
                            oh,
                            t.op_param_i32(0),
                            t.op_param_i32(1),
                            t.op_param_i32(2),
                            t.op_param_i32(3),
                            t.op_param_i32(4),
                            t.op_param_i32(5),
                            x.nb[2],
                            x.nb[3],
                            t.desc.ty == TensorType::F16,
                            stream,
                        )
                    },
                    "im2col_2d",
                )
            }
            KernelSel::UnaryMul(op) => {
                let unary_id = t
                    .src
                    .iter()
                    .flatten()
                    .copied()
                    .find(|&id| tensors[id].op == Op::Unary)
                    .ok_or_else(|| LlamaError::format("fused unary_mul missing unary"))?;
                let other_id = t
                    .src
                    .iter()
                    .flatten()
                    .copied()
                    .find(|&id| id != unary_id)
                    .ok_or_else(|| LlamaError::format("fused unary_mul missing other"))?;
                let unary = &tensors[unary_id];
                let unary_src_id = unary.src[0].ok_or_else(|| {
                    LlamaError::format("fused unary_mul missing unary src")
                })?;
                let unary_src = &tensors[unary_src_id];
                let other = &tensors[other_id];
                let n = unary_src.ne[0] as i32;
                let k = t.ne.iter().product::<i64>() as usize;
                let o0 = unary_src.nb[1] / 4;
                let o1 = other.nb[1] / 4;
                check(
                    unsafe {
                        unary_mul(
                            self.ptr_of(unary_src_id)?,
                            self.ptr_of(other_id)?,
                            self.ptr_of(node_id)?,
                            k,
                            n,
                            op,
                            o0,
                            o1,
                            stream,
                        )
                    },
                    "unary_mul",
                )
            }
            KernelSel::Glu(op) => {
                let a_id = self.src_id(&t, 0)?;
                let b_id = self.src_id(&t, 1)?;
                check(
                    unsafe {
                        glu(
                            self.ptr_of(a_id)?,
                            self.ptr_of(b_id)?,
                            self.ptr_of(node_id)?,
                            t.ne.iter().product::<i64>() as usize,
                            op,
                            stream,
                        )
                    },
                    "glu",
                )
            }
            KernelSel::GluStrided(op) => {
                let a_id = self.src_id(&t, 0)?;
                let b_id = self.src_id(&t, 1)?;
                let a = &tensors[a_id];
                let b = &tensors[b_id];
                check(
                    unsafe {
                        try_glu_strided_f32(
                            self.ptr_of(a_id)? as *const f32,
                            self.ptr_of(b_id)? as *const f32,
                            self.ptr_of(node_id)? as *mut f32,
                            op,
                            t.ne,
                            a.nb,
                            b.nb,
                            t.nb,
                            stream,
                        )
                    },
                    "glu_strided",
                )
            }
            KernelSel::SumRows => {
                let s_id = self.src_id(&t, 0)?;
                let s = &tensors[s_id];
                check(
                    unsafe {
                        try_sum_rows_f32(
                            self.ptr_of(s_id)? as *const f32,
                            self.ptr_of(node_id)? as *mut f32,
                            s.ne[0] as i32,
                            s.ne[1] as i32,
                            s.ne[2] as i32,
                            s.ne[3] as i32,
                            s.nb[0],
                            s.nb[1],
                            s.nb[2],
                            s.nb[3],
                            t.nb[1],
                            t.nb[2],
                            t.nb[3],
                            stream,
                        )
                    },
                    "sum_rows",
                )
            }
            KernelSel::Clamp => {
                let s_id = self.src_id(&t, 0)?;
                let s = &tensors[s_id];
                check(
                    unsafe {
                        try_clamp_f32(
                            self.ptr_of(s_id)? as *const f32,
                            self.ptr_of(node_id)? as *mut f32,
                            t.ne,
                            t.op_param_f32(4),
                            t.op_param_f32(5),
                            s.nb,
                            t.nb,
                            stream,
                        )
                    },
                    "clamp",
                )
            }
            KernelSel::Scale => {
                let s_id = self.src_id(&t, 0)?;
                let s = &tensors[s_id];
                check(
                    unsafe {
                        try_scale_f32(
                            self.ptr_of(s_id)? as *const f32,
                            self.ptr_of(node_id)? as *mut f32,
                            t.ne,
                            t.op_param_f32(1),
                            s.nb,
                            t.nb,
                            stream,
                        )
                    },
                    "scale",
                )
            }
            KernelSel::Repeat => {
                let s_id = self.src_id(&t, 0)?;
                let s = &tensors[s_id];
                check(
                    unsafe {
                        try_repeat_f32(
                            self.ptr_of(s_id)? as *const f32,
                            self.ptr_of(node_id)? as *mut f32,
                            s.ne,
                            t.ne,
                            s.nb,
                            t.nb,
                            stream,
                        )
                    },
                    "repeat",
                )
            }
            KernelSel::Argsort { desc } => {
                let s_id = self.src_id(&t, 0)?;
                let s = &tensors[s_id];
                check(
                    unsafe {
                        try_argsort_f32(
                            self.ptr_of(s_id)? as *const f32,
                            self.ptr_of(node_id)? as *mut i32,
                            s.ne[0] as i32,
                            s.ne[1] as i32,
                            s.ne[2] as i32,
                            s.ne[3] as i32,
                            desc,
                            s.nb[1],
                            s.nb[2],
                            s.nb[3],
                            t.nb[1],
                            t.nb[2],
                            t.nb[3],
                            stream,
                        )
                    },
                    "argsort",
                )
            }
            KernelSel::TopK => {
                let s_id = self.src_id(&t, 0)?;
                let s = &tensors[s_id];
                check(
                    unsafe {
                        try_topk_f32(
                            self.ptr_of(s_id)? as *const f32,
                            self.ptr_of(node_id)? as *mut i32,
                            s.ne[0] as i32,
                            t.ne[0] as i32,
                            s.ne[1] as i32,
                            s.ne[2] as i32,
                            s.ne[3] as i32,
                            s.nb[1],
                            s.nb[2],
                            s.nb[3],
                            t.nb[1],
                            t.nb[2],
                            t.nb[3],
                            stream,
                        )
                    },
                    "top_k",
                )
            }
            KernelSel::MoeRouterFused {
                logits,
                selected_ids,
                out_weights,
                gating,
                normalize,
                weight_scale,
            } => {
                let logits_t = &tensors[logits];
                let sel_t = &tensors[selected_ids];
                let n_experts = logits_t.ne[0] as i32;
                let n_tokens = logits_t.ne[1] as i32;
                let top_k = sel_t.ne[0] as i32;
                check(
                    unsafe {
                        try_moe_router_topk_f32(
                            self.ptr_of(logits)? as *const f32,
                            self.ptr_of(selected_ids)? as *mut i32,
                            self.ptr_of(out_weights)? as *mut f32,
                            n_experts,
                            top_k,
                            n_tokens,
                            gating,
                            normalize,
                            weight_scale,
                            logits_t.nb[1] / 4,
                            sel_t.nb[1] / 4,
                            top_k as usize,
                            stream,
                        )
                    },
                    "moe_router_topk",
                )
            }
            KernelSel::MulMatId { kind } => {
                let w_id = self.src_id(&t, 0)?;
                let act_id = self.src_id(&t, 1)?;
                let ids_id = self.src_id(&t, 2)?;
                self.dispatch_mul_mat_id(&t, kind, w_id, None, act_id, ids_id, false)
            }
            KernelSel::MulMatIdFusedSwiglu {
                kind,
                up_w,
                gate_w,
                act,
                ids,
                merged,
            } => self.dispatch_mul_mat_id(&t, kind, up_w, Some(gate_w), act, ids, merged),
            KernelSel::MmvF8E4M3 => {
                let a_id = self.src_id(&t, 0)?;
                let b_id = self.src_id(&t, 1)?;
                let a = &tensors[a_id];
                let b = &tensors[b_id];
                let k = a.ne[0] as i32;
                let n = a.ne[1] as i32;
                let m = (b.ne[1] * b.ne[2] * b.ne[3]) as i32;
                check(
                    unsafe {
                        try_mmv_f8e4m3(
                            self.ptr_of(a_id)?,
                            self.ptr_of(b_id)? as *const f32,
                            self.ptr_of(node_id)? as *mut f32,
                            k,
                            n,
                            m,
                            a.nb[1],
                            b.nb[1] / 4,
                            t.nb[1] / 4,
                            stream,
                        )
                    },
                    "mmv_f8e4m3",
                )
            }
            KernelSel::GemmF8E4M3 => self.gemm_f8e4m3(&t),
            KernelSel::Binary(op) => {
                let a_id = self.src_id(&t, 0)?;
                let b_id = self.src_id(&t, 1)?;
                let a = &tensors[a_id];
                let b = &tensors[b_id];
                check(
                    unsafe {
                        binary(
                            op,
                            self.ptr_of(a_id)?,
                            self.ptr_of(b_id)?,
                            self.ptr_of(node_id)?,
                            t.ne[0] as i32,
                            t.ne[1] as i32,
                            t.ne[2] as i32,
                            t.ne[3] as i32,
                            b.ne[0] as i32,
                            b.ne[1] as i32,
                            b.ne[2] as i32,
                            b.ne[3] as i32,
                            a.nb[0],
                            a.nb[1],
                            a.nb[2],
                            a.nb[3],
                            b.nb[0],
                            b.nb[1],
                            b.nb[2],
                            b.nb[3],
                            t.nb[0],
                            t.nb[1],
                            t.nb[2],
                            t.nb[3],
                            stream,
                        )
                    },
                    "binary",
                )
            }
            KernelSel::MmvqFusedSwiglu { kind } => {
                self.mmv_quant_q81_swiglu(&t, kind)
            }
            KernelSel::MmvQuant(kind) => {
                let a_id = self.src_id(&t, 0)?;
                let b_id = self.src_id(&t, 1)?;
                let a = &tensors[a_id];
                let b = &tensors[b_id];
                let k = a.ne[0] as usize;
                let n = a.ne[1] as usize;
                let m = (b.ne[1] * b.ne[2] * b.ne[3]) as usize;
                let row_bytes =
                    ggml_row_size_for_type(a.desc.ty, a.ne[0]).map_err(LlamaError::format)?;
                let cc = self.state.features.compute_capability;
                // Faithful llama.cpp Ada MMVQ: block_q8_1 half2(d,sum(xi)),
                // 4 warps/row, integer vecdots. The previous
                // f32-scale/2-warp path is gone.
                // mul_mat_vec_q reads the weights once for up to
                // MMVQ_MAX_BATCH_SIZE destination columns; the multi-column
                // form needs contiguous activation columns (one flat q8_1
                // quantize) and a contiguous destination (stride_col_dst = n).
                let q81_ok = m >= 1
                    && m <= MMV_MAX_COLUMNS
                    && (m == 1 || (b.nb[1] == 4 * k && t.nb[1] == 4 * n))
                    && (k % 256) == 0
                    && a.ne[2] == 1
                    && a.ne[3] == 1
                    && b.ne[2] == 1
                    && b.ne[3] == 1
                    && b.nb[0] == 4
                    && mmvq_q81_kind_ok(kind)
                    && (cc.0 > 6 || (cc.0 == 6 && cc.1 >= 1));
                if q81_ok {
                    self.mmv_quant_q81(&t, kind, k, n, m, row_bytes)
                } else if quant_kind_is_official_only(kind) {
                    // The IQ / Q3_K kinds have no hand-written mat-vec kernel;
                    // rather than hit `mmv_quant`'s hard error, fall back to
                    // the dequant-slab + cuBLAS GEMM, which handles any M.
                    self.gemm_quant(&t, kind)
                } else {
                    check(
                        unsafe {
                            mmv_quant(
                                kind,
                                self.ptr_of(a_id)?,
                                self.ptr_of(b_id)? as *const f32,
                                self.ptr_of(node_id)? as *mut f32,
                                k as i32,
                                n as i32,
                                m as i32,
                                row_bytes,
                                b.nb[1] / 4,
                                t.nb[1] / 4,
                                stream,
                            )
                        },
                        "mmv_quant",
                    )
                }
            }
            KernelSel::MmvF32 => {
                let a_id = self.src_id(&t, 0)?;
                let b_id = self.src_id(&t, 1)?;
                let a = &tensors[a_id];
                let b = &tensors[b_id];
                check(
                    unsafe {
                        mmv_f32(
                            self.ptr_of(a_id)? as *const f32,
                            self.ptr_of(b_id)? as *const f32,
                            self.ptr_of(node_id)? as *mut f32,
                            a.ne[0] as i32,
                            a.ne[1] as i32,
                            b.ne[1] as i32,
                            a.nb[1] / 4,
                            b.nb[1] / 4,
                            t.nb[1] / 4,
                            stream,
                        )
                    },
                    "mmv_f32",
                )
            }
            KernelSel::MulMatBatched { a_f16 } => {
                let a_id = self.src_id(&t, 0)?;
                let b_id = self.src_id(&t, 1)?;
                let a = &tensors[a_id];
                let b = &tensors[b_id];
                check(
                    unsafe {
                        mul_mat_batched(
                            i32::from(a_f16),
                            self.ptr_of(a_id)?,
                            self.ptr_of(b_id)?,
                            self.ptr_of(node_id)?,
                            a.ne[0] as i32,
                            a.ne[1] as i32,
                            b.ne[1] as i32,
                            b.ne[2] as i32,
                            b.ne[3] as i32,
                            a.ne[2] as i32,
                            a.ne[3] as i32,
                            a.nb[0],
                            a.nb[1],
                            a.nb[2],
                            a.nb[3],
                            b.nb[0],
                            b.nb[1],
                            b.nb[2],
                            b.nb[3],
                            t.nb[0],
                            t.nb[1],
                            t.nb[2],
                            t.nb[3],
                            stream,
                        )
                    },
                    "mul_mat_batched",
                )
            }
            KernelSel::GemmF32 => {
                let a_id = self.src_id(&t, 0)?;
                let b_id = self.src_id(&t, 1)?;
                let a = &tensors[a_id];
                let b = &tensors[b_id];
                if !a.is_contiguous() || !b.is_contiguous() || !t.is_contiguous() {
                    return Err(LlamaError::unsupported("strided f32 GEMM"));
                }
                // Batch axes of a contiguous activation are extra columns of
                // one GEMM (identity when ne2 == ne3 == 1).
                let n_total = b.ne[1] * b.ne[2] * b.ne[3];
                let n = i32::try_from(n_total)
                    .map_err(|_| LlamaError::format("f32 GEMM column count exceeds i32"))?;
                let (m, k) = (a.ne[1] as usize, a.ne[0] as usize);
                // SAFETY: the contiguous tensors cover M×K, N×K and N×M.
                unsafe { self.state.gemm.run(stream, GemmInput::F32, m, n as usize, k, m,
                    self.ptr_of(a_id)?, self.ptr_of(b_id)?, self.ptr_of(node_id)?, false) }
                    .map_err(LlamaError::format)
            }
            KernelSel::GemmBf16 => {
                let a_id = self.src_id(&t, 0)?;
                let b_id = self.src_id(&t, 1)?;
                let a = &tensors[a_id];
                let b = &tensors[b_id];
                let n = i32::try_from(b.ne[1] * b.ne[2] * b.ne[3])
                    .map_err(|_| LlamaError::format("bf16 GEMM column count exceeds i32"))?;
                let m = i32::try_from(a.ne[1])
                    .map_err(|_| LlamaError::format("bf16 GEMM row count exceeds i32"))?;
                let k = i32::try_from(a.ne[0])
                    .map_err(|_| LlamaError::format("bf16 GEMM inner dimension exceeds i32"))?;
                let scratch = self.state.scratch_acts.borrow_mut()
                    .ensure(k as usize * n as usize * 2, "bf16 GEMM activation scratch")?;
                check(unsafe {
                    cast_f32_bf16(self.ptr_of(b_id)?, scratch, k, n, b.nb[0], b.nb[1], stream)
                }, "bf16 GEMM activation cast")?;
                // SAFETY: the scratch holds N cast rows of K packed bf16 values.
                unsafe { self.state.gemm.run(stream, GemmInput::Bf16, m as usize, n as usize,
                    k as usize, m as usize, self.ptr_of(a_id)?, scratch, self.ptr_of(node_id)?, false) }
                    .map_err(LlamaError::format)
            }
            KernelSel::GemmF16 => {
                let a_id = self.src_id(&t, 0)?;
                let b_id = self.src_id(&t, 1)?;
                let a = &tensors[a_id];
                let b = &tensors[b_id];
                if !a.is_contiguous() || !b.is_contiguous() || !t.is_contiguous() {
                    return Err(LlamaError::unsupported("strided f16 GEMM"));
                }
                // Same shape algebra as GemmF32: ggml's [K, N] weight is a
                // column-major K x N, so the product is A^T * B, and the
                // activation's batch axes are extra columns of the one GEMM.
                let n_total = b.ne[1] * b.ne[2] * b.ne[3];
                let n = usize::try_from(n_total)
                    .map_err(|_| LlamaError::format("f16 GEMM column count exceeds usize"))?;
                let (m, k) = (a.ne[1] as usize, a.ne[0] as usize);
                // The activation goes in as f16 hi + f16 lo and the GEMM runs
                // twice, the second accumulating on top of the first. One f16
                // copy is 11 bits, and this tower's outlier channels turn that
                // into up to 1.7e-2 relative RMS on the output embeddings —
                // page-dependent, an order past the parity gate. Two passes
                // cost one extra GEMM and land at ~2^-22 of the input, which
                // is below what the f32 reference kernel itself resolves.
                let half_bytes = k * n * 2;
                let scratch = self
                    .state
                    .scratch_acts
                    .borrow_mut()
                    .ensure(half_bytes * 2, "f16 GEMM activation scratch")?;
                let hi_ptr = scratch;
                let lo_ptr = unsafe { (scratch as *mut u8).add(half_bytes) as *mut c_void };
                check(
                    unsafe {
                        cast_f32_f16_split(
                            self.ptr_of(b_id)?,
                            hi_ptr,
                            lo_ptr,
                            k as i32,
                            n as i32,
                            b.nb[0],
                            b.nb[1],
                            stream,
                        )
                    },
                    "f16 GEMM activation cast",
                )?;
                for (act_ptr, accumulate) in [(hi_ptr, false), (lo_ptr, true)] {
                    // SAFETY: each half of the scratch holds N×K packed f16s.
                    unsafe { self.state.gemm.run(stream, GemmInput::F16, m, n, k, m,
                        self.ptr_of(a_id)?, act_ptr, self.ptr_of(node_id)?, accumulate) }
                        .map_err(LlamaError::format)?;
                }
                Ok(())
            }
            KernelSel::GemmQuant(kind) => {
                self.gemm_quant(&t, kind)
            }
            KernelSel::SsmConv | KernelSel::SsmConvSilu => {
                self.ssm_conv(&t, tensors, matches!(kernel, KernelSel::SsmConvSilu))
            }
            KernelSel::GatedDeltaNet | KernelSel::GatedDeltaNetInCache { .. } => {
                let q_id = self.src_id(&t, 0)?;
                let k_id = self.src_id(&t, 1)?;
                let v_id = self.src_id(&t, 2)?;
                let g_id = self.src_id(&t, 3)?;
                let beta_id = self.src_id(&t, 4)?;
                let state_id = self.src_id(&t, 5)?;
                let q = &tensors[q_id];
                let k = &tensors[k_id];
                let v = &tensors[v_id];
                let g = &tensors[g_id];
                let sv = v.ne[0];
                if sv % 32 != 0 || sv > 256 {
                    return Err(LlamaError::unsupported(format!(
                        "gated_delta_net value dim {sv} is unsupported (needs 32..=256, /32)"
                    )));
                }
                let (state, cache, read_rows, write_rows, row_stride) = match kernel {
                    KernelSel::GatedDeltaNetInCache { get, set } => {
                        let set_t = self.tensor(set)?;
                        let get_t = self.tensor(get)?;
                        (
                            std::ptr::null_mut(),
                            self.ptr_of(set)?,
                            self.ptr_of(self.src_id(get_t, 1)?)? as *const c_void,
                            self.ptr_of(self.src_id(set_t, 1)?)? as *const c_void,
                            (set_t.nb[1] / 4) as i64,
                        )
                    }
                    _ => (
                        self.ptr_of(state_id)?,
                        std::ptr::null_mut(),
                        std::ptr::null(),
                        std::ptr::null(),
                        0,
                    ),
                };
                check(
                    unsafe {
                        gated_delta_net(
                            self.ptr_of(q_id)?,
                            self.ptr_of(k_id)?,
                            self.ptr_of(v_id)?,
                            self.ptr_of(g_id)?,
                            self.ptr_of(beta_id)?,
                            state,
                            self.ptr_of(node_id)?,
                            sv as i32,
                            v.ne[1] as i32,
                            v.ne[2] as i32,
                            v.ne[3] as i32,
                            g.ne[0] as i32,
                            q.ne[1] as i32,
                            k.ne[1] as i32,
                            q.nb[1] / 4,
                            q.nb[2] / 4,
                            q.nb[3] / 4,
                            k.nb[1] / 4,
                            k.nb[2] / 4,
                            k.nb[3] / 4,
                            v.nb[1] / 4,
                            v.nb[2] / 4,
                            v.nb[3] / 4,
                            t.op_param_i32(0),
                            cache,
                            read_rows,
                            write_rows,
                            row_stride,
                            stream,
                        )
                    },
                    "gated_delta_net",
                )
            }
        }
    }

    fn rms_norm_mul(&self, t: &Tensor, tensors: &[Tensor], add: bool) -> Result<()> {
        let stream = self.state.stream;
        let (rms, mul_src, add_src) = if add {
            let mul_id = t
                .src
                .iter()
                .flatten()
                .copied()
                .find(|&id| tensors[id].op == Op::Mul)
                .ok_or_else(|| LlamaError::format("fused rms_norm_mul_add missing mul"))?;
            let add_other = t
                .src
                .iter()
                .flatten()
                .copied()
                .find(|&id| id != mul_id)
                .ok_or_else(|| LlamaError::format("fused rms_norm_mul_add missing add src"))?;
            let mul = &tensors[mul_id];
            let rms_id = mul
                .src
                .iter()
                .flatten()
                .copied()
                .find(|&id| tensors[id].op == Op::RmsNorm)
                .ok_or_else(|| LlamaError::format("fused rms_norm_mul_add missing rms"))?;
            let mul_other = mul
                .src
                .iter()
                .flatten()
                .copied()
                .find(|&id| id != rms_id)
                .ok_or_else(|| LlamaError::format("fused rms_norm_mul_add missing scale"))?;
            (&tensors[rms_id], &tensors[mul_other], Some(&tensors[add_other]))
        } else {
            let rms_id = t
                .src
                .iter()
                .flatten()
                .copied()
                .find(|&id| tensors[id].op == Op::RmsNorm)
                .ok_or_else(|| LlamaError::format("fused rms_norm_mul missing rms"))?;
            let mul_other = t
                .src
                .iter()
                .flatten()
                .copied()
                .find(|&id| id != rms_id)
                .ok_or_else(|| LlamaError::format("fused rms_norm_mul missing scale"))?;
            (&tensors[rms_id], &tensors[mul_other], None)
        };
        let x_id = rms.src[0].ok_or_else(|| LlamaError::format("fused rms missing src"))?;
        let x = &tensors[x_id];
        let eps = rms.op_param_f32(0);
        let (add_ptr, add_nb, add_ne) = match add_src {
            Some(add_t) => (
                self.ptr_of(add_t.id)?,
                [add_t.nb[1], add_t.nb[2], add_t.nb[3]],
                [add_t.ne[0] as i32, add_t.ne[1] as i32, add_t.ne[2] as i32, add_t.ne[3] as i32],
            ),
            None => (std::ptr::null_mut(), [0, 0, 0], [0, 0, 0, 0]),
        };
        check(
            unsafe {
                rms_norm_mul(
                    self.ptr_of(x_id)?,
                    self.ptr_of(mul_src.id)?,
                    add_ptr,
                    self.ptr_of(t.id)?,
                    x.ne[0] as i32,
                    x.ne[1] as i32,
                    x.ne[2] as i32,
                    x.ne[3] as i32,
                    eps,
                    x.nb[1],
                    x.nb[2],
                    x.nb[3],
                    t.nb[1],
                    t.nb[2],
                    t.nb[3],
                    mul_src.nb[1],
                    mul_src.nb[2],
                    mul_src.nb[3],
                    mul_src.ne[0] as i32,
                    mul_src.ne[1] as i32,
                    mul_src.ne[2] as i32,
                    mul_src.ne[3] as i32,
                    add_nb[0],
                    add_nb[1],
                    add_nb[2],
                    add_ne[0],
                    add_ne[1],
                    add_ne[2],
                    add_ne[3],
                    stream,
                )
            },
            if add { "rms_norm_mul_add" } else { "rms_norm_mul" },
        )
    }

    fn ssm_conv(&self, t: &Tensor, tensors: &[Tensor], silu: bool) -> Result<()> {
        let stream = self.state.stream;
        let conv = if silu {
            let conv_id = self.src_id(t, 0)?;
            &tensors[conv_id]
        } else {
            t
        };
        let s_id = conv.src[0].ok_or_else(|| LlamaError::format("ssm_conv missing src0"))?;
        let w_id = conv.src[1].ok_or_else(|| LlamaError::format("ssm_conv missing src1"))?;
        let s = &tensors[s_id];
        let w = &tensors[w_id];
        check(
            unsafe {
                ssm_conv(
                    self.ptr_of(s_id)?,
                    self.ptr_of(w_id)?,
                    self.ptr_of(t.id)?,
                    w.ne[0] as i32,
                    w.ne[1] as i32,
                    t.ne[1] as i32,
                    t.ne[2] as i32,
                    i32::from(silu),
                    s.nb[0],
                    s.nb[1],
                    s.nb[2],
                    w.nb[1],
                    t.nb[0],
                    t.nb[1],
                    t.nb[2],
                    stream,
                )
            },
            if silu { "ssm_conv_silu" } else { "ssm_conv" },
        )
    }

    fn mmv_quant_q81_swiglu(&self, t: &Tensor, kind: i32) -> Result<()> {
        let tensors = self.ctx.tensors();
        let gate_mm_id = self.src_id(t, 0)?;
        let up_mm_id = self.src_id(t, 1)?;
        let gate_mm = &tensors[gate_mm_id];
        let up_mm = &tensors[up_mm_id];
        let gate_w = gate_mm.src[0].ok_or_else(|| {
            LlamaError::format("fused mmvq missing gate weight")
        })?;
        let up_w = up_mm.src[0].ok_or_else(|| {
            LlamaError::format("fused mmvq missing up weight")
        })?;
        let act_id = up_mm.src[1].ok_or_else(|| {
            LlamaError::format("fused mmvq missing activations")
        })?;
        let gate_w_t = &tensors[gate_w];
        let up_w_t = &tensors[up_w];
        let act = &tensors[act_id];
        let k = up_w_t.ne[0] as usize;
        let n = up_w_t.ne[1] as usize;
        let m = (act.ne[1] * act.ne[2] * act.ne[3]) as usize;
        let up_row_bytes =
            ggml_row_size_for_type(up_w_t.desc.ty, up_w_t.ne[0]).map_err(LlamaError::format)?;
        let gate_row_bytes =
            ggml_row_size_for_type(gate_w_t.desc.ty, gate_w_t.ne[0]).map_err(LlamaError::format)?;
        let stream = self.state.stream;
        let nblk = k / 32;
        let y_bytes = nblk
            .checked_mul(36)
            .and_then(|bytes| bytes.checked_mul(m))
            .ok_or_else(|| LlamaError::format("q81 fused mmvq scratch overflow"))?;
        let scratch = self
            .state
            .scratch_acts
            .borrow_mut()
            .ensure(y_bytes, "q81 fused activation scratch")?;
        let src1 = self.ptr_of(act_id)? as *const f32;
        let reuse_q81 = src1 == self.state.last_q81_src.get()
            && k == self.state.last_q81_k.get()
            && m == self.state.last_q81_m.get();
        if !reuse_q81 {
            // Columns are contiguous, so one flat quantize produces exactly the
            // column-major q8_1 block layout mul_mat_vec_q indexes with
            // stride_col_y = k / QK8_1.
            check(
                unsafe { quantize_q81(src1, scratch, (k * m) as i32, stream) },
                "q81 fused quantize",
            )?;
            self.state.last_q81_src.set(src1);
            self.state.last_q81_k.set(k);
            self.state.last_q81_m.set(m);
        }
        check(
            unsafe {
                mmv_quant_q81_swiglu(
                    kind,
                    self.ptr_of(up_w)?,
                    self.ptr_of(gate_w)?,
                    scratch,
                    self.ptr_of(t.id)? as *mut f32,
                    k as i32,
                    n as i32,
                    m as i32,
                    up_row_bytes,
                    gate_row_bytes,
                    stream,
                )
            },
            "mmv_q81_swiglu",
        )?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn mmv_quant_q81(
        &self,
        t: &Tensor,
        kind: i32,
        k: usize,
        n: usize,
        m: usize,
        row_bytes: usize,
    ) -> Result<()> {
        let a_id = self.src_id(t, 0)?;
        let b_id = self.src_id(t, 1)?;
        let stream = self.state.stream;
        let nblk = k / 32;
        let y_bytes = nblk
            .checked_mul(36)
            .and_then(|bytes| bytes.checked_mul(m))
            .ok_or_else(|| LlamaError::format("q81 mmvq scratch overflow"))?;
        let scratch = self
            .state
            .scratch_acts
            .borrow_mut()
            .ensure(y_bytes, "q81 activation scratch")?;
        let src1 = self.ptr_of(b_id)? as *const f32;
        let reuse_q81 = src1 == self.state.last_q81_src.get()
            && k == self.state.last_q81_k.get()
            && m == self.state.last_q81_m.get();
        if !reuse_q81 {
            check(
                unsafe { quantize_q81(src1, scratch, (k * m) as i32, stream) },
                "q81 quantize",
            )?;
            self.state.last_q81_src.set(src1);
            self.state.last_q81_k.set(k);
            self.state.last_q81_m.set(m);
        }
        check(
            unsafe {
                mmv_quant_q81(
                    kind,
                    self.ptr_of(a_id)?,
                    scratch,
                    self.ptr_of(t.id)? as *mut f32,
                    k as i32,
                    n as i32,
                    m as i32,
                    row_bytes,
                    t.nb[1] / 4,
                    stream,
                )
            },
            "mmv_q81",
        )?;
        Ok(())
    }

    // llama.cpp J=128 MMQ, one body for every kind. This replaces the three
    // byte-identical gemm_quant_q{4,5,6}k_j128 copies: the only per-type facts
    // are the block size (for the weight-row stride) and which activation
    // scale layout the tiles expect, and both now come from the CUDA side's
    // own tables so a new kind cannot drift between the two languages.
    fn gemm_quant_mmq_j128(
        &self,
        t: &Tensor,
        kind: i32,
        k: usize,
        n: usize,
        m: usize,
        stride_row_x: usize,
        act_stride_elems: usize,
    ) -> Result<()> {
        let a_id = self.src_id(t, 0)?;
        let b_id = self.src_id(t, 1)?;
        let stream = self.state.stream;
        let n_q8_blocks = k / 128;
        let nsm = i32::try_from(self.state.features.sm_count.max(1))
            .map_err(|_| LlamaError::format("mmq nsm exceeds i32"))?;
        let fixup_elems = (nsm as usize)
            .checked_mul(128 * 128)
            .ok_or_else(|| LlamaError::format("mmq fixup overflow"))?;
        let y_bytes = m
            .checked_mul(n_q8_blocks)
            .and_then(|bytes| bytes.checked_mul(144))
            .ok_or_else(|| LlamaError::format("mmq activation scratch overflow"))?;
        let scratch_bytes = y_bytes
            .checked_add(fixup_elems.saturating_mul(4))
            .ok_or_else(|| LlamaError::format("mmq scratch overflow"))?;
        let k_i = i32::try_from(k).map_err(|_| LlamaError::format("mmq k exceeds i32"))?;
        let n_i = i32::try_from(n).map_err(|_| LlamaError::format("mmq n exceeds i32"))?;
        let m_i = i32::try_from(m).map_err(|_| LlamaError::format("mmq m exceeds i32"))?;
        let stride_col = i32::try_from(act_stride_elems)
            .map_err(|_| LlamaError::format("mmq act stride exceeds i32"))?;
        let stride_row_x_i = i32::try_from(stride_row_x)
            .map_err(|_| LlamaError::format("mmq weight stride exceeds i32"))?;
        let stride_col_dst = i32::try_from(t.nb[1] / 4)
            .map_err(|_| LlamaError::format("mmq dst stride exceeds i32"))?;
        let scratch = self
            .state
            .scratch_acts
            .borrow_mut()
            .ensure(scratch_bytes, "mmq activation scratch")?;
        let tmp_fixup = unsafe { (scratch as *mut u8).add(y_bytes) as *mut f32 };
        // mmq_get_q8_1_ds_layout(): Q4_K/Q5_K want DS4 (half2 scale+sum per 32),
        // Q6_K/Q3_K/IQ* want D4 (scale only). Getting this wrong is silent
        // corruption, so ask the kernel side rather than re-deriving it.
        let ds4 = unsafe { quant_kind_mmq_ds4(kind) };
        match ds4 {
            1 | 0 => {}
            _ => return Err(LlamaError::unsupported(format!("no MMQ layout for kind {kind}"))),
        }
        check(
            unsafe {
                let x = self.ptr_of(b_id)? as *const f32;
                if ds4 == 1 {
                    quantize_mmq_ds4(x, scratch, k_i, m_i, stride_col, stream)
                } else {
                    quantize_mmq_d4(x, scratch, k_i, m_i, stride_col, stream)
                }
            },
            if ds4 == 1 { "mmq_ds4" } else { "mmq_d4" },
        )?;
        check(
            unsafe {
                mmq_kind_j128(
                    kind,
                    self.ptr_of(a_id)?,
                    scratch,
                    self.ptr_of(t.id)? as *mut f32,
                    k_i,
                    n_i,
                    m_i,
                    stride_row_x_i,
                    stride_col_dst,
                    nsm,
                    tmp_fixup,
                    stream,
                )
            },
            "mmq_kind_j128",
        )?;
        Ok(())
    }

    fn gemm_quant(&self, t: &Tensor, kind: i32) -> Result<()> {
        let tensors = self.ctx.tensors();
        let a_id = self.src_id(t, 0)?;
        let b_id = self.src_id(t, 1)?;
        let a = &tensors[a_id];
        let b = &tensors[b_id];
        if !t.is_contiguous() {
            return Err(LlamaError::unsupported("strided quantized GEMM output"));
        }
        if b.nb[0] != 4 {
            return Err(LlamaError::unsupported("non-K-contiguous GEMM activations"));
        }
        let k = a.ne[0] as usize;
        let n = a.ne[1] as usize;
        let m = b.ne[1] as usize;
        let row_bytes = ggml_row_size_for_type(a.desc.ty, a.ne[0]).map_err(LlamaError::format)?;
        let stream = self.state.stream;

        // llama.cpp J=128 MMA MMQ for full J tiles (M>=128, M%128==0) on
        // Ampere+. Does not touch the shared ggml CUDA backend used by
        // diffusion / other models.
        //
        // The per-kind facts (weight block size, activation scale layout) come
        // from the CUDA tables, so adding a kind in one place is enough.
        let cc = self.state.features.compute_capability;
        let act_stride = b.nb[1] / 4;
        // Bytes per ggml block for this kind (18 for iq4_nl, 256-value
        // super-block otherwise) and how many of them make up one K row.
        let blk_bytes = usize::try_from(unsafe { quant_kind_block_bytes(kind) }).unwrap_or(0);
        let per_256 = usize::try_from(unsafe { quant_kind_bytes_per_256(kind) }).unwrap_or(0);
        let has_mmq = mmq_kind_ok(kind)
            && unsafe { quant_kind_mmq_ds4(kind) } >= 0
            && blk_bytes > 0
            && per_256 > 0;
        let row_blocks = if per_256 > 0 { (k / 256) * (per_256 / blk_bytes) } else { 0 };
        // mmq's stride_row_x counts blocks, not bytes, so any row stride that
        // is a whole number of blocks and long enough works — the canonical
        // packing (nb[1] == row_bytes) is just the common case of that.
        let layout_ok = has_mmq
            && a.nb[0] == blk_bytes
            && a.nb[1] % blk_bytes == 0
            && a.nb[1] / blk_bytes >= row_blocks;
        let mmq_ok = has_mmq
            && cc.0 >= 8
            && (k % 256) == 0
            && m >= 128
            && (m % 128) == 0
            && a.ne[2] == 1
            && a.ne[3] == 1
            && b.ne[2] == 1
            && b.ne[3] == 1
            && b.nb[0] == 4
            && act_stride == k
            && layout_ok
            && t.nb[1] / 4 >= n;
        if mmq_ok {
            return self.gemm_quant_mmq_j128(
                t,
                kind,
                k,
                n,
                m,
                a.nb[1] / blk_bytes,
                act_stride,
            );
        }

        // Everything else falls through to dequant-slab + cuBLAS below, which
        // now covers the IQ kinds too (`dequant_rows_bf16`).

        // Activations f32 -> bf16 once.
        let act_bytes = k * m * 2;
        let act_ptr = self
            .state
            .scratch_acts
            .borrow_mut()
            .ensure(act_bytes, "activation scratch")?;
        check(
            unsafe {
                cast_f32_bf16(
                    self.ptr_of(b_id)?,
                    act_ptr,
                    k as i32,
                    m as i32,
                    b.nb[0],
                    b.nb[1],
                    stream,
                )
            },
            "activation cast",
        )?;

        // Row-slab loop: dequant a bounded slab to bf16, GEMM into the
        // output row range, reuse the slab. Peak transient = one slab.
        let slab_rows = (GEMM_SLAB_BYTES / (k * 2)).clamp(1, n);
        let slab_ptr = self
            .state
            .scratch_weights
            .borrow_mut()
            .ensure(slab_rows * k * 2, "weight slab scratch")?;
        let a_base = self.ptr_of(a_id)?;
        let d_base = self.ptr_of(t.id)?;
        let mut r0 = 0usize;
        while r0 < n {
            let rc = slab_rows.min(n - r0);
            check(
                unsafe {
                    dequant_rows_bf16(
                        kind,
                        (a_base as *const u8).add(r0 * row_bytes) as *const c_void,
                        slab_ptr,
                        rc as i32,
                        k as i32,
                        row_bytes,
                        stream,
                    )
                },
                "slab dequant",
            )?;
            // SAFETY: the slab covers rc×K, and each output column retains stride n.
            unsafe { self.state.gemm.run(stream, GemmInput::Bf16, rc, m, k, n,
                slab_ptr, act_ptr, (d_base as *mut f32).add(r0).cast(), false) }
                .map_err(LlamaError::format)?;
            r0 += rc;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn dispatch_mul_mat_id(
        &self,
        dst: &Tensor,
        kind: MoeWeightKind,
        up_w_id: TensorId,
        gate_w_id: Option<TensorId>,
        act_id: TensorId,
        ids_id: TensorId,
        merged: bool,
    ) -> Result<()> {
        let tensors = self.ctx.tensors();
        let up_w = &tensors[up_w_id];
        let act = &tensors[act_id];
        let ids = &tensors[ids_id];
        let k = up_w.ne[0] as usize;
        let n = dst.ne[0] as usize;
        let n_experts = up_w.ne[2] as usize;
        let ne11 = act.ne[1] as usize;
        let m = act.ne[2] as usize;
        let top_k = ids.ne[0] as usize;
        let row_bytes = up_w.nb[1];
        let expert_bytes = up_w.nb[2];
        let stream = self.state.stream;

        let (up_ptr, gate_ptr) = match gate_w_id {
            Some(_) if merged => {
                let base = self.ptr_of(up_w_id)?;
                let up_shifted = unsafe { (base as *const u8).add(n * row_bytes) as *const c_void };
                (up_shifted, base as *const c_void)
            }
            Some(gw_id) => (self.ptr_of(up_w_id)? as *const c_void, self.ptr_of(gw_id)? as *const c_void),
            None => (self.ptr_of(up_w_id)? as *const c_void, std::ptr::null()),
        };

        let use_grouped = m >= MOE_GROUPED_MIN_M && n_experts <= MOE_MAX_EXPERTS;
        let q81_bytes = if kind.is_quantized() {
            align_256(moe_q81_scratch_bytes(k, ne11, m))
        } else {
            0
        };
        let ws_layout = if use_grouped {
            MoeGroupWorkspaceLayout::for_shape(n_experts, m * top_k)
        } else {
            MoeGroupWorkspaceLayout {
                sorted_pairs_offset: 0,
                expert_offsets_offset: 0,
                expert_tile_offsets_offset: 0,
                total_bytes: 0,
            }
        };
        let total_scratch = q81_bytes + align_256(ws_layout.total_bytes);
        let scratch_base = if total_scratch > 0 {
            self.state
                .scratch_acts
                .borrow_mut()
                .ensure(total_scratch, "moe scratch")? as *mut u8
        } else {
            std::ptr::null_mut()
        };

        let act_or_q81: *const c_void = if kind.is_quantized() {
            check(
                unsafe {
                    try_moe_quantize_q81(
                        self.ptr_of(act_id)? as *const f32,
                        scratch_base as *mut c_void,
                        k as i32,
                        ne11 as i32,
                        m as i32,
                        act.nb[1],
                        act.nb[2],
                        stream,
                    )
                },
                "moe_quantize_q81",
            )?;
            scratch_base as *const c_void
        } else {
            self.ptr_of(act_id)? as *const c_void
        };

        if use_grouped {
            let ws_base = unsafe { scratch_base.add(q81_bytes) };
            let sorted_pairs = unsafe { ws_base.add(ws_layout.sorted_pairs_offset) as *mut u32 };
            let expert_offsets = unsafe { ws_base.add(ws_layout.expert_offsets_offset) as *mut u32 };
            let expert_tile_offsets =
                unsafe { ws_base.add(ws_layout.expert_tile_offsets_offset) as *mut u32 };
            check(
                unsafe {
                    try_moe_group_tokens(
                        self.ptr_of(ids_id)? as *const i32,
                        sorted_pairs,
                        expert_offsets,
                        expert_tile_offsets,
                        n_experts as i32,
                        top_k as i32,
                        m as i32,
                        ids.nb[1] / 4,
                        stream,
                    )
                },
                "moe_group_tokens",
            )?;
            let grid_x = (self.state.features.sm_count.max(1) as u32) * 2;
            check(
                unsafe {
                    try_moe_grouped_gemm_with_options(
                        kind,
                        up_ptr,
                        gate_ptr,
                        act_or_q81,
                        sorted_pairs,
                        expert_offsets,
                        expert_tile_offsets,
                        self.ptr_of(dst.id)? as *mut f32,
                        k as i32,
                        n as i32,
                        n_experts as i32,
                        ne11 as i32,
                        top_k as i32,
                        grid_x,
                        row_bytes,
                        expert_bytes,
                        act.nb[1],
                        act.nb[2],
                        dst.nb[1],
                        dst.nb[2],
                        0.0,
                        self.state.grouped_fp8,
                        stream,
                    )
                },
                "moe_grouped_gemm",
            )
        } else {
            check(
                unsafe {
                    try_mul_mat_id_mmvq_fused(
                        kind,
                        up_ptr,
                        gate_ptr,
                        act_or_q81,
                        self.ptr_of(ids_id)? as *const i32,
                        self.ptr_of(dst.id)? as *mut f32,
                        k as i32,
                        n as i32,
                        ne11 as i32,
                        top_k as i32,
                        m as i32,
                        row_bytes,
                        expert_bytes,
                        act.nb[1],
                        act.nb[2],
                        ids.nb[1],
                        dst.nb[1],
                        dst.nb[2],
                        stream,
                    )
                },
                "mul_mat_id_mmvq_fused",
            )
        }
    }

    fn gemm_f8e4m3(&self, t: &Tensor) -> Result<()> {
        let tensors = self.ctx.tensors();
        let a_id = self.src_id(t, 0)?;
        let b_id = self.src_id(t, 1)?;
        let a = &tensors[a_id];
        let b = &tensors[b_id];
        let k = a.ne[0] as usize;
        let n = a.ne[1] as usize;
        let m = b.ne[1] as usize;
        let stream = self.state.stream;

        if let Some(plan) = makepad_ai_cuda::splash_quant::NativeLinear::select(
            TensorType::F8E4M3 as u32, m, k, n,
        ).map_err(LlamaError::format)?.filter(|plan| plan.supports_part(n)) {
            let scratch = self.state.scratch_acts.borrow_mut()
                .ensure(plan.scratch_bytes(), "FP8 activation scratch")?;
            // SAFETY: selection requires contiguous 2D F32 activations and
            // output, and a raw E4M3 matrix. The stream orders scratch reuse.
            return unsafe { plan.project(self.ptr_of(b_id)?, self.ptr_of(a_id)?, n,
                self.ptr_of(t.id)?.cast(), scratch, true, stream) }.map_err(LlamaError::format);
        }

        let act_bytes = k * m * 2;
        let act_ptr = self
            .state
            .scratch_acts
            .borrow_mut()
            .ensure(act_bytes, "f8e4m3 activation scratch")?;
        check(
            unsafe {
                cast_f32_bf16(
                    self.ptr_of(b_id)?,
                    act_ptr,
                    k as i32,
                    m as i32,
                    b.nb[0],
                    b.nb[1],
                    stream,
                )
            },
            "f8e4m3 activation cast",
        )?;

        let slab_rows = (GEMM_SLAB_BYTES / (k * 2)).clamp(1, n);
        let slab_ptr = self
            .state
            .scratch_weights
            .borrow_mut()
            .ensure(slab_rows * k * 2, "f8e4m3 weight slab scratch")?;
        let a_base = self.ptr_of(a_id)?;
        let d_base = self.ptr_of(t.id)?;
        let mut r0 = 0usize;
        while r0 < n {
            let rc = slab_rows.min(n - r0);
            check(
                unsafe {
                    dequant_f8_e4m3_bf16(
                        (a_base as *const u8).add(r0 * k) as *const c_void,
                        slab_ptr,
                        (rc * k) as u32,
                        stream,
                    )
                },
                "f8e4m3 slab dequant",
            )?;
            // SAFETY: the slab covers rc×K, and each output column retains stride n.
            unsafe { self.state.gemm.run(stream, GemmInput::Bf16, rc, m, k, n,
                slab_ptr, act_ptr, (d_base as *mut f32).add(r0).cast(), false) }
                .map_err(LlamaError::format)?;
            r0 += rc;
        }
        Ok(())
    }
}

#[cfg(test)]
mod q8_kv_attention_tests {
    //! A q8_0 KV cache is attended in place. Each attention kernel the
    //! selector picks for one must return exactly the bits the f16 kernel
    //! returns on the cache's f16 dequant, which is the copy the graph used to
    //! cast for it, so greedy and seeded streams cannot move.
    use super::{select_kernel, KernelSel};
    use crate::cuda_exec::{CudaExecRuntime, CudaGraphOptions};
    use crate::{BufferUsage, Context, Graph, InitParams, Prec, TensorId, TensorType};

    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }
    }

    struct Case {
        what: &'static str,
        d: i64,
        kc: i64,
        n_q: i64,
        h: i64,
        hkv: i64,
        kernel: fn(&KernelSel) -> bool,
    }

    fn input(ctx: &mut Context, name: &str, ty: TensorType, dims: &[i64], bytes: &[u8]) -> TensorId {
        let id = ctx
            .new_named_tensor(name.to_string(), ty, dims.len(), dims, BufferUsage::Weights)
            .expect("input tensor");
        ctx.tensor_data_mut(id).expect("input bytes")[..bytes.len()].copy_from_slice(bytes);
        id
    }

    /// Cache rows as the runtime keeps them, `[D, Hkv, keys]`: random block
    /// scales between 2^-8 and 2^-5 and random quants.
    fn q8_cache(rng: &mut Rng, d: i64, hkv: i64, kc: i64) -> Vec<u8> {
        let blocks = (d / 32 * hkv * kc) as usize;
        let mut bytes = Vec::with_capacity(blocks * 34);
        for _ in 0..blocks {
            let scale = 0x1C00 + (rng.next() % 0x0C00) as u16;
            bytes.extend_from_slice(&scale.to_le_bytes());
            for _ in 0..32 {
                bytes.push(((rng.next() % 255) as i32 - 127) as i8 as u8);
            }
        }
        bytes
    }

    /// Run `case` on the q8_0 cache and on its f16 dequant in one graph;
    /// `None` when both kernels agree on every bit.
    fn run(runtime: &CudaExecRuntime, case: &Case, seed: u64) -> Option<String> {
        let Case { what, d, kc, n_q, h, hkv, kernel } = *case;
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let mut ctx = Context::new(InitParams {
            mem_size: 160 << 20,
            mem_buffer: None,
            no_alloc: false,
        });
        let q_bytes: Vec<u8> = (0..d * n_q * h)
            .flat_map(|_| (((rng.next() >> 40) as f32 / (1u64 << 23) as f32) * 2.0 - 1.0).to_le_bytes())
            .collect();
        let q = input(&mut ctx, "q", TensorType::F32, &[d, n_q, h], &q_bytes);
        let k_bytes = q8_cache(&mut rng, d, hkv, kc);
        let v_bytes = q8_cache(&mut rng, d, hkv, kc);
        let k_cache = input(&mut ctx, "k_cache", TensorType::Q8_0, &[d, hkv, kc], &k_bytes);
        let v_cache = input(&mut ctx, "v_cache", TensorType::Q8_0, &[d, hkv, kc], &v_bytes);
        // A causal tail plus scattered holes, f16 -inf / 0.
        let mut mask_bytes = Vec::with_capacity((kc * n_q * 2) as usize);
        for iq in 0..n_q {
            for c in 0..kc {
                let hidden = c > kc - n_q + iq || rng.next() % 9 == 0;
                mask_bytes.extend_from_slice(&if hidden { 0xFC00u16 } else { 0 }.to_le_bytes());
            }
        }
        let mask = input(&mut ctx, "mask", TensorType::F16, &[kc, n_q], &mask_bytes);

        let k = ctx.permute(k_cache, [0, 2, 1, 3]).unwrap();
        let v = ctx.permute(v_cache, [0, 2, 1, 3]).unwrap();
        let f16_copy = |ctx: &mut Context, src: TensorId| {
            let dst = ctx
                .new_tensor(TensorType::F16, 3, &[d, kc, hkv], BufferUsage::Activations)
                .unwrap();
            ctx.cpy(src, dst, BufferUsage::Activations).unwrap()
        };
        let k16 = f16_copy(&mut ctx, k);
        let v16 = f16_copy(&mut ctx, v);
        let scale = 1.0 / (d as f32).sqrt();
        let attend = |ctx: &mut Context, k: TensorId, v: TensorId| {
            let out = ctx
                .flash_attn_ext(q, k, v, Some(mask), scale, 0.0, 0.0, BufferUsage::Activations)
                .unwrap();
            ctx.flash_attn_ext_set_prec(out, Prec::F32).unwrap();
            out
        };
        let want = attend(&mut ctx, k16, v16);
        let got = attend(&mut ctx, k, v);

        let options = CudaGraphOptions::default();
        let tensors = ctx.tensors();
        let sel_got = select_kernel(tensors, &tensors[got], options).expect("q8_0 K/V selection");
        let sel_want = select_kernel(tensors, &tensors[want], options).expect("f16 K/V selection");
        if !kernel(&sel_got) || std::mem::discriminant(&sel_got) != std::mem::discriminant(&sel_want) {
            return Some(format!("{what}: q8_0 K/V took {sel_got:?}, f16 took {sel_want:?}"));
        }

        let mut graph = Graph::new();
        graph.build_forward_expand(&ctx, want).unwrap();
        graph.build_forward_expand(&ctx, got).unwrap();
        let out = runtime
            .execute_raw_graph(&ctx, &graph, &[want, got], &[], &[want, got])
            .expect("attention graph");
        let (want, got) = (&out[&want], &out[&got]);
        let words = |b: &[u8]| -> Vec<u32> {
            b.chunks_exact(4).map(|c| u32::from_le_bytes(c.try_into().unwrap())).collect()
        };
        let (want, got) = (words(want), words(got));
        assert!(
            want.iter().any(|&w| w != 0) && want.iter().all(|&w| f32::from_bits(w).is_finite()),
            "{what}: the f16 reference is degenerate"
        );
        let differ = want.iter().zip(&got).filter(|(a, b)| a != b).count();
        (differ != 0 || want.len() != got.len()).then(|| {
            let first = want.iter().zip(&got).position(|(a, b)| a != b).unwrap_or(0);
            format!(
                "{what}: {differ} of {} outputs differ from the f16 dequant's, first at {first}: {} vs {}",
                want.len(),
                f32::from_bits(got[first]),
                f32::from_bits(want[first])
            )
        })
    }

    #[test]
    fn q8_0_kv_attention_matches_its_f16_dequant_bit_for_bit() {
        let runtime = CudaExecRuntime::new().expect("a CUDA device");
        let vec = |k: &KernelSel| matches!(k, KernelSel::FlashVec);
        let mma = |k: &KernelSel| matches!(k, KernelSel::FlashMma);
        let decode = |k: &KernelSel| matches!(k, KernelSel::FlashDecode);
        // 24 query heads over 4 KV heads with D=256 is the production model.
        let cases = [
            Case { what: "decode step, vec", d: 256, kc: 1024, n_q: 1, h: 24, hkv: 4, kernel: vec },
            Case { what: "decode step past 8k, MMA 32x2", d: 256, kc: 8192, n_q: 1, h: 24, hkv: 4, kernel: mma },
            Case { what: "verify width 4, MMA 32x2", d: 256, kc: 1024, n_q: 4, h: 24, hkv: 4, kernel: mma },
            Case { what: "prefill chunk, MMA 8x8", d: 256, kc: 512, n_q: 24, h: 32, hkv: 4, kernel: mma },
            Case { what: "D=128 rows of 136 bytes, MMA 16x4", d: 128, kc: 512, n_q: 8, h: 16, hkv: 4, kernel: mma },
            Case { what: "D=128 decode step, vec", d: 128, kc: 512, n_q: 1, h: 16, hkv: 4, kernel: vec },
            Case { what: "odd GQA, flash decode", d: 256, kc: 512, n_q: 4, h: 12, hkv: 4, kernel: decode },
        ];
        let failures: Vec<String> = cases
            .iter()
            .enumerate()
            .filter_map(|(i, case)| run(&runtime, case, 0x51ab + i as u64))
            .collect();
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn q8_0_attention_needs_both_k_and_v_in_q8_0() {
        let mut ctx = Context::new(InitParams {
            mem_size: 8 << 20,
            mem_buffer: None,
            no_alloc: false,
        });
        let q = ctx.new_tensor(TensorType::F32, 3, &[256, 1, 24], BufferUsage::Weights).unwrap();
        let k = ctx.new_tensor(TensorType::Q8_0, 3, &[256, 256, 4], BufferUsage::Weights).unwrap();
        let v = ctx.new_tensor(TensorType::F16, 3, &[256, 256, 4], BufferUsage::Weights).unwrap();
        let mask = ctx.new_tensor(TensorType::F16, 2, &[256, 1], BufferUsage::Weights).unwrap();
        let out = ctx
            .flash_attn_ext(q, k, v, Some(mask), 1.0, 0.0, 0.0, BufferUsage::Activations)
            .unwrap();
        let tensors = ctx.tensors();
        assert!(select_kernel(tensors, &tensors[out], CudaGraphOptions::default()).is_err());
    }
}

#[cfg(test)]
mod gated_delta_state_tests {
    //! The delta-net scan reads and writes its recurrent state in the cache
    //! rows. Every cache byte and every output must be the bits the graph's
    //! own gather -> scan -> scatter produces, or a stream moves.
    use super::{plan_raw_graph, KernelSel};
    use crate::cuda_exec::{CudaExecRuntime, CudaGraphOptions};
    use crate::{BufferUsage, Context, Graph, InitParams, TensorId, TensorType};

    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }

        /// Uniform in `[lo, hi)`.
        fn uniform(&mut self, lo: f32, hi: f32) -> f32 {
            lo + (hi - lo) * ((self.next() >> 40) as f32 / (1u64 << 24) as f32)
        }
    }

    struct Case {
        what: &'static str,
        sv: i64,
        h_k: i64,
        h_v: i64,
        n_seq_tokens: i64,
        checkpoints: bool,
        cache_rows: i64,
        /// One resume row per sequence, then the write rows: one per
        /// sequence, or one per (token, sequence) in checkpoint-plane order
        /// `t * n_seqs + s` when checkpointing.
        resume: &'static [i32],
        write: &'static [i32],
    }

    fn filled(ctx: &mut Context, name: &str, ty: TensorType, dims: &[i64], usage: BufferUsage, bytes: &[u8]) -> TensorId {
        let id = ctx
            .new_named_tensor(name.to_string(), ty, dims.len(), dims, usage)
            .expect("test tensor");
        ctx.tensor_data_mut(id).expect("test bytes")[..bytes.len()].copy_from_slice(bytes);
        id
    }

    fn floats(rng: &mut Rng, n: i64, lo: f32, hi: f32) -> Vec<u8> {
        (0..n).flat_map(|_| rng.uniform(lo, hi).to_le_bytes()).collect()
    }

    struct Scan {
        scan: TensorId,
        get: TensorId,
        set: TensorId,
        outputs: TensorId,
        planes: TensorId,
    }

    /// The graph the runtime builds for one recurrent layer's state:
    /// gather the resume rows, scan, scatter the planes to their rows.
    #[allow(clippy::too_many_arguments)]
    fn scan(
        ctx: &mut Context,
        case: &Case,
        n_seqs: i64,
        inputs: [TensorId; 5],
        cache: TensorId,
        rows: TensorId,
    ) -> Scan {
        let Case { sv, h_v, n_seq_tokens, checkpoints, .. } = *case;
        let s_width = sv * sv * h_v;
        let [q, k, v, g, beta] = inputs;
        let read_rows = ctx.view_1d(rows, n_seqs, 0).unwrap();
        let get = ctx.get_rows(cache, read_rows, BufferUsage::State).unwrap();
        let state = ctx
            .view_4d(get, sv, sv, h_v, n_seqs, sv as usize * 4, (sv * sv) as usize * 4, s_width as usize * 4, 0)
            .unwrap();
        let scan = ctx
            .gated_delta_net_with_checkpoints(q, k, v, g, beta, state, checkpoints, BufferUsage::Activations)
            .unwrap();
        let n_tokens = n_seq_tokens * n_seqs;
        let outputs_bytes = (sv * h_v * n_tokens) as usize * 4;
        let outputs = ctx.view_2d(scan, sv * h_v, n_tokens, (sv * h_v) as usize * 4, 0).unwrap();
        let outputs = ctx.cont(outputs).unwrap();
        let planes_n = if checkpoints { n_tokens } else { n_seqs };
        let planes = ctx.view_2d(scan, s_width, planes_n, s_width as usize * 4, outputs_bytes).unwrap();
        let write_rows = ctx.view_1d(rows, planes_n, n_seqs as usize * 4).unwrap();
        let set = ctx.set_rows(cache, planes, write_rows, BufferUsage::State).unwrap();
        Scan { scan, get, set, outputs, planes }
    }

    /// `None` when the in-cache scan and the graph's own agree on every bit.
    fn run(runtime: &CudaExecRuntime, case: &Case, seed: u64) -> Option<String> {
        let Case { what, sv, h_k, h_v, n_seq_tokens, cache_rows, resume, write, .. } = *case;
        let n_seqs = resume.len() as i64;
        let s_width = sv * sv * h_v;
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let mut ctx = Context::new(InitParams {
            mem_size: 64 << 20,
            mem_buffer: None,
            no_alloc: false,
        });
        let qk_dims = [sv, h_k, n_seq_tokens, n_seqs];
        let q_bytes = floats(&mut rng, qk_dims.iter().product(), -0.2, 0.2);
        let k_bytes = floats(&mut rng, qk_dims.iter().product(), -0.2, 0.2);
        let v_dims = [sv, h_v, n_seq_tokens, n_seqs];
        let v_bytes = floats(&mut rng, v_dims.iter().product(), -1.0, 1.0);
        let gb_dims = [1, h_v, n_seq_tokens, n_seqs];
        let g_bytes = floats(&mut rng, gb_dims.iter().product(), -1.5, -0.01);
        let beta_bytes = floats(&mut rng, gb_dims.iter().product(), 0.05, 0.95);
        let q = filled(&mut ctx, "q", TensorType::F32, &qk_dims, BufferUsage::Weights, &q_bytes);
        let k = filled(&mut ctx, "k", TensorType::F32, &qk_dims, BufferUsage::Weights, &k_bytes);
        let v = filled(&mut ctx, "v", TensorType::F32, &v_dims, BufferUsage::Weights, &v_bytes);
        let g = filled(&mut ctx, "g", TensorType::F32, &gb_dims, BufferUsage::Weights, &g_bytes);
        let beta = filled(&mut ctx, "beta", TensorType::F32, &gb_dims, BufferUsage::Weights, &beta_bytes);
        let cache_bytes = floats(&mut rng, s_width * cache_rows, -0.5, 0.5);
        let in_cache = filled(&mut ctx, "in_cache", TensorType::F32, &[s_width, cache_rows], BufferUsage::State, &cache_bytes);
        let graph_cache = filled(&mut ctx, "graph_cache", TensorType::F32, &[s_width, cache_rows], BufferUsage::State, &cache_bytes);
        let row_bytes: Vec<u8> = resume.iter().chain(write).flat_map(|row| row.to_le_bytes()).collect();
        let rows = filled(&mut ctx, "rows", TensorType::I32, &[row_bytes.len() as i64 / 4], BufferUsage::Weights, &row_bytes);

        let inputs = [q, k, v, g, beta];
        let fused = scan(&mut ctx, case, n_seqs, inputs, in_cache, rows);
        let reference = scan(&mut ctx, case, n_seqs, inputs, graph_cache, rows);
        // Pinning the reference's planes keeps its scatter: they are read
        // outside the scan, so its state goes through the activation.
        let wanted = [fused.outputs, fused.set, reference.outputs, reference.set, reference.planes];
        let mut graph = Graph::new();
        for &id in &wanted {
            graph.build_forward_expand(&ctx, id).unwrap();
        }
        let plan = plan_raw_graph(&ctx, &graph, &wanted, CudaGraphOptions::default()).expect("plan");
        let kernel = |id: TensorId| plan.nodes.iter().find(|n| n.node_id == id).map(|n| n.kernel);
        match (kernel(fused.scan), kernel(fused.get), kernel(fused.set)) {
            (Some(KernelSel::GatedDeltaNetInCache { get, set }), Some(KernelSel::Skip), Some(KernelSel::Skip))
                if get == fused.get && set == fused.set => {}
            other => return Some(format!("{what}: the scan did not move into the cache: {other:?}")),
        }
        if !matches!(kernel(reference.scan), Some(KernelSel::GatedDeltaNet)) {
            return Some(format!("{what}: the reference scan was fused: {:?}", kernel(reference.scan)));
        }

        let out = runtime
            .execute_raw_graph(&ctx, &graph, &wanted, &[], &wanted)
            .expect("scan graph");
        let words = |b: &[u8]| -> Vec<u32> {
            b.chunks_exact(4).map(|c| u32::from_le_bytes(c.try_into().unwrap())).collect()
        };
        let initial = words(&cache_bytes);
        let reference_cache = words(&out[&reference.set]);
        let row_changed = |row: i32| {
            let range = row as usize * s_width as usize..(row as usize + 1) * s_width as usize;
            reference_cache[range.clone()] != initial[range]
        };
        if !write.iter().all(|&row| row_changed(row)) {
            return Some(format!("{what}: the reference left a write row untouched"));
        }
        for (part, fused_id, reference_id) in [
            ("outputs", fused.outputs, reference.outputs),
            ("cache", fused.set, reference.set),
        ] {
            let (got, want) = (words(&out[&fused_id]), words(&out[&reference_id]));
            let differ = got.iter().zip(&want).filter(|(a, b)| a != b).count();
            if differ != 0 || got.len() != want.len() {
                let first = got.iter().zip(&want).position(|(a, b)| a != b).unwrap_or(0);
                return Some(format!(
                    "{what}: {differ} of {} {part} words differ, first at {first}: {} vs {}",
                    want.len(),
                    f32::from_bits(got[first]),
                    f32::from_bits(want[first])
                ));
            }
        }
        None
    }

    #[test]
    fn the_scan_reads_and_writes_its_state_in_the_cache_rows() {
        let runtime = CudaExecRuntime::new().expect("a CUDA device");
        // 128-wide state planes and 3 value heads per key head as in the
        // production model, at fewer heads.
        let cases = [
            Case {
                what: "solo verify of 4, resuming from a row it also writes",
                sv: 128, h_k: 2, h_v: 6, n_seq_tokens: 4, checkpoints: true, cache_rows: 5,
                resume: &[2], write: &[0, 1, 2, 3],
            },
            Case {
                what: "4 lanes verifying 3 each, checkpoint-plane order",
                sv: 128, h_k: 2, h_v: 6, n_seq_tokens: 3, checkpoints: true, cache_rows: 20,
                resume: &[1, 5, 13, 18], write: &[0, 5, 10, 15, 1, 6, 11, 16, 2, 7, 12, 17],
            },
            Case {
                what: "3 lanes decoding one token in place",
                sv: 128, h_k: 2, h_v: 6, n_seq_tokens: 1, checkpoints: false, cache_rows: 6,
                resume: &[4, 0, 2], write: &[4, 0, 2],
            },
            Case {
                what: "prefill chunk of 7 into another row",
                sv: 64, h_k: 4, h_v: 4, n_seq_tokens: 7, checkpoints: false, cache_rows: 3,
                resume: &[1], write: &[2],
            },
        ];
        let failures: Vec<String> = cases
            .iter()
            .enumerate()
            .filter_map(|(i, case)| run(&runtime, case, 0x6d17 + i as u64))
            .collect();
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }
}

#[cfg(test)]
mod spatial_selection_tests {
    //! Malformed 2-D im2col and upscale nodes are refused at selection.
    use super::{extents_i32, select_kernel, KernelSel};
    use crate::cuda_exec::CudaGraphOptions;
    use crate::{BufferUsage, Context, InitParams, ScaleMode, Tensor, TensorType};

    /// Selects for `node` as built, which must succeed, then after each edit,
    /// which must not.
    fn refuses(tensors: &[Tensor], node: &Tensor, expected: fn(&KernelSel) -> bool, edits: &[(&str, fn(&mut Tensor))]) {
        let select = |t: &Tensor| select_kernel(tensors, t, CudaGraphOptions::default());
        assert!(select(node).is_ok_and(|kernel| expected(&kernel)));
        for (what, edit) in edits {
            let mut t = node.clone();
            edit(&mut t);
            assert!(select(&t).is_err(), "{what} was accepted");
        }
    }

    #[test]
    fn malformed_spatial_nodes_are_refused() {
        let mut ctx = Context::new(InitParams { mem_size: 1 << 20, mem_buffer: None, no_alloc: false });
        let (leaf, act) = (BufferUsage::Weights, BufferUsage::Activations);
        let x = ctx.new_tensor(TensorType::F32, 4, &[8, 6, 3, 2], leaf).unwrap();
        let k = ctx.new_tensor(TensorType::F32, 4, &[3, 2, 3, 1], leaf).unwrap();
        let other_k = ctx.new_tensor(TensorType::F32, 4, &[3, 3, 2, 1], leaf).unwrap();
        let col = ctx.im2col(k, x, 1, 1, 0, 0, 1, 1, true, TensorType::F32, act).unwrap();
        let near = ctx.upscale_ext(x, 16, 12, 3, 2, ScaleMode::Nearest, false, false, act).unwrap();
        let bilinear = ctx.upscale_ext(x, 16, 12, 3, 2, ScaleMode::Bilinear, true, true, act).unwrap();
        let tensors = ctx.tensors();

        // Shapes stay contiguous, so only the shape check can refuse them.
        fn resize(t: &mut Tensor, axis: usize, ne: i64) {
            t.ne[axis] = ne;
            for i in 1..4 {
                t.nb[i] = t.nb[i - 1] * t.ne[i - 1] as usize;
            }
        }
        refuses(tensors, &tensors[col], |k| matches!(k, KernelSel::Im2col2d), &[
            ("is_2d of 2", |t| t.set_op_param_i32(6, 2)),
            ("is_2d of -1", |t| t.set_op_param_i32(6, -1)),
            ("ne0 other than IC * KH * KW", |t| resize(t, 0, 17)),
            ("ne3 other than N", |t| resize(t, 3, 1)),
        ]);
        // Same IC * KH * KW, other channel count.
        let mut t = tensors[col].clone();
        t.src[0] = Some(other_k);
        assert!(select_kernel(tensors, &t, CudaGraphOptions::default()).is_err(), "kernel channels");

        let edits: &[(&str, fn(&mut Tensor))] = &[
            ("an unpacked destination", |t| t.nb = t.nb.map(|nb| nb * 2)),
            ("an unaligned destination row", |t| t.nb[1] += 2),
            ("an unknown flag", |t| t.op_params[0] |= 1 << 10),
            ("the sign bit", |t| t.op_params[0] |= i32::MIN),
            ("an unknown mode", |t| t.op_params[0] = 7),
        ];
        refuses(tensors, &tensors[near], |k| matches!(k, KernelSel::UpscaleNearest), edits);
        refuses(tensors, &tensors[bilinear], |k| matches!(k, KernelSel::UpscaleBilinear { aa: true }), edits);

        assert_eq!(extents_i32(&tensors[x]).unwrap(), [8, 6, 3, 2]);
        let mut t = tensors[x].clone();
        t.ne[1] = i64::from(i32::MAX) + 1;
        assert!(extents_i32(&t).is_err(), "an extent past i32");
    }
}

#[cfg(test)]
mod touch_index_tests {
    //! The planner's indexes stand in for walks over the whole graph. They
    //! must answer exactly what the walks would, or a fusion sees a reader or
    //! a writer that is not there, or misses one that is.
    use super::{metadata_only, resolve_root, Readers, Touch, Touches};
    use crate::{BufferUsage, Context, Graph, InitParams, Tensor, TensorId, TensorType};

    /// The pairwise rule: the same root with overlapping ranges, or two
    /// resident roots whose context offsets overlap.
    fn overlap(tensors: &[Tensor], a: TensorId, b: TensorId) -> bool {
        let (ar, ao) = resolve_root(tensors, a).unwrap();
        let (br, bo) = resolve_root(tensors, b).unwrap();
        let (a0, b0) = if ar == br {
            (ao, bo)
        } else if let (Some(ap), Some(bp)) = (tensors[ar].data_offset, tensors[br].data_offset) {
            (ap + ao, bp + bo)
        } else {
            return false;
        };
        a0 < b0 + tensors[b].nbytes() && b0 < a0 + tensors[a].nbytes()
    }

    /// Every touch of `id`, by a walk over the graph and the pinned outputs.
    fn walk(tensors: &[Tensor], graph_nodes: &[TensorId], pinned: &[TensorId], id: TensorId) -> Vec<Touch> {
        let mut found = Vec::new();
        for &node in graph_nodes {
            let t = &tensors[node];
            if metadata_only(t) {
                continue;
            }
            if overlap(tensors, id, node) {
                found.push(Touch::Output(node));
            }
            for &src in t.src.iter().flatten() {
                if overlap(tensors, id, src) {
                    found.push(Touch::Source(node));
                }
            }
        }
        found.extend(pinned.iter().filter(|&&p| overlap(tensors, id, p)).map(|&p| Touch::Pinned(p)));
        found.sort_unstable();
        found
    }

    #[test]
    fn the_indexes_find_exactly_what_a_walk_over_the_graph_finds() {
        let mut ctx = Context::new(InitParams { mem_size: 1 << 20, mem_buffer: None, no_alloc: false });
        // Two resident roots side by side: a range at the end of one must not
        // reach into the other.
        let a = ctx.new_named_tensor("a", TensorType::F32, 1, &[1024], BufferUsage::State).unwrap();
        let b = ctx.new_named_tensor("b", TensorType::F32, 1, &[256], BufferUsage::State).unwrap();
        ctx.set_no_alloc(true);
        let x = ctx.new_named_tensor("x", TensorType::F32, 1, &[1024], BufferUsage::Activations).unwrap();
        let full = ctx.view_1d(x, 1024, 0).unwrap();
        let y = ctx.scale(full, 2.0, BufferUsage::Activations).unwrap();
        // One node writes all of `a`, so a query deep inside it has to walk
        // back past many short ranges that end before it.
        let mut outputs = vec![y, ctx.cpy(y, a, BufferUsage::State).unwrap()];
        let roots = [(a, 1024i64), (b, 256), (x, 1024), (y, 1024)];
        let mut seed = 0x51ce_u64;
        let mut next = |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        for _ in 0..120 {
            let (root, len) = roots[next(4) as usize];
            let n = 1 + next(len as u64 / 4) as i64;
            let at = next((len - n) as u64 + 1) as usize * 4;
            let view = ctx.view_1d(root, n, at).unwrap();
            let node = if next(3) == 0 {
                // A write into a resident root, from a range of `y`.
                let (dst, dst_len) = roots[next(2) as usize];
                let n = n.min(dst_len);
                let dst = ctx.view_1d(dst, n, next((dst_len - n) as u64 + 1) as usize * 4).unwrap();
                let src = ctx.view_1d(y, n, next((1024 - n) as u64 + 1) as usize * 4).unwrap();
                ctx.cpy(src, dst, BufferUsage::State).unwrap()
            } else {
                ctx.scale(view, 0.5, BufferUsage::Activations).unwrap()
            };
            outputs.push(node);
        }
        let mut graph = Graph::new();
        for &id in &outputs {
            graph.build_forward_expand(&ctx, id).unwrap();
        }
        let pinned = [outputs[5], outputs[40], ctx.view_1d(a, 16, 2048).unwrap(), ctx.view_1d(x, 8, 64).unwrap()];
        let tensors = ctx.tensors();
        let touches = Touches::new(tensors, &graph.nodes, &pinned).unwrap();
        let readers = Readers::new(tensors, &graph.nodes);

        let (mut resident_hits, mut planned_hits, mut deep_hits) = (0, 0, 0);
        for id in 0..tensors.len() {
            let mut got: Vec<Touch> = touches.of(tensors, id).unwrap().collect();
            got.sort_unstable();
            let want = walk(tensors, &graph.nodes, &pinned, id);
            assert_eq!(got, want, "touches of tensor {id}");
            let (root, offset) = resolve_root(tensors, id).unwrap();
            if tensors[root].data_offset.is_some() {
                resident_hits += want.len();
                if root == a && offset > 2048 && want.contains(&Touch::Output(outputs[1])) {
                    deep_hits += 1;
                }
            } else {
                planned_hits += want.len();
            }
            for &except in &graph.nodes {
                let walked = graph.nodes.iter().any(|&node| {
                    node != except && tensors[node].src.iter().flatten().any(|&src| src == id)
                });
                assert_eq!(readers.used_elsewhere(id, except), walked, "readers of {id} but {except}");
            }
        }
        // The case has to exercise both storages and the long range.
        assert!(
            resident_hits > 100 && planned_hits > 100 && deep_hits > 5,
            "resident {resident_hits} planned {planned_hits} deep {deep_hits}"
        );
    }
}

#[cfg(test)]
mod sampler_weigh_tests {
    //! The device weighs a row exactly as the sampler's reference does: the
    //! same sum, the same heaviest tokens with the same weights in the same
    //! order, and every weight, bit for bit, whenever the reference says the
    //! nucleus may reach past them. Raw rows come back as they went in.
    use std::ffi::c_void;

    use super::{
        check, cudaFree, cudaMalloc, cudaMemcpyAsync, cudaStreamSynchronize, read_rows, Runtime,
        CUDA_MEMCPY_HOST_TO_DEVICE,
    };
    use crate::sampler::{weigh_row, RowOut, RowReadout, RowWeights, WeighSpec};

    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }

        fn unit(&mut self) -> f32 {
            (self.next() >> 40) as f32 / (1u32 << 24) as f32
        }
    }

    /// Logit rows shaped like the cases the sampler meets.
    fn shaped(kind: usize, vocab: usize, rng: &mut Rng) -> Vec<f32> {
        match kind {
            // A model's row: a broad hump and a handful of strong tokens.
            0 => {
                let mut row: Vec<f32> = (0..vocab)
                    .map(|_| 6.0 * (rng.unit() + rng.unit() + rng.unit() - 1.5))
                    .collect();
                for _ in 0..8 {
                    row[rng.next() as usize % vocab] = 12.0 + 4.0 * rng.unit();
                }
                row
            }
            // Flat: a nucleus far wider than the candidates.
            1 => (0..vocab).map(|t| ((t * 37) % 101) as f32 * 0.05).collect(),
            // Coarse values: ties everywhere, at the threshold too.
            2 => (0..vocab).map(|_| (rng.next() % 9) as f32 * 0.5).collect(),
            // Masked: a third of the row is -inf.
            3 => (0..vocab)
                .map(|t| if t % 3 == 1 { f32::NEG_INFINITY } else { 4.0 * rng.unit() })
                .collect(),
            // Fewer finite tokens than candidates: the rest weigh 0 and are
            // taken in token order.
            4 => {
                let mut row = vec![f32::NEG_INFINITY; vocab];
                for _ in 0..10 {
                    row[rng.next() as usize % vocab] = 3.0 * rng.unit();
                }
                row
            }
            // One finite token.
            _ => {
                let mut row = vec![f32::NEG_INFINITY; vocab];
                row[rng.next() as usize % vocab] = 0.25;
                row
            }
        }
    }

    fn bits(weights: &RowWeights) -> (usize, u32, Vec<(u32, u32)>, Option<Vec<u32>>) {
        (
            weights.vocab,
            weights.sum.to_bits(),
            weights.top.iter().map(|&(token, w)| (token, w.to_bits())).collect(),
            weights.all.as_ref().map(|all| all.iter().map(|w| w.to_bits()).collect()),
        )
    }

    #[test]
    fn device_weights_equal_the_reference_bit_for_bit() {
        let runtime = Runtime::new().expect("a CUDA device");
        let state = &*runtime.state;
        let mut rng = Rng(0x5a3e_1d27);
        let mut checked = 0usize;
        let mut wide = 0usize;
        let mut narrow = 0usize;
        // The served vocabulary (not a multiple of the chunk), one below a
        // chunk, exactly one chunk, and a few chunks.
        for vocab in [248_320usize, 1000, 1024, 5000] {
            let stride = vocab + 7;
            let kinds = 6;
            // Every kind once, plus a raw row in the middle so the weighed
            // rows have to find their logits through the row map.
            let rows = kinds + 1;
            let raw_row = 3;
            let mut host = vec![0.0f32; rows * stride];
            let mut readout = Vec::with_capacity(rows);
            let mut kind = 0;
            for row in 0..rows {
                let logits = if row == raw_row {
                    shaped(0, vocab, &mut rng)
                } else {
                    let logits = shaped(kind, vocab, &mut rng);
                    kind += 1;
                    logits
                };
                host[row * stride..row * stride + vocab].copy_from_slice(&logits);
                if row == raw_row {
                    readout.push(RowReadout::Logits);
                    continue;
                }
                let strongest = (0..vocab)
                    .max_by(|&a, &b| logits[a].total_cmp(&logits[b]).then(b.cmp(&a)))
                    .unwrap() as u32;
                // Penalties on the row's maximum (so m moves), on tokens
                // nearby, and past the vocabulary (ignored).
                let mut penalties = vec![(strongest, 1.5f32)];
                for _ in 0..(row % 4) * 5 {
                    penalties.push((rng.next() as u32 % vocab as u32, 0.25 + rng.unit()));
                }
                penalties.push((vocab as u32 + 3, 2.0));
                penalties.sort_unstable_by_key(|&(token, _)| token);
                penalties.dedup_by_key(|&mut (token, _)| token);
                let (temperature, top_k, top_p) = match row % 4 {
                    0 => (0.7, 0, 0.9),
                    1 => (1.0, 0, 0.99),
                    2 => (0.6, 20, 0.95),
                    _ => (1.3, 0, 1.0),
                };
                readout.push(RowReadout::Weights(WeighSpec::new(
                    temperature,
                    top_k,
                    top_p,
                    penalties,
                )));
            }
            let bytes = host.len() * 4;
            let mut device: *mut c_void = std::ptr::null_mut();
            let got = unsafe {
                check(cudaMalloc(&mut device, bytes), "test logits").unwrap();
                check(
                    cudaMemcpyAsync(
                        device,
                        host.as_ptr() as *const c_void,
                        bytes,
                        CUDA_MEMCPY_HOST_TO_DEVICE,
                        state.stream,
                    ),
                    "test logits upload",
                )
                .unwrap();
                check(cudaStreamSynchronize(state.stream), "test logits sync").unwrap();
                let got = read_rows(state, device, vocab, stride, &readout);
                cudaFree(device);
                got.unwrap()
            };
            assert_eq!(got.len(), rows);
            for (row, (out, asked)) in got.iter().zip(&readout).enumerate() {
                let logits = &host[row * stride..row * stride + vocab];
                match (out, asked) {
                    (RowOut::Logits(back), RowReadout::Logits) => {
                        let back: Vec<u32> = back.iter().map(|v| v.to_bits()).collect();
                        let sent: Vec<u32> = logits.iter().map(|v| v.to_bits()).collect();
                        assert!(back == sent, "vocab {vocab} row {row}: the raw row changed");
                    }
                    (RowOut::Weights(device), RowReadout::Weights(spec)) => {
                        let reference = weigh_row(logits, spec).unwrap();
                        let (dv, ds, dt, da) = bits(device);
                        let (rv, rs, rt, ra) = bits(&reference);
                        assert_eq!(dv, rv, "vocab {vocab} row {row}: vocab");
                        assert_eq!(
                            ds, rs,
                            "vocab {vocab} row {row}: sum {} vs reference {}",
                            device.sum, reference.sum
                        );
                        if let Some(at) = dt.iter().zip(&rt).position(|(a, b)| a != b) {
                            panic!(
                                "vocab {vocab} row {row}: candidate {at} is {:?}, reference {:?}",
                                device.top[at], reference.top[at]
                            );
                        }
                        assert_eq!(dt.len(), rt.len(), "vocab {vocab} row {row}: candidates");
                        assert_eq!(da.is_some(), ra.is_some(), "vocab {vocab} row {row}: wide");
                        if let (Some(da), Some(ra)) = (&da, &ra) {
                            let differ = da.iter().zip(ra).filter(|(a, b)| a != b).count();
                            assert_eq!(differ, 0, "vocab {vocab} row {row}: {differ} weights differ");
                            wide += 1;
                        } else {
                            narrow += 1;
                        }
                        checked += 1;
                    }
                    _ => panic!("vocab {vocab} row {row}: came back as the wrong kind"),
                }
            }
        }
        // The cases have to reach both halves of the readback.
        assert_eq!(checked, 24);
        assert!(wide >= 4 && narrow >= 4, "wide {wide} narrow {narrow}");
    }
}

#[test]
fn splash_preloaded_runtime_captures_llm_op() {
    use makepad_ai_cuda::{driver, llm_ops, ptx_driver};
    let runtime = Runtime::new().expect("CUDA graph runtime initialization");
    let stream = runtime.state.stream;
    let device = ptx_driver::PtxDevice::primary(ptx_driver::current_device_ordinal().unwrap()).unwrap();
    let data = device.alloc(4).unwrap();
    device.upload(data, &3.0f32.to_le_bytes(), stream).unwrap();
    let ptr = data as usize as *mut c_void;
    driver::begin_stream_capture(stream, driver::CUDA_STREAM_CAPTURE_MODE_THREAD_LOCAL).unwrap();
    let status = unsafe { llm_ops::unary(ptr, ptr, 1, llm_ops::UNARY_SQR, stream) };
    let graph = driver::end_stream_capture(stream);
    assert_eq!(status, 0, "preloaded Splash op during CUDA Graph capture");
    let graph = graph.unwrap().instantiate().unwrap();
    graph.launch(stream).unwrap();
    let mut output = [0; 4];
    device.download(&mut output, data, stream).unwrap();
    drop(graph);
    device.free(data).unwrap();
    assert_eq!(f32::from_le_bytes(output), 9.0);
}

#[cfg(test)]
mod moe_graph_tests {
    use super::*;
    use crate::cuda_exec::{CudaExecRuntime, CudaGraphOptions};
    use crate::{BufferUsage, Context, GluOp, Graph, InitParams, SortOrder, TensorId, TensorType, UnaryOp};
    use makepad_ai_loader::quant::{self, f16_to_f32, f32_to_f16, f32_to_f16_rn, f8_e4m3_to_f32};
    use makepad_ai_loader::quant_iq;

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u32 {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (self.0 >> 33) as u32
        }
        fn unit(&mut self) -> f32 {
            (self.next() % 2_000_001) as f32 / 1_000_000.0 - 1.0
        }
        fn bytes(&mut self, n: usize) -> Vec<u8> {
            (0..n).map(|_| self.next() as u8).collect()
        }
    }

    fn f32_to_bf16(v: f32) -> u16 {
        let b = v.to_bits();
        ((b + 0x7fff + ((b >> 16) & 1)) >> 16) as u16
    }

    fn put_half(b: &mut [u8], at: usize, v: f32) {
        b[at..at + 2].copy_from_slice(&f32_to_f16(v).to_le_bytes());
    }

    fn random_weights(rng: &mut Rng, ty: TensorType, total_rows: usize, k: usize) -> (Vec<u8>, Vec<f32>) {
        let kind = moe_weight_kind(ty).expect("supported MoE weight type");
        let (blk_bytes, blk_elems, _) = kind.layout();
        let row_bytes = (k / blk_elems) * blk_bytes;
        let mut raw = vec![0u8; total_rows * row_bytes];
        let mut deq = vec![0f32; total_rows * k];
        for r in 0..total_rows {
            let row_raw = &mut raw[r * row_bytes..(r + 1) * row_bytes];
            let row_deq = &mut deq[r * k..(r + 1) * k];
            match ty {
                TensorType::F32 => {
                    for c in 0..k {
                        let v = rng.unit();
                        row_raw[c * 4..(c + 1) * 4].copy_from_slice(&v.to_le_bytes());
                        row_deq[c] = v;
                    }
                }
                TensorType::F16 => {
                    for c in 0..k {
                        let h = f32_to_f16(rng.unit());
                        row_raw[c * 2..(c + 1) * 2].copy_from_slice(&h.to_le_bytes());
                        row_deq[c] = f16_to_f32(h);
                    }
                }
                TensorType::BF16 => {
                    for c in 0..k {
                        let h = f32_to_bf16(rng.unit());
                        row_raw[c * 2..(c + 1) * 2].copy_from_slice(&h.to_le_bytes());
                        row_deq[c] = f32::from_bits(u32::from(h) << 16);
                    }
                }
                TensorType::F8E4M3 => {
                    for c in 0..k {
                        let mut b = rng.next() as u8;
                        if (b & 0x7f) == 0x7f {
                            b ^= 1;
                        }
                        if (b & 0x78) > 0x48 {
                            b = (b & 0x87) | 0x38;
                        }
                        row_raw[c] = b;
                        row_deq[c] = f8_e4m3_to_f32(b);
                    }
                }
                _ => {
                    for bi in 0..k / blk_elems {
                        let blk = &mut row_raw[bi * blk_bytes..(bi + 1) * blk_bytes];
                        blk.copy_from_slice(&rng.bytes(blk_bytes));
                        let d = 0.002 + (rng.next() % 1000) as f32 * 0.000008;
                        let dmin = d * 0.5;
                        match ty {
                            TensorType::Q4K | TensorType::Q5K => {
                                put_half(blk, 0, d);
                                put_half(blk, 2, dmin);
                            }
                            TensorType::Q6K => put_half(blk, 208, d),
                            TensorType::Q3K => put_half(blk, 108, d),
                            TensorType::Q8_0
                            | TensorType::IQ4Xs
                            | TensorType::IQ4Nl
                            | TensorType::IQ3S => put_half(blk, 0, d),
                            _ => unreachable!(),
                        }
                        let dst = &mut row_deq[bi * blk_elems..(bi + 1) * blk_elems];
                        match ty {
                            TensorType::Q4K => quant::dequantize_q4_k(blk, dst),
                            TensorType::Q5K => quant::dequantize_q5_k(blk, dst),
                            TensorType::Q6K => quant::dequantize_q6_k(blk, dst),
                            TensorType::Q8_0 => quant::dequantize_q8_0(blk, dst),
                            TensorType::Q3K => quant_iq::dequantize_q3_k(blk, dst),
                            TensorType::IQ4Xs => quant_iq::dequantize_iq4_xs(blk, dst),
                            TensorType::IQ4Nl => quant_iq::dequantize_iq4_nl(blk, dst),
                            TensorType::IQ3S => quant_iq::dequantize_iq3_s(blk, dst),
                            _ => unreachable!(),
                        }
                    }
                }
            }
        }
        (raw, deq)
    }

    fn tensor_with(ctx: &mut Context, name: &str, ty: TensorType, dims: &[i64], bytes: &[u8]) -> TensorId {
        let id = ctx
            .new_named_tensor(name.to_string(), ty, dims.len(), dims, BufferUsage::Weights)
            .expect("new weight tensor");
        ctx.tensor_data_mut(id).expect("weight data")[..bytes.len()].copy_from_slice(bytes);
        id
    }

    fn f32_bytes(v: &[f32]) -> Vec<u8> {
        v.iter().flat_map(|x| x.to_le_bytes()).collect()
    }

    fn i32_bytes(v: &[i32]) -> Vec<u8> {
        v.iter().flat_map(|x| x.to_le_bytes()).collect()
    }

    fn as_f32(b: &[u8]) -> Vec<f32> {
        b.chunks_exact(4)
            .map(|c| f32::from_le_bytes(c.try_into().unwrap()))
            .collect()
    }

    fn as_i32(b: &[u8]) -> Vec<i32> {
        b.chunks_exact(4)
            .map(|c| i32::from_le_bytes(c.try_into().unwrap()))
            .collect()
    }

    fn assert_close(label: &str, got: &[f32], want: &[f32], atol: f32, rtol: f32) {
        assert_eq!(got.len(), want.len(), "{label}: length mismatch");
        let mut worst = 0.0f32;
        let mut worst_i = 0usize;
        for (i, (&g, &w)) in got.iter().zip(want).enumerate() {
            assert!(g.is_finite(), "{label}[{i}] non-finite: {g}");
            let err = (g - w).abs();
            let tol = atol + rtol * w.abs();
            if err > tol && err > worst {
                worst = err;
                worst_i = i;
            }
        }
        assert_eq!(
            worst, 0.0,
            "{label}[{worst_i}]: got {} want {} (diff {worst})",
            got[worst_i], want[worst_i]
        );
    }

    fn quantize_act_q81(act: &[f32]) -> Vec<f32> {
        let mut out = vec![0.0f32; act.len()];
        for (src, dst) in act.chunks_exact(32).zip(out.chunks_exact_mut(32)) {
            let amax = src.iter().fold(0.0f32, |m, &v| m.max(v.abs()));
            let d = amax / 127.0;
            let d16 = f16_to_f32(f32_to_f16_rn(d));
            for (i, &v) in src.iter().enumerate() {
                let q = if amax != 0.0 {
                    (v / d).round().clamp(-127.0, 127.0)
                } else {
                    0.0
                };
                dst[i] = q * d16;
            }
        }
        out
    }

    fn cpu_mul_mat_id(
        w: &[f32],
        act: &[f32],
        ids: &[i32],
        k: usize,
        n: usize,
        ne11: usize,
        top_k: usize,
        m: usize,
        ids_stride: usize,
    ) -> Vec<f32> {
        let mut out = vec![0.0f32; m * top_k * n];
        for tok in 0..m {
            for slot in 0..top_k {
                let eid = ids[tok * ids_stride + slot] as usize;
                let a = &act[(tok * ne11 + (slot % ne11)) * k..][..k];
                for r in 0..n {
                    let wr = &w[(eid * n + r) * k..][..k];
                    out[(tok * top_k + slot) * n + r] =
                        wr.iter().zip(a).map(|(x, y)| (*x as f64) * (*y as f64)).sum::<f64>() as f32;
                }
            }
        }
        out
    }

    #[test]
    fn cuda_raw_fp8_decode_and_prefill() {
        let runtime = CudaExecRuntime::new().expect("CUDA runtime");
        let (n,k) = (32usize,96usize);
        let w: Vec<_> = (0..n*k).map(|i| [56,48,184,56][(i+i/k)%4]).collect();
        let arch = makepad_ai_cuda::ptx_driver::PtxDevice::primary(
            makepad_ai_cuda::ptx_driver::current_device_ordinal().unwrap()
        ).unwrap().arch;
        let native = makepad_ai_cuda::native_mma_enabled() && arch.supports_fp8_mma();
        for m in [1, MMV_MAX_COLUMNS, MMV_MAX_COLUMNS+1, 19, 128] {
            let mut ctx = Context::new(InitParams { mem_size: 1 << 20, mem_buffer: None, no_alloc: false });
            let input: Vec<f32> = (0..m*k).map(|i| if i%32 == 0 { 7.0 }
                else if (i+i/k)%3 == 0 { -2.0625 } else { 2.0625 }).collect();
            let a = tensor_with(&mut ctx, "w", TensorType::F8E4M3, &[k as i64,n as i64], &w);
            let b = tensor_with(&mut ctx, "x", TensorType::F32, &[k as i64,m as i64], &f32_bytes(&input));
            let out = ctx.mul_mat(a,b,BufferUsage::Activations).unwrap();
            let experts = tensor_with(&mut ctx, "experts", TensorType::F8E4M3, &[k as i64,n as i64,2], &w.repeat(2));
            let x = tensor_with(&mut ctx, "tokens", TensorType::F32, &[k as i64,1,m as i64], &f32_bytes(&input));
            let ids = tensor_with(&mut ctx, "ids", TensorType::I32, &[1,m as i64], &i32_bytes(&vec![1;m]));
            let grouped = ctx.mul_mat_id(experts,x,ids,BufferUsage::Activations).unwrap();
            let mut graph = Graph::new();
            for id in [out,grouped] { graph.build_forward_expand(&ctx,id).unwrap(); }
            let result = runtime.execute_raw_graph(&ctx,&graph,&[out,grouped],&[],&[out,grouped]).unwrap();
            // Peak 7 gives scale 1/64 for both the whole tensor and each K32
            // group. Only activation requantization rounds 2.0625 to 2.
            for (id, round) in [(out, native && m >= 16), (grouped, native && m >= MOE_GROUPED_MIN_M)] {
                let mut want = Vec::new();
                for row in input.chunks_exact(k) {
                    for col in w.chunks_exact(k) {
                        want.push(row.iter().zip(col).map(|(&x,&q)| {
                            let x = if round && x.abs() == 2.0625 { x.signum()*2.0 } else { x };
                            x*f8_e4m3_to_f32(q)
                        }).sum());
                    }
                }
                assert_close("raw FP8 matmul", &as_f32(&result[&id]), &want, 2e-4, 2e-4);
            }
        }
    }

    #[test]
    fn cuda_moe_ops_and_mul_mat_id_parity_across_formats_and_batches() {
        // This reference uses unrounded F32 activations even in a process
        // testing the separate E4M3 activation policy.
        let runtime = Runtime::with_grouped_fp8(false).expect("CUDA runtime");
        let mut rng = Rng(0x700e_c0da_0001);

        // 1. Standalone Argsort (Asc & Desc), TopK, SumRows, Clamp, Scale, Repeat.
        {
            let mut ctx = Context::new(InitParams {
                mem_size: 32 << 20,
                mem_buffer: None,
                no_alloc: false,
            });
            let (e, m, top_k) = (128usize, 6usize, 8usize);
            let mut x = vec![0f32; e * m];
            for v in &mut x {
                *v = rng.unit() * 4.0;
            }
            // Inject deliberate ties on token 0 to verify deterministic tie-breaking.
            x[3] = 2.5;
            x[17] = 2.5;
            x[99] = 2.5;
            let x_id = tensor_with(&mut ctx, "x", TensorType::F32, &[e as i64, m as i64], &f32_bytes(&x));
            let asc = ctx.argsort(x_id, BufferUsage::Activations).unwrap();
            ctx.tensor_mut(asc).unwrap().set_op_param_i32(0, SortOrder::Asc as i32);
            let desc = ctx.argsort(x_id, BufferUsage::Activations).unwrap();
            ctx.tensor_mut(desc).unwrap().set_op_param_i32(0, SortOrder::Desc as i32);
            let topk = ctx.top_k(x_id, top_k as i64, BufferUsage::Activations).unwrap();
            let summed = ctx.sum_rows(x_id, BufferUsage::Activations).unwrap();
            let clamped = ctx.clamp(x_id, -1.25, 1.5, BufferUsage::Activations).unwrap();
            let scaled = ctx.scale(clamped, 0.75, BufferUsage::Activations).unwrap();
            let rep_in = tensor_with(
                &mut ctx,
                "rep_in",
                TensorType::F32,
                &[1, 4, 1],
                &f32_bytes(&[1.0, 2.0, 3.0, 4.0]),
            );
            let repeated = ctx.repeat_4d(rep_in, 2, 4, 3, 1, BufferUsage::Activations).unwrap();

            let mut graph = Graph::new();
            for out in [asc, desc, topk, summed, scaled, repeated] {
                graph.build_forward_expand(&ctx, out).unwrap();
            }
            let pinned = [asc, desc, topk, summed, scaled, repeated];
            let res = runtime
                .execute_raw_graph(&ctx, &graph, &pinned, &[], &pinned)
                .expect("execute MoE utility ops");

            let got_asc = as_i32(&res[&asc]);
            let got_desc = as_i32(&res[&desc]);
            let got_topk = as_i32(&res[&topk]);
            for tok in 0..m {
                let row = &x[tok * e..(tok + 1) * e];
                let mut idx_asc: Vec<i32> = (0..e as i32).collect();
                idx_asc.sort_by(|&a, &b| {
                    row[a as usize]
                        .total_cmp(&row[b as usize])
                        .then_with(|| a.cmp(&b))
                });
                let mut idx_desc: Vec<i32> = (0..e as i32).collect();
                idx_desc.sort_by(|&a, &b| {
                    row[b as usize]
                        .total_cmp(&row[a as usize])
                        .then_with(|| a.cmp(&b))
                });
                assert_eq!(&got_asc[tok * e..(tok + 1) * e], &idx_asc[..], "argsort asc tok {tok}");
                assert_eq!(&got_desc[tok * e..(tok + 1) * e], &idx_desc[..], "argsort desc tok {tok}");
                assert_eq!(&got_topk[tok * top_k..(tok + 1) * top_k], &idx_desc[..top_k], "topk tok {tok}");
            }
            let want_sum: Vec<f32> = (0..m).map(|t| x[t * e..(t + 1) * e].iter().sum()).collect();
            assert_close("sum_rows", &as_f32(&res[&summed]), &want_sum, 1e-4, 1e-4);
            let want_scaled: Vec<f32> = x.iter().map(|&v| v.clamp(-1.25, 1.5) * 0.75).collect();
            assert_close("clamp+scale", &as_f32(&res[&scaled]), &want_scaled, 1e-6, 1e-6);
            let got_rep = as_f32(&res[&repeated]);
            assert_eq!(got_rep.len(), 2 * 4 * 3);
            for i2 in 0..3 {
                for i1 in 0..4 {
                    for i0 in 0..2 {
                        assert_eq!(got_rep[(i2 * 4 + i1) * 2 + i0], (i1 + 1) as f32);
                    }
                }
            }
        }

        // 2. Op::MulMatId parity across formats (Q4K, Q8_0, IQ4Xs, IQ3S, F8E4M3, BF16, F16, F32)
        //    and batch sizes m ∈ {1, 2, 4, 8, 16, 128} (hits both MMVQ and grouped GEMM).
        let formats = [
            (TensorType::Q4K, 2e-3f32, 1e-3f32),
            (TensorType::Q8_0, 2e-3, 1e-3),
            (TensorType::IQ4Xs, 2e-3, 1e-3),
            (TensorType::IQ3S, 2e-3, 1e-3),
            (TensorType::F8E4M3, 2e-4, 2e-4),
            (TensorType::BF16, 2e-4, 2e-4),
            (TensorType::F16, 2e-4, 2e-4),
            (TensorType::F32, 2e-4, 2e-4),
        ];
        let (k, n, n_experts, top_k) = (256usize, 32usize, 16usize, 4usize);
        for &(ty, atol, rtol) in &formats {
            let is_q = moe_weight_kind(ty).unwrap().is_quantized();
            let (w_raw, w_deq) = random_weights(&mut rng, ty, n_experts * n, k);
            for &m in &[1usize, 2, 4, 8, 16, 128] {
                // Only run m=128 on Q4K, IQ4Xs, IQ3S, F8E4M3 to keep test crisp (< 1s).
                if m == 128
                    && !matches!(
                        ty,
                        TensorType::Q4K | TensorType::IQ4Xs | TensorType::IQ3S | TensorType::F8E4M3
                    )
                {
                    continue;
                }
                let act: Vec<f32> = (0..m * k).map(|_| rng.unit()).collect();
                let mut ids = vec![0i32; m * top_k];
                for tok in 0..m {
                    for s in 0..top_k {
                        ids[tok * top_k + s] = ((tok * 5 + s * 3 + (rng.next() as usize)) % n_experts) as i32;
                    }
                }
                let mut ctx = Context::new(InitParams {
                    mem_size: 32 << 20,
                    mem_buffer: None,
                    no_alloc: false,
                });
                let w_id = tensor_with(&mut ctx, "w", ty, &[k as i64, n as i64, n_experts as i64], &w_raw);
                let act_id = tensor_with(&mut ctx, "act", TensorType::F32, &[k as i64, 1, m as i64], &f32_bytes(&act));
                let ids_id = tensor_with(&mut ctx, "ids", TensorType::I32, &[top_k as i64, m as i64], &i32_bytes(&ids));
                let out = ctx.mul_mat_id(w_id, act_id, ids_id, BufferUsage::Activations).unwrap();
                let mut graph = Graph::new();
                graph.build_forward_expand(&ctx, out).unwrap();
                let res = runtime
                    .execute_raw_graph(&ctx, &graph, &[out], &[], &[out])
                    .expect("mul_mat_id graph");
                let ref_act = if is_q { quantize_act_q81(&act) } else { act };
                let want = cpu_mul_mat_id(&w_deq, &ref_act, &ids, k, n, 1, top_k, m, top_k);
                assert_close(&format!("cuda mul_mat_id {} m={m}", ty.name()), &as_f32(&res[&out]), &want, atol, rtol);
            }
        }
    }

    #[test]
    fn cuda_moe_ffn_qwen35_and_minimax_graphs_with_fusions_and_capture() {
        let runtime = Runtime::with_grouped_fp8(false).expect("CUDA runtime");
        let mut rng = Rng(0x9a11_cafe_2026);
        let (n_embd, ff256, n_experts, top_k) = (256usize, 256usize, 16usize, 4usize);

        // Case A: Merged gate_up (`qwen35moe` / `Qwen4-35B-A3B`) + SoftMax router + CUDA Graph capture!
        for &m in &[1usize, 8, 16] {
            let (router_raw, router_deq) = random_weights(&mut rng, TensorType::F32, n_experts, n_embd);
            let (gu_raw, gu_deq) = random_weights(&mut rng, TensorType::IQ4Xs, n_experts * 2 * ff256, n_embd);
            let (dn_raw, dn_deq) = random_weights(&mut rng, TensorType::Q4K, n_experts * n_embd, ff256);

            let mut ctx = Context::new(InitParams {
                mem_size: 128 << 20,
                mem_buffer: None,
                no_alloc: false,
            });
            let x_in = ctx
                .new_named_tensor("x_in".to_string(), TensorType::F32, 2, &[n_embd as i64, m as i64], BufferUsage::Activations)
                .unwrap();
            let router_w = tensor_with(&mut ctx, "router_w", TensorType::F32, &[n_embd as i64, n_experts as i64], &router_raw);
            let gu_w = tensor_with(&mut ctx, "gu_w", TensorType::IQ4Xs, &[n_embd as i64, (2 * ff256) as i64, n_experts as i64], &gu_raw);
            let dn_w = tensor_with(&mut ctx, "dn_w", TensorType::Q4K, &[ff256 as i64, n_embd as i64, n_experts as i64], &dn_raw);

            let logits = ctx.mul_mat(router_w, x_in, BufferUsage::Activations).unwrap();
            let probs = ctx.soft_max(logits, BufferUsage::Activations).unwrap();
            let sel_full = ctx.argsort(probs, BufferUsage::Activations).unwrap();
            ctx.tensor_mut(sel_full).unwrap().set_op_param_i32(0, SortOrder::Desc as i32);
            let sf_t = ctx.tensor(sel_full).unwrap().clone();
            let sel = ctx
                .view_4d(sel_full, top_k as i64, sf_t.ne[1], sf_t.ne[2], sf_t.ne[3], sf_t.nb[1], sf_t.nb[2], sf_t.nb[3], 0)
                .unwrap();
            let probs_3d = ctx.reshape(probs, &[1, n_experts as i64, m as i64]).unwrap();
            let w_3d = ctx.get_rows(probs_3d, sel, BufferUsage::Activations).unwrap();
            let w_2d = ctx.reshape(w_3d, &[top_k as i64, m as i64]).unwrap();
            let w_sum = ctx.sum_rows(w_2d, BufferUsage::Activations).unwrap();
            let w_clamped = ctx.clamp(w_sum, 6.103_515_6e-5, f32::INFINITY, BufferUsage::Activations).unwrap();
            let w_norm = ctx.binary_like_a(Op::Div, w_2d, w_clamped, BufferUsage::Activations).unwrap();
            let weights = ctx.reshape(w_norm, &[1, top_k as i64, m as i64]).unwrap();

            let x_3d = ctx.reshape(x_in, &[n_embd as i64, 1, m as i64]).unwrap();
            let gu = ctx.mul_mat_id(gu_w, x_3d, sel, BufferUsage::Activations).unwrap();
            let gu_t = ctx.tensor(gu).unwrap().clone();
            let gate = ctx.view_3d(gu, ff256 as i64, gu_t.ne[1], gu_t.ne[2], gu_t.nb[1], gu_t.nb[2], 0).unwrap();
            let up = ctx.view_3d(gu, ff256 as i64, gu_t.ne[1], gu_t.ne[2], gu_t.nb[1], gu_t.nb[2], ff256 * 4).unwrap();
            let hidden = ctx.glu_split(gate, up, GluOp::Swiglu, BufferUsage::Activations).unwrap();
            let experts = ctx.mul_mat_id(dn_w, hidden, sel, BufferUsage::Activations).unwrap();
            let weighted = ctx.binary_like_a(Op::Mul, experts, weights, BufferUsage::Activations).unwrap();
            let wt = ctx.tensor(weighted).unwrap().clone();
            let mut moe_out = ctx.view_2d(weighted, wt.ne[0], wt.ne[2], wt.nb[2], 0).unwrap();
            for slot in 1..top_k {
                let v = ctx.view_2d(weighted, wt.ne[0], wt.ne[2], wt.nb[2], slot * wt.nb[1]).unwrap();
                moe_out = ctx.binary_like_a(Op::Add, moe_out, v, BufferUsage::Activations).unwrap();
            }

            let mut graph = Graph::new();
            graph.build_forward_expand(&ctx, moe_out).unwrap();
            let pinned = [sel, moe_out];
            let plan = plan_raw_graph(&ctx, &graph, &pinned, CudaGraphOptions::default()).expect("plan merged MoE");
            assert_eq!(plan.fused_moe_router, 1, "expected router fusion (m={m})");
            assert_eq!(plan.fused_moe_swiglu, 1, "expected merged gate_up SwiGLU fusion (m={m})");

            let arena = runtime.create_context_arena(&ctx).expect("arena");
            let arena_ref = ArenaRef {
                ro_dev: arena.ro_dev,
                ro_split: arena.ro_split,
                main_dev: arena.main_dev,
                main_size: arena.main_size,
                _keep: arena.state.clone(),
            };
            let view = ExecView {
                state: &runtime.state,
                arena: &arena_ref,
                ctx: &ctx,
                plan: &plan,
            };

            // Reserve MoE scratch ahead of capture, warm up once, then capture into a real CUDA Graph
            // and replay twice with completely different hidden states (different dynamic routing)!
            let need_acts = act_scratch_bytes(runtime.state.features.sm_count, CudaScratchSpec::default())
                .max(plan.moe_scratch_bytes);
            runtime.state.scratch_acts.borrow_mut().ensure(need_acts, "moe test act scratch").unwrap();
            let x_warm: Vec<f32> = (0..m * n_embd).map(|_| rng.unit()).collect();
            let _ = view.run(&[(x_in, f32_bytes(&x_warm))], &pinned).expect("eager warmup");

            let stream = runtime.state.stream;
            view.forget_quantized_activations();
            begin_stream_capture(stream, CUDA_STREAM_CAPTURE_MODE_RELAXED).expect("begin MoE graph capture");
            let guard = GraphCaptureGuard::open();
            view.dispatch_all().expect("dispatch MoE graph under capture");
            let graph_exec = end_stream_capture(stream)
                .expect("end MoE graph capture")
                .instantiate()
                .expect("instantiate MoE graph");
            drop(guard);

            for replay in 0..2 {
                let x_vec: Vec<f32> = (0..m * n_embd).map(|_| rng.unit()).collect();
                view.write_inputs(&[(x_in, f32_bytes(&x_vec))]).unwrap();
                graph_exec.launch(stream).expect("replay captured MoE graph");
                let out = view.read_outputs(&pinned, None).expect("read MoE outputs");

                // CPU reference for merged MoE FFN
                let mut want_ids = vec![0i32; m * top_k];
                let mut want_w = vec![0f32; m * top_k];
                for tok in 0..m {
                    let xv = &x_vec[tok * n_embd..(tok + 1) * n_embd];
                    let mut l = vec![0f32; n_experts];
                    for e in 0..n_experts {
                        let rw = &router_deq[e * n_embd..(e + 1) * n_embd];
                        l[e] = rw.iter().zip(xv).map(|(a, b)| (*a as f64) * (*b as f64)).sum::<f64>() as f32;
                    }
                    let mx = l.iter().copied().fold(f32::NEG_INFINITY, f32::max);
                    let exps: Vec<f32> = l.iter().map(|&v| (v - mx).exp()).collect();
                    let sm: f32 = exps.iter().sum();
                    let probs_v: Vec<f32> = exps.iter().map(|&v| v / sm).collect();
                    let mut idx: Vec<usize> = (0..n_experts).collect();
                    idx.sort_by(|&a, &b| probs_v[b].total_cmp(&probs_v[a]).then_with(|| a.cmp(&b)));
                    let sel_sm: f32 = idx[..top_k].iter().map(|&i| probs_v[i]).sum::<f32>().max(6.103_515_6e-5);
                    for s in 0..top_k {
                        want_ids[tok * top_k + s] = idx[s] as i32;
                        want_w[tok * top_k + s] = probs_v[idx[s]] / sel_sm;
                    }
                }
                let got_sel_raw = as_i32(&out[&sel]);
                for tok in 0..m {
                    let row = &got_sel_raw[tok * n_experts..tok * n_experts + top_k];
                    assert_eq!(row, &want_ids[tok * top_k..(tok + 1) * top_k], "m={m} replay={replay} tok={tok} ids");
                }
                let mut want_out = vec![0f32; m * n_embd];
                let x_q81 = quantize_act_q81(&x_vec);
                let gu_out = cpu_mul_mat_id(&gu_deq, &x_q81, &want_ids, n_embd, 2 * ff256, 1, top_k, m, top_k);
                let mut act_hidden = vec![0f32; m * top_k * ff256];
                for p in 0..m * top_k {
                    for j in 0..ff256 {
                        let g = gu_out[p * 2 * ff256 + j];
                        let u = gu_out[p * 2 * ff256 + ff256 + j];
                        act_hidden[p * ff256 + j] = (g / (1.0 + (-g).exp())) * u;
                    }
                }
                let act_q81 = quantize_act_q81(&act_hidden);
                let dn_out = cpu_mul_mat_id(&dn_deq, &act_q81, &want_ids, ff256, n_embd, top_k, top_k, m, top_k);
                for tok in 0..m {
                    for d in 0..n_embd {
                        let mut s = 0.0f32;
                        for slot in 0..top_k {
                            s += dn_out[(tok * top_k + slot) * n_embd + d] * want_w[tok * top_k + slot];
                        }
                        want_out[tok * n_embd + d] = s;
                    }
                }
                assert_close(
                    &format!("captured qwen35 MoE FFN m={m} replay={replay}"),
                    &as_f32(&out[&moe_out]),
                    &want_out,
                    5e-3,
                    3e-3,
                );
            }
            drop(graph_exec);
        }

        // Case B: Split gate/up (`MiniMax-M3` style: Sigmoid + renorm + scale + IQ3_S gate/up + F8_E4M3 down)
        {
            let m = 8usize;
            let ff256 = 256usize;
            let (router_raw, router_deq) = random_weights(&mut rng, TensorType::F32, n_experts, n_embd);
            let (gate_raw, gate_deq) = random_weights(&mut rng, TensorType::IQ3S, n_experts * ff256, n_embd);
            let (up_raw, up_deq) = random_weights(&mut rng, TensorType::IQ3S, n_experts * ff256, n_embd);
            let (dn_raw, dn_deq) = random_weights(&mut rng, TensorType::F8E4M3, n_experts * n_embd, ff256);
            let x_vec: Vec<f32> = (0..m * n_embd).map(|_| rng.unit()).collect();

            let mut ctx = Context::new(InitParams {
                mem_size: 128 << 20,
                mem_buffer: None,
                no_alloc: false,
            });
            let x_in = tensor_with(&mut ctx, "x_in", TensorType::F32, &[n_embd as i64, m as i64], &f32_bytes(&x_vec));
            let router_w = tensor_with(&mut ctx, "router_w", TensorType::F32, &[n_embd as i64, n_experts as i64], &router_raw);
            let gate_w = tensor_with(&mut ctx, "gate_w", TensorType::IQ3S, &[n_embd as i64, ff256 as i64, n_experts as i64], &gate_raw);
            let up_w = tensor_with(&mut ctx, "up_w", TensorType::IQ3S, &[n_embd as i64, ff256 as i64, n_experts as i64], &up_raw);
            let dn_w = tensor_with(&mut ctx, "dn_w", TensorType::F8E4M3, &[ff256 as i64, n_embd as i64, n_experts as i64], &dn_raw);

            let logits = ctx.mul_mat(router_w, x_in, BufferUsage::Activations).unwrap();
            let probs = ctx.unary(logits, UnaryOp::Sigmoid, BufferUsage::Activations).unwrap();
            let sel_full = ctx.argsort(probs, BufferUsage::Activations).unwrap();
            ctx.tensor_mut(sel_full).unwrap().set_op_param_i32(0, SortOrder::Desc as i32);
            let sf_t = ctx.tensor(sel_full).unwrap().clone();
            let sel = ctx
                .view_4d(sel_full, top_k as i64, sf_t.ne[1], sf_t.ne[2], sf_t.ne[3], sf_t.nb[1], sf_t.nb[2], sf_t.nb[3], 0)
                .unwrap();
            let probs_3d = ctx.reshape(probs, &[1, n_experts as i64, m as i64]).unwrap();
            let w_3d = ctx.get_rows(probs_3d, sel, BufferUsage::Activations).unwrap();
            let w_2d = ctx.reshape(w_3d, &[top_k as i64, m as i64]).unwrap();
            let w_sum = ctx.sum_rows(w_2d, BufferUsage::Activations).unwrap();
            let w_clamped = ctx.clamp(w_sum, 6.103_515_6e-5, f32::INFINITY, BufferUsage::Activations).unwrap();
            let w_norm = ctx.binary_like_a(Op::Div, w_2d, w_clamped, BufferUsage::Activations).unwrap();
            let weights = ctx.reshape(w_norm, &[1, top_k as i64, m as i64]).unwrap();
            let weights = ctx.scale(weights, 1.25, BufferUsage::Activations).unwrap();

            let x_3d = ctx.reshape(x_in, &[n_embd as i64, 1, m as i64]).unwrap();
            let up = ctx.mul_mat_id(up_w, x_3d, sel, BufferUsage::Activations).unwrap();
            let gate = ctx.mul_mat_id(gate_w, x_3d, sel, BufferUsage::Activations).unwrap();
            let hidden = ctx.glu_split(gate, up, GluOp::Swiglu, BufferUsage::Activations).unwrap();
            let experts = ctx.mul_mat_id(dn_w, hidden, sel, BufferUsage::Activations).unwrap();
            let weighted = ctx.binary_like_a(Op::Mul, experts, weights, BufferUsage::Activations).unwrap();
            let wt = ctx.tensor(weighted).unwrap().clone();
            let mut moe_out = ctx.view_2d(weighted, wt.ne[0], wt.ne[2], wt.nb[2], 0).unwrap();
            for slot in 1..top_k {
                let v = ctx.view_2d(weighted, wt.ne[0], wt.ne[2], wt.nb[2], slot * wt.nb[1]).unwrap();
                moe_out = ctx.binary_like_a(Op::Add, moe_out, v, BufferUsage::Activations).unwrap();
            }

            let mut graph = Graph::new();
            graph.build_forward_expand(&ctx, moe_out).unwrap();
            let pinned = [sel, moe_out];
            let plan = plan_raw_graph(&ctx, &graph, &pinned, CudaGraphOptions::default()).expect("plan split MoE");
            assert_eq!(plan.fused_moe_router, 1, "expected sigmoid+scale router fusion");
            assert_eq!(plan.fused_moe_swiglu, 1, "expected split IQ3_S SwiGLU fusion");

            let out = runtime
                .execute_raw_graph(&ctx, &graph, &pinned, &[], &pinned)
                .expect("execute split MoE graph");

            let mut want_ids = vec![0i32; m * top_k];
            let mut want_w = vec![0f32; m * top_k];
            for tok in 0..m {
                let xv = &x_vec[tok * n_embd..(tok + 1) * n_embd];
                let mut probs_v = vec![0f32; n_experts];
                for e in 0..n_experts {
                    let rw = &router_deq[e * n_embd..(e + 1) * n_embd];
                    let lv = rw.iter().zip(xv).map(|(a, b)| (*a as f64) * (*b as f64)).sum::<f64>() as f32;
                    probs_v[e] = 1.0 / (1.0 + (-lv).exp());
                }
                let mut idx: Vec<usize> = (0..n_experts).collect();
                idx.sort_by(|&a, &b| probs_v[b].total_cmp(&probs_v[a]).then_with(|| a.cmp(&b)));
                let sel_sm: f32 = idx[..top_k].iter().map(|&i| probs_v[i]).sum::<f32>().max(6.103_515_6e-5);
                for s in 0..top_k {
                    want_ids[tok * top_k + s] = idx[s] as i32;
                    want_w[tok * top_k + s] = (probs_v[idx[s]] / sel_sm) * 1.25;
                }
            }
            let x_q81 = quantize_act_q81(&x_vec);
            let g_out = cpu_mul_mat_id(&gate_deq, &x_q81, &want_ids, n_embd, ff256, 1, top_k, m, top_k);
            let u_out = cpu_mul_mat_id(&up_deq, &x_q81, &want_ids, n_embd, ff256, 1, top_k, m, top_k);
            let act_hidden: Vec<f32> = g_out
                .iter()
                .zip(&u_out)
                .map(|(&g, &u)| (g / (1.0 + (-g).exp())) * u)
                .collect();
            let dn_out = cpu_mul_mat_id(&dn_deq, &act_hidden, &want_ids, ff256, n_embd, top_k, top_k, m, top_k);
            let mut want_out = vec![0f32; m * n_embd];
            for tok in 0..m {
                for d in 0..n_embd {
                    let mut s = 0.0f32;
                    for slot in 0..top_k {
                        s += dn_out[(tok * top_k + slot) * n_embd + d] * want_w[tok * top_k + slot];
                    }
                    want_out[tok * n_embd + d] = s;
                }
            }
            assert_close("split MiniMax-style IQ3_S+F8E4M3 MoE FFN", &as_f32(&out[&moe_out]), &want_out, 5e-3, 3e-3);
        }
    }
}

// The CED schedule has two independently replayable graphs. Cache positions,
// stage input and Engram rows change between launches, never their addresses.
mod deepseek_v41 {
    use super::*;
    use std::ops::Range;
    use crate::{Csa2Mode, DeepSeekV41Runtime, LlamaModel};
    use crate::deepseek_v41_runtime::{Stage, StageBackend, Step, delta_payload};
    use crate::pipeline::CedKvDeltaPayload;
    use makepad_ai_cuda::splash_llm_csa2::*;
    use makepad_ai_cuda::splash_llm_qwen4::{
        try_mhc_collapse_f32, try_mhc_single_pass_pre_rms_f32,
        try_mhc_single_pass_post_next_pre_f32, try_mhc_post_scatter_f32,
    };
    use makepad_ai_cuda::splash_llm_moe::{
        try_moe_router_topk_f32_with_bias, try_mul_mat_id_mmvq_fused_with_limit,
    };
    use makepad_ai_cuda::llm_ops::mmv_quant_q81_swiglu_with_limit;

    type Ptr = *mut c_void;

    struct Anchor {
        kv: Ptr,
        index: Ptr,
        rope: Ptr,
        ids: Ptr,
        count: Ptr,
        len: usize,
        selected_at: Option<usize>,
    }

    struct Buffers {
        token: Ptr,
        pos: Ptr,
        streams: Ptr,
        middle: Ptr,
        x: Ptr,
        y: Ptr,
        low: Ptr,
        q: Ptr,
        attn: Ptr,
        grouped: Ptr,
        key: Ptr,
        idx: Ptr,
        idx_q: Ptr,
        idx_w: Ptr,
        scores: Ptr,
        ids: Ptr,
        count: Ptr,
        packed: Ptr,
        index: Ptr,
        rotary: Ptr,
        router: Ptr,
        experts: Ptr,
        weights: Ptr,
        hidden: Ptr,
        down: Ptr,
        scaled: Ptr,
        shared: Ptr,
        q81: Ptr,
        logits: Ptr,
        engrams: BTreeMap<usize, Ptr>,
        anchors: BTreeMap<usize, Anchor>,
    }

    impl Buffers {
        // Lay out the same aligned byte ranges first for sizing and then
        // relative to the final, address-stable device allocation.
        fn layout(stage: &Stage, base: Ptr) -> (Self, usize) {
            let c = &stage.cfg;
            let (d, k, f, ctx) = (c.n_embd, c.top_k, c.n_ff, c.context_length);
            let stride = c.index_topk + c.n_win;
            let mut size = 0;
            let mut bytes = |n| {
                let ptr = base.wrapping_byte_add(size);
                size += align_256(n);
                ptr
            };
            let mut anchors = BTreeMap::new();
            for i in stage.layers.clone() {
                anchors.entry(stage.anchor(i)).or_insert_with(|| Anchor {
                    kv: bytes(ctx * 288), index: bytes(ctx * 132),
                    rope: bytes(if c.d_rope_separate { 128 * ctx } else { 0 }),
                    ids: bytes(4 * stride), count: bytes(4), len: 0, selected_at: None,
                });
            }
            let engram_width = c.engram_dim * 24;
            let engrams = c.engram_layers.iter().filter(|i| stage.layers.contains(i))
                .map(|&i| (i, bytes(4 * engram_width))).collect();
            let max_k = [d, f, c.q_lora_rank, 32768 / c.o_groups, c.o_groups * c.o_lora_rank, engram_width]
                .into_iter().max().unwrap();
            let q81 = bytes(moe_q81_scratch_bytes(max_k, 1, 1).max(moe_q81_scratch_bytes(f, k, 1)));
            let mut floats = |n| bytes(n * 4);
            let b = Self {
                token: floats(1), pos: floats(1), streams: floats(4 * d), middle: floats(4 * d),
                x: floats(d), y: floats(d), low: floats(c.q_lora_rank), q: floats(64 * 576),
                attn: floats(64 * 512), grouped: floats(c.o_groups * c.o_lora_rank),
                key: floats(576.max(d)), idx: floats(128.max(d)), idx_q: floats(4096), idx_w: floats(32),
                scores: floats(ctx.max(stride)), ids: floats(stride), count: floats(1),
                packed: floats(72), index: floats(33), rotary: floats(32),
                router: floats(c.n_experts), experts: floats(k), weights: floats(k),
                hidden: floats(f * k), down: floats(d * k), scaled: floats(d * k), shared: floats(f),
                logits: floats(c.n_vocab), engrams, anchors, q81,
            };
            (b, size)
        }
    }

    struct Gpu {
        ordinal: i32,
        graphs: [Option<CudaGraphExec>; 2],
        capture: bool,
        arena: Arena,
        b: Buffers,
    }

    // SAFETY: this private stage uniquely owns its arena, device state, stream
    // and graphs. No Rc or device pointer escapes. Transfers finish before
    // returning, and each entry point rebinds the primary context after a move.
    unsafe impl Send for Gpu {}

    impl Drop for Gpu {
        fn drop(&mut self) {
            let _ = self.bind();
        }
    }

    impl DeepSeekV41Runtime {
        /// Preload all Splash kernels and IQ tables before creating the stage.
        /// With capture enabled, reuse one graph per phase across token positions.
        pub fn cuda_stage(model: &LlamaModel, layers: Range<usize>, capture: bool) -> Result<Self> {
            let mut rt = Self::load_stage(model, layers)?;
            let c = rt.config();
            if c.index_topk != 512 || c.n_embd > 5120 || c.top_k > MOE_MAX_TOP_K {
                return Err(LlamaError::unsupported("unsupported DeepSeek CUDA geometry"));
            }
            let device = Runtime::new()?;
            let ctx = &rt.weights().ctx;
            let (_, size) = Buffers::layout(&rt.stage, std::ptr::null_mut());
            let start = align_256(ctx.mem_size());
            let arena = device.create_context_arena_sized(ctx, start + size, &mut |_, _| {})?;
            let (b, _) = Buffers::layout(&rt.stage, arena.ptr_at(start, size)?);
            let ordinal = makepad_ai_cuda::ptx_driver::current_device_ordinal().map_err(LlamaError::format)?;
            drop(device);
            assert_eq!(Rc::strong_count(&arena.state), 1);
            rt.backend = Box::new(Gpu { ordinal, graphs: [None, None], capture, arena, b });
            Ok(rt)
        }
    }

    struct Launch<'a> {
        gpu: &'a Gpu,
        stage: &'a Stage,
        stream: cudaStream_t,
    }

    impl Launch<'_> {
        fn tensor(&self, name: &str) -> Result<(&Tensor, Ptr)> {
            let t = &self.stage.weights.ctx.tensors()[self.stage.id(name)?];
            let base = t.data_offset.ok_or_else(|| LlamaError::format("unallocated stage tensor"))?;
            Ok((t, self.gpu.arena.ptr_at(base, t.nbytes())?))
        }

        fn weight(&self, name: &str) -> Result<Ptr> {
            Ok(self.tensor(name)?.1)
        }

        fn mv(&self, name: &str, x: Ptr, y: Ptr) -> Result<()> {
            self.group_mv(name, 0, x, y)
        }

        fn group_mv(&self, name: &str, group: usize, x: Ptr, y: Ptr) -> Result<()> {
            let (t, p) = self.tensor(name)?;
            let (k, n) = (t.ne[0] as usize, t.ne[1] as usize);
            let w = p.wrapping_byte_add(group * t.nb[2]);
            // SAFETY: inventory validates matrix extents, group and activation
            // widths. The arena outlives all graph launches on this stream.
            unsafe {
                if t.desc.ty == TensorType::F32 {
                    return check(mmv_f32(w.cast(), x.cast(), y.cast(), k as i32, n as i32, 1,
                        k, k, n, self.stream), name);
                }
                let kind = quant_kind(t.desc.ty).ok_or_else(|| LlamaError::unsupported(name))?;
                let tmp = self.gpu.b.q81;
                check(quantize_q81(x.cast(), tmp, k as i32, self.stream), "DeepSeek Q8_1")?;
                check(mmv_quant_q81(kind, w, tmp, y.cast(), k as i32, n as i32, 1,
                    t.nb[1], n, self.stream), name)
            }
        }

        fn rms(&self, x: Ptr, name: &str, n: usize) -> Result<()> {
            let w = self.weight(name)?;
            let row = n * 4;
            // SAFETY: a single contiguous f32 row, reduced before in-place scaling.
            check(unsafe { rms_norm_mul(x, w, std::ptr::null(), x, n as i32, 1, 1, 1,
                self.stage.cfg.rms_norm_eps, row, row, row, row, row, row,
                row, row, row, n as i32, 1, 1, 1, 0, 0, 0, 1, 1, 1, 1, self.stream) }, name)
        }

        fn rope(&self, x: Ptr, heads: usize) -> Result<()> {
            let c = &self.stage.cfg;
            let (start, stride) = if c.d_rope_separate { (heads * 512, 64) } else { (448, 512) };
            let tail = x.wrapping_byte_add(start * 4);
            let row = stride * 4;
            let batch = heads * row;
            // SAFETY: each lane rotates a distinct pair in the 64-channel suffix.
            check(unsafe { rope_multi(tail, self.gpu.b.pos.cast(), tail, 64, heads as i32, 1, 1,
                0, 64, 32, 0, 0, 0, c.rope_freq_base, 1., 0., 1., 0., 0.,
                4, row, batch, batch, 4, row, batch, batch, self.stream) }, "DeepSeek RoPE")
        }

        fn append(&self, i: usize, a: &Anchor) -> Result<()> {
            let b = &self.gpu.b;
            self.mv(&format!("blk.{i}.attn_kv.weight"), b.x, b.key)?;
            let norm = format!("blk.{i}.attn_kv_a_norm.weight");
            if self.stage.tensors.get(&norm).is_some() { self.rms(b.key, &norm, 512)?; }
            self.rope(b.key, 1)?;
            self.mv(&format!("blk.{i}.attn_idx_k.weight"), b.x, b.idx)?;
            let separate = self.stage.cfg.d_rope_separate;
            let rotary = separate.then_some((b.key.wrapping_byte_add(2048).cast_const(), b.rotary));
            check(try_csa2_quantize_kv_fp4(b.key, b.idx, b.packed, b.index, rotary, 1, self.stream), "CSA2 pack")?;
            // SAFETY: set_rows mode 0 copies 32-bit words verbatim. Position
            // is validated against all three cache capacities before launch.
            let store = |src: Ptr, dst: Ptr, bytes: usize| check(unsafe {
                set_rows(0, src, b.pos.cast(), dst, (bytes / 4) as i32, 1, bytes, bytes, self.stream)
            }, "CSA2 append");
            store(b.packed, a.kv, 288)?;
            store(b.index, a.index, 132)?;
            if separate { store(b.rotary, a.rope, 128)?; }
            Ok(())
        }

        fn attention(&self, i: usize) -> Result<()> {
            let b = &self.gpu.b;
            let c = &self.stage.cfg;
            let name = |part: &str| format!("blk.{i}.attn_{part}.weight");
            let a = &b.anchors[&self.stage.anchor(i)];
            let mode = c.csa2_modes[i];
            if mode == Csa2Mode::Full && i != c.num_encoder_layers { self.append(i, a)?; }
            self.mv(&name("q_a"), b.x, b.low)?;
            self.rms(b.low, &name("q_a_norm"), c.q_lora_rank)?;
            self.mv(&name("q_b"), b.low, b.q)?;
            self.rope(b.q, 64)?;
            let stride = (c.index_topk + c.n_win) as u32;
            if mode != Csa2Mode::Reuse {
                self.mv(&name("idx_q"), b.low, b.idx_q)?;
                self.mv(&name("idx_w"), b.x, b.idx_w)?;
                let pool = if mode == Csa2Mode::Full {
                    Csa2Candidates::Full { capacity: c.context_length as u32 }
                } else {
                    Csa2Candidates::Reindex { indices: a.ids, counts: a.count, stride }
                };
                check(try_csa2_indexer_score_f32(b.idx_q, b.idx_w, a.index, b.pos, pool,
                    b.scores, 1, self.stream), "CSA2 score")?;
                check(try_csa2_select_topk_i32(b.scores, b.pos, pool, b.ids, b.count,
                    c.n_win as u32, 1, self.stream), "CSA2 select")?;
                // SAFETY: the parent remains intact until selection finishes.
                for (src, dst, size) in [(b.ids, a.ids, stride as usize * 4), (b.count, a.count, 4)] {
                    check(unsafe { cudaMemcpyAsync(dst, src, size, CUDA_MEMCPY_DEVICE_TO_DEVICE, self.stream) },
                        "CSA2 selection")?;
                }
            }
            let rotary = c.d_rope_separate.then_some((b.q.wrapping_byte_add(32768 * 4).cast_const(), a.rope.cast_const()));
            let scale = (if c.d_rope_separate { 576f32 } else { 512f32 }).sqrt().recip();
            check(try_csa2_sparse_attn_d512_fp4(b.q, a.kv, rotary, a.ids, a.count, stride,
                scale, b.attn, 1, self.stream), "CSA2 sparse attention")?;
            for g in 0..c.o_groups {
                self.group_mv(&name("output_a"), g, b.attn.wrapping_byte_add(g * (32768 / c.o_groups) * 4),
                    b.grouped.wrapping_byte_add(g * c.o_lora_rank * 4))?;
            }
            self.mv(&name("output_b"), b.grouped, b.y)
        }

        fn moe(&self, i: usize) -> Result<()> {
            let b = &self.gpu.b;
            let c = &self.stage.cfg;
            let (d, f, k) = (c.n_embd, c.n_ff, c.top_k);
            let name = |part: &str| format!("blk.{i}.ffn_{part}.weight");
            self.mv(&name("gate_inp"), b.x, b.router)?;
            let bias = self.weight(&format!("blk.{i}.exp_probs_b"))?;
            let merged = self.stage.tensors.get(&name("gate_up_exps")).is_some();
            let (up, up_ptr) = self.tensor(&name(if merged { "gate_up_exps" } else { "up_exps" }))?;
            let (u, g) = if merged {
                (up_ptr.wrapping_byte_add(f * up.nb[1]), up_ptr)
            } else {
                let (gate, ptr) = self.tensor(&name("gate_exps"))?;
                if gate.desc.ty != up.desc.ty { return Err(LlamaError::unsupported("mixed routed gate/up types")); }
                (up_ptr, ptr)
            };
            let (down, down_ptr) = self.tensor(&name("down_exps"))?;
            let (shared, su) = self.tensor(&name("up_shexp"))?;
            let (gate, sg) = self.tensor(&name("gate_shexp"))?;
            if shared.desc.ty != gate.desc.ty { return Err(LlamaError::unsupported("mixed shared gate/up types")); }
            let sk = quant_kind(shared.desc.ty).ok_or_else(|| LlamaError::unsupported("shared expert type"))?;
            let s = self.stream;
            // SAFETY: indices come from the router over exactly the resident
            // expert count. The two projections use the tensor's own row and
            // expert strides, including both halves of a merged gate/up.
            unsafe {
                check(try_moe_router_topk_f32_with_bias(b.router.cast(), b.experts.cast(), b.weights.cast(),
                    c.n_experts as i32, k as i32, 1, MoeGatingMode::SqrtSoftplus, true,
                    c.routed_scaling_factor, c.n_experts, k, k, bias.cast(), s), "DeepSeek router")?;
                for (t, up, gate, x, out, width, n, rows) in [
                    (up, u, g, b.x, b.hidden, d, f, 1),
                    (down, down_ptr, std::ptr::null_mut(), b.hidden, b.down, f, d, k),
                ] {
                    let kind = moe_weight_kind(t.desc.ty).ok_or_else(|| LlamaError::unsupported("expert type"))?;
                    let act = if kind.is_quantized() {
                        check(try_moe_quantize_q81(x.cast(), b.q81, width as i32, rows as i32,
                            1, width * 4, width * rows * 4, s), "DeepSeek expert quantization")?;
                        b.q81
                    } else { x };
                    check(try_mul_mat_id_mmvq_fused_with_limit(kind, up, gate, act, b.experts.cast(),
                        out.cast(), width as i32, n as i32, rows as i32, k as i32, 1,
                        t.nb[1], t.nb[2], width * 4, width * rows * 4, k * 4, n * 4,
                        n * k * 4, c.swiglu_limit, s), "DeepSeek routed expert")?;
                }
                check(quantize_q81(b.x.cast(), b.q81, d as i32, s), "DeepSeek shared Q8_1")?;
                check(mmv_quant_q81_swiglu_with_limit(sk, su, sg, b.q81, b.shared.cast(),
                    d as i32, f as i32, 1, shared.nb[1], gate.nb[1], c.swiglu_limit, s), "shared SwiGLU")?;
                self.mv(&name("down_shexp"), b.shared, b.y)?;
                let row = d * 4;
                let batch = row * k;
                check(binary(BIN_MUL, b.down, b.weights, b.scaled, d as i32, k as i32, 1, 1,
                    1, k as i32, 1, 1, 4, row, batch, batch, 4, 4, k * 4, k * 4,
                    4, row, batch, batch, s), "DeepSeek routed scaling")?;
                check(try_sum_rows_f32(b.scaled.cast(), b.down.cast(), k as i32, d as i32,
                    1, 1, row, 4, batch, batch, 4, row, row, s), "DeepSeek expert sum")?;
                check(binary(BIN_ADD, b.down, b.y, b.y, d as i32, 1, 1, 1, d as i32, 1, 1, 1,
                    4, row, row, row, 4, row, row, row, 4, row, row, row, s), "DeepSeek shared add")
            }
        }

        fn dispatch(&self, step: &Step<'_>) -> Result<()> {
            let c = &self.stage.cfg;
            let b = &self.gpu.b;
            let d = c.n_embd;
            let s = self.stream;
            if step.layers.start == 0 {
                let (t, p) = self.tensor("token_embd.weight")?;
                let row = d * 4;
                // SAFETY: the token was checked against the vocabulary before
                // upload. Each of the four streams receives one embedded row.
                unsafe {
                    let status = match t.desc.ty {
                        TensorType::F32 => get_rows_f32(p, b.token.cast(), b.streams, d as i32, 1, t.nb[1], row, s),
                        TensorType::F16 | TensorType::BF16 => get_rows_16(i32::from(t.desc.ty == TensorType::BF16),
                            p, b.token.cast(), b.streams, d as i32, 1, t.nb[1], row, s),
                        ty => get_rows_quant(quant_kind(ty).ok_or_else(|| LlamaError::unsupported("embedding type"))?,
                            p, b.token.cast(), b.streams, d as i32, 1, t.nb[1], row, s),
                    };
                    check(status, "DeepSeek embed")?;
                    for j in 1..4 {
                        check(cudaMemcpyAsync(b.streams.wrapping_byte_add(j * row), b.streams, row,
                            CUDA_MEMCPY_DEVICE_TO_DEVICE, s), "DeepSeek stream initialization")?;
                    }
                }
            }
            let collapse = || check(try_mhc_collapse_f32(b.streams, b.x, d, 4, 1, 0.25, s), "mHC collapse");
            let mix = |i| check(try_mhc_single_pass_pre_rms_f32(b.streams,
                self.weight(&format!("blk.{i}.hc_attn_pre.weight"))?,
                self.weight(&format!("blk.{i}.attn_norm.weight"))?, b.x, d, 1, c.rms_norm_eps, s), "mHC pre");
            for i in step.layers.clone() {
                let w = |name: &str| self.weight(&format!("blk.{i}.{name}.weight"));
                if let Some(&rows) = b.engrams.get(&i) {
                    collapse()?;
                    self.mv(&format!("blk.{i}.engram.k_proj.weight"), rows, b.key)?;
                    self.mv(&format!("blk.{i}.engram.v_proj.weight"), rows, b.idx)?;
                    check(try_engram_gate_inject_f32(b.x, b.key, b.idx, w("engram.q_norm")?,
                        w("engram.k_norm")?, w("engram.post")?, b.streams, d as u32, 1,
                        c.rms_norm_eps, s), "DeepSeek Engram")?;
                }
                mix(i)?;
                self.attention(i)?;
                check(try_mhc_single_pass_post_next_pre_f32(b.streams, b.y, w("hc_attn_res")?,
                    w("hc_attn_post")?, w("hc_ffn_pre")?, w("ffn_norm")?, b.middle, b.x, d, 1,
                    c.rms_norm_eps, s), "mHC attention to MoE")?;
                self.moe(i)?;
                check(try_mhc_post_scatter_f32(b.middle, b.y, w("hc_ffn_res")?,
                    w("hc_ffn_post")?, b.streams, d, 4, 1, false, s), "mHC FFN post")?;
            }
            if step.project_bridge {
                let i = c.num_encoder_layers;
                if self.stage.tensors.get("enc_output_norm.weight").is_some() {
                    collapse()?;
                    self.rms(b.x, "enc_output_norm.weight", d)?;
                } else {
                    mix(i)?;
                }
                self.append(i, &b.anchors[&i])?;
            }
            if step.layers.end == c.n_layers() {
                collapse()?;
                self.rms(b.x, "output_norm.weight", d)?;
                self.mv("output.weight", b.x, b.logits)?;
            }
            Ok(())
        }
    }

    impl Gpu {
        fn bind(&self) -> Result<()> {
            // SAFETY: the ordinal is the primary context owning this arena.
            check(unsafe { cudaSetDevice(self.ordinal) }, "DeepSeek device")
        }

        // Host transfers are confined to stage boundaries, outside capture.
        fn upload<T: Copy>(&self, dst: Ptr, src: &[T]) -> Result<()> {
            let s = self.arena.state.stream;
            // SAFETY: callers transfer initialized scalar slices to their
            // matching buffers. Finish the copy while the borrow is live.
            unsafe {
                check(cudaMemcpyAsync(dst, src.as_ptr().cast(), std::mem::size_of_val(src),
                    CUDA_MEMCPY_HOST_TO_DEVICE, s), "DeepSeek upload")?;
                check(cudaStreamSynchronize(s), "DeepSeek upload sync")
            }
        }

        fn read<T: Copy + Default>(&self, src: Ptr, n: usize) -> Result<Vec<T>> {
            let mut out = vec![T::default(); n];
            let s = self.arena.state.stream;
            // SAFETY: only f32, u8 and i32 outputs are read and all bit patterns
            // are valid. The device range is checked before each transfer.
            unsafe {
                check(cudaMemcpyAsync(out.as_mut_ptr().cast(), src, n * std::mem::size_of::<T>(),
                    CUDA_MEMCPY_DEVICE_TO_HOST, s), "DeepSeek download")?;
                check(cudaStreamSynchronize(s), "DeepSeek download sync")?;
            }
            Ok(out)
        }
    }

    impl StageBackend for Gpu {
        fn run(&mut self, stage: &Stage, step: &Step<'_>) -> Result<Vec<f32>> {
            let c = &stage.cfg;
            self.bind()?;
            let phase = usize::from(step.layers.start >= c.num_encoder_layers);
            let s = self.arena.state.stream;
            let pos = step.pos;
            for (&i, a) in &self.b.anchors {
                let append = if i == c.num_encoder_layers { step.project_bridge } else { step.layers.contains(&i) };
                if append && a.len != pos {
                    return Err(LlamaError::format("noncontiguous CUDA cache append"));
                }
            }
            let first = step.layers.start;
            let a = &self.b.anchors[&stage.anchor(first)];
            if first == c.num_encoder_layers && a.len <= pos {
                return Err(LlamaError::format("missing decoder cache row"));
            }
            if c.csa2_modes[first] != Csa2Mode::Full && (a.len <= pos || a.selected_at != Some(pos)) {
                return Err(LlamaError::format("missing CUDA parent selection"));
            }
            self.upload(self.b.pos, &[pos as i32])?;
            if first == 0 {
                self.upload(self.b.token, &[step.token])?;
            } else {
                self.upload(self.b.streams, step.streams)?;
            }
            for (&i, rows) in &step.engrams { self.upload(self.b.engrams[&i], rows)?; }
            let launch = Launch { gpu: self, stage, stream: s };
            let err = |e| LlamaError::format(format!("DeepSeek graph: {e}"));
            if self.capture {
                if self.graphs[phase].is_none() {
                    begin_stream_capture(s, CUDA_STREAM_CAPTURE_MODE_RELAXED).map_err(err)?;
                    let guard = GraphCaptureGuard::open();
                    let dispatch = launch.dispatch(step);
                    let graph = end_stream_capture(s);
                    drop(guard);
                    dispatch?;
                    self.graphs[phase] = Some(graph.and_then(makepad_ai_cuda::CudaGraph::instantiate).map_err(err)?);
                }
                self.graphs[phase].as_ref().unwrap().launch(s).map_err(err)?;
            } else {
                launch.dispatch(step)?;
            }
            let out = if step.layers.end == c.n_layers() { self.read(self.b.logits, c.n_vocab)? }
                else { self.read(self.b.streams, 4 * c.n_embd)? };
            for (&i, a) in &mut self.b.anchors {
                if (i == c.num_encoder_layers && step.project_bridge)
                    || (i != c.num_encoder_layers && step.layers.contains(&i)) { a.len += 1; }
                if step.layers.clone().any(|j| stage.anchor(j) == i) { a.selected_at = Some(pos); }
            }
            Ok(out)
        }

        fn export(&self, stage: &Stage, anchor: usize, range: Range<usize>, selection: bool)
            -> Result<CedKvDeltaPayload> {
            self.bind()?;
            let a = self.b.anchors.get(&anchor).ok_or_else(|| LlamaError::format("unknown CUDA anchor"))?;
            if range.end > a.len || (selection && a.selected_at != Some(range.start)) {
                return Err(LlamaError::format("missing CUDA cache or selection"));
            }
            let mut kv = self.read::<u8>(a.kv.wrapping_byte_add(288 * range.start), 288 * range.len())?;
            if stage.cfg.d_rope_separate {
                let rope = self.read::<u8>(a.rope.wrapping_byte_add(128 * range.start), 128 * range.len())?;
                kv = kv.chunks_exact(288).zip(rope.chunks_exact(128)).flat_map(|(x, y)| x.iter().chain(y).copied()).collect();
            }
            let idx = self.read(a.index.wrapping_byte_add(132 * range.start), 132 * range.len())?;
            let ids = if selection {
                let n = self.read::<i32>(a.count, 1)?[0] as usize;
                if n > 512 + stage.cfg.n_win { return Err(LlamaError::format("invalid CUDA selection")); }
                self.read(a.ids, n)?
            } else { Vec::new() };
            Ok(delta_payload(anchor, stage.cfg.kv_stride_bytes(), kv, idx, ids))
        }

        fn import(&mut self, stage: &Stage, start: usize, delta: &CedKvDeltaPayload) -> Result<()> {
            self.bind()?;
            let i = delta.anchor_layer as usize;
            let a = self.b.anchors.get(&i).ok_or_else(|| LlamaError::format("unknown CUDA anchor"))?;
            if start > a.len || (start < a.len && delta.topk_count == 0) {
                return Err(LlamaError::format("noncontiguous CUDA delta"));
            }
            let dst = a.kv.wrapping_byte_add(start * 288);
            if start == a.len && stage.cfg.d_rope_separate {
                let mut kv = Vec::new();
                let mut rope = Vec::new();
                for row in delta.fp4_kv_bytes.chunks_exact(416) {
                    kv.extend_from_slice(&row[..288]);
                    rope.extend_from_slice(&row[288..]);
                }
                self.upload(dst, &kv)?;
                self.upload(a.rope.wrapping_byte_add(start * 128), &rope)?;
            } else if start == a.len {
                self.upload(dst, &delta.fp4_kv_bytes)?;
            }
            if start == a.len {
                self.upload(a.index.wrapping_byte_add(start * 132), &delta.fp8_k_idx_bytes)?;
            }
            if delta.topk_count != 0 {
                self.upload(a.ids, &delta.topk_indices)?;
                self.upload(a.count, &[delta.topk_count as i32])?;
            }
            let a = self.b.anchors.get_mut(&i).unwrap();
            if start == a.len { a.len += delta.token_count as usize; }
            a.selected_at = (delta.topk_count != 0).then_some(start);
            Ok(())
        }
    }

    #[test]
    fn deepseek_v41_cuda_graph_and_cpu_logits() -> Result<()> {
        let fixture = crate::MiniDeepSeekV41::new()?;
        let model = LlamaModel::load(fixture.path())?;
        let mut cpu = DeepSeekV41Runtime::new(&model)?;
        let mut eager = DeepSeekV41Runtime::cuda_stage(&model, 0..8, false)?;
        let mut graph = DeepSeekV41Runtime::cuda_stage(&model, 0..8, true)?;
        for rt in [&mut cpu, &mut eager, &mut graph] {
            rt.encoder_prefill(&[3, 5, 7])?;
            assert_eq!(rt.replay_rows().count(), 2);
        }
        let delta = eager.export_kv_delta(4, 0..3, false)?;
        assert_eq!(graph.export_kv_delta(4, 0..3, false)?, delta);
        assert!(delta.fp4_kv_bytes.iter().any(|&v| v != 0));
        assert!(delta.fp8_k_idx_bytes.iter().any(|&v| v != 0));
        let mut token = None;
        let streams = cpu.replay_rows().last().unwrap().1.to_vec();
        for step in 0..4 {
            // Extend the cache past the dense boundary without re-running
            // the entire encoder for hundreds of synthetic duplicate rows.
            if step == 3 {
                let extra = delta_payload(4, 288, delta.fp4_kv_bytes.repeat(170),
                    delta.fp8_k_idx_bytes.repeat(170), Vec::new());
                for rt in [&mut cpu, &mut eager, &mut graph] {
                    rt.import_kv_delta(5, &extra)?;
                }
            }
            let run = |rt: &mut DeepSeekV41Runtime| match step {
                0 => rt.bounded_replay(),
                3 => rt.decoder_step(514, &streams),
                _ => rt.decode_step(token.unwrap()),
            };
            let expected = run(&mut cpu)?;
            let actual = run(&mut eager)?;
            assert_eq!(actual, run(&mut graph)?);
            assert_eq!(expected.len(), actual.len());
            assert!(expected.iter().chain(&actual).all(|x| x.is_finite()));
            let max_abs = expected.iter().zip(&actual).map(|(a,b)| (a - b).abs()).fold(0., f32::max);
            eprintln!("DeepSeek V4.1 CPU/CUDA logit max_abs={max_abs}");
            assert!(max_abs < 2e-3, "max_abs={max_abs}, CPU {expected:?}, CUDA {actual:?}");
            let best = |x: &[f32]| x.iter().enumerate().max_by(|a,b| a.1.total_cmp(b.1)).unwrap().0;
            assert_eq!(best(&actual), best(&expected));
            token = Some(best(&actual) as u32);
        }
        let sparse = graph.export_kv_delta(4, 514..515, true)?;
        assert_eq!(sparse, eager.export_kv_delta(4, 514..515, true)?);
        assert!((512..=514).contains(&sparse.topk_count));
        assert!(sparse.topk_indices.contains(&513) && sparse.topk_indices.contains(&514));
        Ok(())
    }
}
