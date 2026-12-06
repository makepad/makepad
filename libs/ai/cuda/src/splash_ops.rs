//! The dense-op entry points (elementwise ops, RMS norms, RoPE, KV-cache
//! appends, attention, argmax) compiled from Splash into the CUDA primary
//! context. Each entry keeps its CUDA launcher's argument checks and return
//! codes; the kernels keep the CUDA arithmetic (see the .splash sources).
#![allow(clippy::missing_safety_doc, clippy::too_many_arguments)]
use crate::ptx_driver::{current_device_ordinal, stream_is_capturing, PtxDevice, PtxModule};
use crate::ptx_library::Library;
use crate::{cudaError_t, cudaStream_t};
use std::cell::RefCell;
use std::collections::{hash_map::Entry, HashMap};
use std::sync::{Arc, Mutex, OnceLock};

pub const OPS_SPLASH_SOURCES: &[(&str, &str)] = &[
    ("kernels/splash/ops_elem_norm.splash", include_str!("../kernels/splash/ops_elem_norm.splash")),
    ("kernels/splash/ops_attn.splash", include_str!("../kernels/splash/ops_attn.splash")),
];

const INVALID_VALUE: cudaError_t = 1;
const INVALID_CONFIGURATION: cudaError_t = 9;

thread_local! {
    static COMPILER: RefCell<Option<Library>> = const { RefCell::new(None) };
}

type Constants = &'static [(&'static str, u32)];
type ModuleKey = (&'static str, Constants);
struct DeviceCache {
    device: Arc<PtxDevice>,
    modules: Mutex<HashMap<ModuleKey, Arc<PtxModule>>>,
}

fn device(ordinal: i32) -> Result<Arc<DeviceCache>, String> {
    static DEVICES: OnceLock<Mutex<HashMap<i32, Arc<DeviceCache>>>> = OnceLock::new();
    let mut devices = DEVICES.get_or_init(Mutex::default).lock().unwrap_or_else(|e| e.into_inner());
    Ok(match devices.entry(ordinal) {
        Entry::Occupied(entry) => entry.get().clone(),
        Entry::Vacant(entry) => entry
            .insert(Arc::new(DeviceCache { device: PtxDevice::primary(ordinal)?, modules: Mutex::default() }))
            .clone(),
    })
}

fn compile(name: &'static str, constants: Constants, arch: makepad_script::shader_ir_compute::PtxArch)
    -> Result<makepad_script::shader_ir_compute::CompiledKernel, String> {
    COMPILER.with_borrow_mut(|compiler| {
        if compiler.is_none() {
            *compiler = Some(Library::new(OPS_SPLASH_SOURCES)?);
        }
        compiler.as_mut().unwrap().compile_constants(name, arch, constants)
    })
}

impl DeviceCache {
    fn cached(&self, key: ModuleKey) -> Option<Arc<PtxModule>> {
        self.modules.lock().unwrap_or_else(|e| e.into_inner()).get(&key).cloned()
    }

    fn module(&self, name: &'static str, constants: Constants, stream: cudaStream_t) -> Result<Arc<PtxModule>, String> {
        if let Some(module) = self.cached((name, constants)) {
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
            return Err(format!(
                "CUDA 900 {name}: missing PTX module during CUDA graph capture; preload the kernel before capture"
            ));
        }
        let compiled = compile(name, constants, self.device.arch)?;
        self.insert((name, constants), Arc::new(self.device.load_ptx(name, &compiled)?))
    }

    fn insert(&self, key: ModuleKey, module: Arc<PtxModule>) -> Result<Arc<PtxModule>, String> {
        Ok(self.modules.lock().unwrap_or_else(|e| e.into_inner()).entry(key).or_insert(module).clone())
    }
}

// RMS-norm variants (see `Rms` in ops_elem_norm.splash).
const RMS_BF16: Constants = &[];
const RMS_F32: Constants = &[("wsrc", 1)];
const RMS_F32_PRECISE: Constants = &[("wsrc", 1), ("form", 1)];
const RMS_QWEN3: Constants = &[("wsrc", 1), ("form", 2)];
const RMS_NO_SCALE: Constants = &[("wsrc", 2), ("form", 3)];
const RMS_NO_SCALE_PRECISE: Constants = &[("wsrc", 2), ("form", 4)];
const RMS_SLAB: Constants = &[("wsrc", 1), ("form", 1), ("slab", 1)];
// Past the grid's 65535 groups per row: a flat grid of groups.
const RMS_SLAB_FLAT: Constants = &[("wsrc", 1), ("form", 1), ("slab", 2)];
const RMS_VARIANTS: [Constants; 8] =
    [RMS_BF16, RMS_F32, RMS_F32_PRECISE, RMS_QWEN3, RMS_NO_SCALE, RMS_NO_SCALE_PRECISE, RMS_SLAB, RMS_SLAB_FLAT];
const RMS_SIZES: [&str; 3] = ["ops_rms_128", "ops_rms_256", "ops_rms_1024"];
/// The largest grid y / z extent.
const GRID_YZ: u32 = 65535;

const PLAIN: &[&str] = &[
    "ops_quantize_q8_1", "ops_scale", "ops_scale_device", "ops_add", "ops_mul", "ops_copy",
    "ops_f32_to_bf16", "ops_bf16_to_f32", "ops_fourier", "ops_weighted_sum_rows",
    "ops_weighted_sum_rows_grouped", "ops_add_scaled_rows", "ops_gelu", "ops_geglu", "ops_geglu_rows",
    "ops_rope", "ops_rope_device", "ops_kv_append", "ops_kv_append_device", "ops_qkv", "ops_qkv_device",
    "ops_qkv_rows", "ops_qkv_rows_device", "ops_argmax", "ops_masked_argmax", "ops_masked_argmax_device",
    "ops_logits", "ops_logits_device", "ops_softmax_rows", "ops_softmax_rows_device",
    "ops_softmax_causal_f32", "ops_softmax_causal_f32_device", "ops_softmax_causal_bf16",
    "ops_softmax_causal_bf16_device", "ops_softmax_causal_vision_bf16", "ops_weighted_sum",
    "ops_weighted_sum_device", "ops_wsum_pair", "ops_wsum_group8", "ops_weighted_sum_128",
    "ops_weighted_sum_device_128", "ops_qkv_128", "ops_qkv_device_128", "ops_qkv_rows_128",
    "ops_qkv_rows_device_128",
];

// Kernels with a shared logits/probabilities row sized per bucket.
const SHARED_BUCKETS: [u32; 3] = [1024, 4096, 12220];
const BUCKETED: [[&str; 3]; 7] = [
    ["ops_softmax_wsum_1024", "ops_softmax_wsum_4096", "ops_softmax_wsum_12220"],
    ["ops_softmax_wsum_device_1024", "ops_softmax_wsum_device_4096", "ops_softmax_wsum_device_12220"],
    ["ops_seq_1024", "ops_seq_4096", "ops_seq_12220"],
    ["ops_seq_device_1024", "ops_seq_device_4096", "ops_seq_device_12220"],
    ["ops_seq_rows_1024", "ops_seq_rows_4096", "ops_seq_rows_12220"],
    ["ops_seq_rows_device_1024", "ops_seq_rows_device_4096", "ops_seq_rows_device_12220"],
    ["ops_flash_1024", "ops_flash_4096", "ops_flash_12220"],
];
const SOFTMAX_WSUM: usize = 0;
const SOFTMAX_WSUM_DEVICE: usize = 1;
const SEQ: usize = 2;
const SEQ_DEVICE: usize = 3;
const SEQ_ROWS: usize = 4;
const SEQ_ROWS_DEVICE: usize = 5;
const FLASH: usize = 6;

/// The kernel for `len` shared floats, or None past the largest row a CTA
/// can hold (the CUDA launch failed there too).
fn bucket(kind: usize, len: u32) -> Option<&'static str> {
    SHARED_BUCKETS.iter().position(|&cap| len <= cap).map(|i| BUCKETED[kind][i])
}

/// Every (kernel, constants) module an entry point may launch.
pub fn ops_specs() -> Vec<(&'static str, Constants)> {
    let mut specs: Vec<(&'static str, Constants)> = PLAIN.iter().map(|&name| (name, &[][..])).collect();
    for size in RMS_SIZES {
        specs.extend(RMS_VARIANTS.iter().map(|&c| (size, c)));
    }
    specs.extend(BUCKETED.iter().flatten().map(|&name| (name, &[][..])));
    specs
}

/// Compiles every ops kernel (phase 1, CPU only) and loads them into the
/// device (phase 2), so CUDA graph capture of any entry point never compiles.
pub fn preload_ops(ordinal: i32) -> Result<(), String> {
    let cache = device(ordinal)?;
    let missing: Vec<_> = ops_specs().into_iter().filter(|&key| cache.cached(key).is_none()).collect();
    let mut compiled = Vec::with_capacity(missing.len());
    for &(name, constants) in &missing {
        compiled.push(compile(name, constants, cache.device.arch)?);
    }
    for ((name, constants), kernel) in missing.into_iter().zip(compiled) {
        cache.insert((name, constants), Arc::new(cache.device.load_ptx(name, &kernel)?))?;
    }
    Ok(())
}

fn status(result: Result<(), String>) -> cudaError_t {
    match result {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("Splash CUDA ops: {error}");
            error.split_once("CUDA ").and_then(|(_, s)| s.split_whitespace().next()?.parse().ok()).unwrap_or(999)
        }
    }
}

fn dispatch(
    name: &'static str, constants: Constants, stream: cudaStream_t, grid: [u32; 3],
    buffers: &[(&str, u64)], integers: &[(&str, u32)], floats: &[(&str, f32)],
) -> cudaError_t {
    if grid.contains(&0) {
        return 0;
    }
    if buffers.iter().any(|b| b.1 == 0) {
        return INVALID_VALUE;
    }
    status((|| {
        let cache = device(current_device_ordinal()?)?;
        let module = cache.module(name, constants, stream)?;
        let mut args = module.args();
        for &(key, address) in buffers {
            args = args.buffer(key, address)
        }
        for &(key, value) in integers {
            args = args.u32(key, value)
        }
        for &(key, value) in floats {
            args = args.f32(key, value)
        }
        unsafe { module.launch(&args, grid, stream) }
    })())
}

fn at<T>(p: *const T) -> u64 {
    p as usize as u64
}
fn aligned(pointers: &[u64], bytes: u64) -> u32 {
    u32::from(pointers.iter().all(|p| p % bytes == 0))
}
fn flat(n: u32, per_cta: u32) -> [u32; 3] {
    [n.div_ceil(per_cta), 1, 1]
}

// ---- elementwise -------------------------------------------------------------------

pub unsafe fn quantize_q8_1_f32(input_f32: *const f32, output_q8_1_bytes: *mut u8, n: u32, stream: cudaStream_t) -> cudaError_t {
    if n == 0 || n % 32 != 0 {
        return INVALID_VALUE;
    }
    let (x, q) = (at(input_f32), at(output_q8_1_bytes));
    dispatch("ops_quantize_q8_1", &[], stream, flat(n / 32, 8), &[("x", x), ("q", q), ("q32", q)],
             &[("blocks", n / 32), ("aligned4", aligned(&[q], 4))], &[])
}

pub unsafe fn scale_f32_inplace(values: *mut f32, scale: f32, n: u32, stream: cudaStream_t) -> cudaError_t {
    let v = at(values);
    dispatch("ops_scale", &[], stream, flat(n, 1024), &[("v", v), ("v4", v)],
             &[("n", n), ("aligned4", aligned(&[v], 16))], &[("scale", scale)])
}

pub unsafe fn scale_f32_inplace_device_f32_index(values: *mut f32, scales: *const f32, scale_index: u32, n: u32, stream: cudaStream_t) -> cudaError_t {
    let v = at(values);
    if n == 0 {
        return 0;
    }
    dispatch("ops_scale_device", &[], stream, flat(n, 1024), &[("v", v), ("v4", v), ("scales", at(scales))],
             &[("n", n), ("aligned4", aligned(&[v], 16)), ("scale_index", scale_index)], &[])
}

pub unsafe fn f32_to_bf16(input: *const f32, output: *mut u16, n: u32, stream: cudaStream_t) -> cudaError_t {
    let (x, h) = (at(input), at(output));
    let wide = aligned(&[x], 16) & aligned(&[h], 8);
    dispatch("ops_f32_to_bf16", &[], stream, flat(n, 1024), &[("x", x), ("x4", x), ("h", h), ("h2", h)],
             &[("n", n), ("aligned4", wide)], &[])
}

pub unsafe fn bf16_to_f32(input: *const u16, output: *mut f32, n: u32, stream: cudaStream_t) -> cudaError_t {
    let (h, out) = (at(input), at(output));
    let wide = aligned(&[h], 8) & aligned(&[out], 16);
    dispatch("ops_bf16_to_f32", &[], stream, flat(n, 1024), &[("h", h), ("h2", h), ("out", out), ("out4", out)],
             &[("n", n), ("aligned4", wide)], &[])
}

pub unsafe fn skintokens_michelangelo_fourier_f32(condition: *const f32, output: *mut f32, rows: u32, stream: cudaStream_t) -> cudaError_t {
    if rows > u32::MAX / 54 {
        return INVALID_VALUE;
    }
    dispatch("ops_fourier", &[], stream, flat(rows * 54, 256), &[("cond", at(condition)), ("out", at(output))],
             &[("rows", rows)], &[])
}

fn binary(name: &'static str, a: u64, b: Option<u64>, out: u64, n: u32, stream: cudaStream_t) -> cudaError_t {
    let mut buffers = vec![("a", a), ("a4", a), ("out", out), ("out4", out)];
    let mut pointers = vec![a, out];
    if let Some(b) = b {
        buffers.extend([("b", b), ("b4", b)]);
        pointers.push(b);
    }
    dispatch(name, &[], stream, flat(n, 1024), &buffers, &[("n", n), ("aligned4", aligned(&pointers, 16))], &[])
}

pub unsafe fn add_f32(left: *const f32, right: *const f32, out: *mut f32, n: u32, stream: cudaStream_t) -> cudaError_t {
    binary("ops_add", at(left), Some(at(right)), at(out), n, stream)
}

pub unsafe fn copy_f32(input: *const f32, output: *mut f32, n: u32, stream: cudaStream_t) -> cudaError_t {
    binary("ops_copy", at(input), None, at(output), n, stream)
}

pub unsafe fn mul_f32(left: *const f32, right: *const f32, out: *mut f32, n: u32, stream: cudaStream_t) -> cudaError_t {
    if n == 0 {
        return INVALID_VALUE;
    }
    binary("ops_mul", at(left), Some(at(right)), at(out), n, stream)
}

pub unsafe fn weighted_sum_rows_f32(batched_inputs: *const f32, weights: *const f32, output: *mut f32, row_count: u32, input_count: u32, stream: cudaStream_t) -> cudaError_t {
    if row_count == 0 || input_count == 0 {
        return 0;
    }
    let wide = u32::from(row_count % 4 == 0) & aligned(&[at(batched_inputs), at(output)], 16);
    dispatch("ops_weighted_sum_rows", &[], stream, flat(row_count, 1024),
             &[("x", at(batched_inputs)), ("x4", at(batched_inputs)), ("w", at(weights)), ("out", at(output)),
               ("out4", at(output))],
             &[("n", row_count), ("aligned4", wide), ("row_count", row_count), ("input_count", input_count)], &[])
}

pub unsafe fn weighted_sum_rows_grouped_f32(batched_inputs: *const f32, weights: *const f32, output: *mut f32, row_count: u32, row_stride: u32, input_count: u32, stream: cudaStream_t) -> cudaError_t {
    if row_count == 0 || row_stride == 0 || input_count == 0 {
        return 0;
    }
    dispatch("ops_weighted_sum_rows_grouped", &[], stream, flat(row_count.wrapping_mul(row_stride), 256),
             &[("x", at(batched_inputs)), ("w", at(weights)), ("out", at(output))],
             &[("row_count", row_count), ("row_stride", row_stride), ("input_count", input_count)], &[])
}

pub unsafe fn add_scaled_rows_f32(input: *const f32, scales: *const f32, output: *mut f32, row_count: u32, row_stride: u32, stream: cudaStream_t) -> cudaError_t {
    add_scaled_rows_f32_indexed(input, scales, output, row_count, row_stride, 1, 0, stream)
}

pub unsafe fn add_scaled_rows_f32_indexed(input: *const f32, scales: *const f32, output: *mut f32, row_count: u32, row_stride: u32, scale_row_stride: u32, scale_column: u32, stream: cudaStream_t) -> cudaError_t {
    if row_count == 0 || row_stride == 0 || scale_row_stride == 0 {
        return 0;
    }
    dispatch("ops_add_scaled_rows", &[], stream, flat(row_count.wrapping_mul(row_stride), 256),
             &[("x", at(input)), ("scales", at(scales)), ("out", at(output))],
             &[("row_count", row_count), ("row_stride", row_stride), ("scale_row_stride", scale_row_stride),
               ("scale_column", scale_column)], &[])
}

/// The (column block, row) grid of the GELU kernels: four columns per
/// thread, rows striding past the grid's height.
fn gelu(name: &'static str, input: u64, out: u64, row_count: u32, row_stride: u32, n: u32, split_offset: u32,
        geglu: bool, rows: bool, stream: cudaStream_t) -> cudaError_t {
    let wide = (n % 4 == 0 || row_count == 1) && (!geglu || split_offset % 4 == 0) && (!rows || row_stride % 4 == 0);
    let aligned4 = u32::from(wide) & aligned(&[input, out], 16);
    dispatch(name, &[], stream, [n.div_ceil(1024), row_count.min(GRID_YZ), 1],
             &[("input", input), ("input4", input), ("out", out), ("out4", out)],
             &[("n", n), ("row_count", row_count), ("row_stride", row_stride), ("split_offset", split_offset),
               ("aligned4", aligned4)], &[])
}

pub unsafe fn gelu_f32(input: *const f32, out: *mut f32, n: u32, stream: cudaStream_t) -> cudaError_t {
    if n == 0 {
        return INVALID_VALUE;
    }
    gelu("ops_gelu", at(input), at(out), 1, n, n, 0, false, false, stream)
}

pub unsafe fn geglu_split_f32(gate_up: *const f32, out: *mut f32, n: u32, split_offset: u32, stream: cudaStream_t) -> cudaError_t {
    gelu("ops_geglu", at(gate_up), at(out), 1, n, n, split_offset, true, false, stream)
}

pub unsafe fn geglu_split_f32_rows(gate_up: *const f32, out: *mut f32, row_count: u32, row_stride: u32, n: u32, split_offset: u32, stream: cudaStream_t) -> cudaError_t {
    if row_count == 0 || n == 0 {
        return 0;
    }
    gelu("ops_geglu_rows", at(gate_up), at(out), row_count, row_stride, n, split_offset, true, true, stream)
}

// ---- RMS norms ---------------------------------------------------------------------

/// One element per thread up to 128 (the same sums as 256 threads: the
/// rest add +0); the CUDA kernels' 256 or, for wide norms of 1024 and up,
/// 1024 threads otherwise.
fn rms_kernel(wide: bool, n: u32) -> &'static str {
    if n <= 128 {
        "ops_rms_128"
    } else if wide && n >= 1024 {
        "ops_rms_1024"
    } else {
        "ops_rms_256"
    }
}

fn rms(constants: Constants, wide: bool, input: u64, weights: Option<u64>, output: u64, rows: u32,
       row_stride: u32, n: u32, eps: f32, stream: cudaStream_t) -> cudaError_t {
    let name = rms_kernel(wide, n);
    let mut buffers = vec![("x", input), ("out", output)];
    if let Some(w) = weights {
        buffers.extend([("w", w), ("w16", w)]);
    }
    dispatch(name, constants, stream, [rows, 1, 1], &buffers,
             &[("rows", rows), ("row_stride", row_stride), ("n", n)], &[("eps", eps)])
}

pub unsafe fn rms_norm_row_weighted_f32(input: *const f32, weights_bf16: *const u16, output: *mut f32, n: u32, eps: f32, stream: cudaStream_t) -> cudaError_t {
    if n == 0 {
        return INVALID_VALUE;
    }
    rms(RMS_BF16, true, at(input), Some(at(weights_bf16)), at(output), 1, n, n, eps, stream)
}

pub unsafe fn rms_norm_row_weighted_f32_f32weights(input: *const f32, weights_f32: *const f32, output: *mut f32, n: u32, eps: f32, stream: cudaStream_t) -> cudaError_t {
    if n == 0 {
        return INVALID_VALUE;
    }
    rms(RMS_F32, true, at(input), Some(at(weights_f32)), at(output), 1, n, n, eps, stream)
}

pub unsafe fn rms_norm_row_weighted_f32_f32weights_precise(input: *const f32, weights_f32: *const f32, output: *mut f32, n: u32, eps: f32, stream: cudaStream_t) -> cudaError_t {
    if n == 0 {
        return INVALID_VALUE;
    }
    rms(RMS_F32_PRECISE, true, at(input), Some(at(weights_f32)), at(output), 1, n, n, eps, stream)
}

pub unsafe fn rms_norm_rows_weighted_f32(input: *const f32, weights_bf16: *const u16, output: *mut f32, row_count: u32, row_stride: u32, n: u32, eps: f32, stream: cudaStream_t) -> cudaError_t {
    if row_count == 0 || n == 0 || row_stride < n {
        return INVALID_VALUE;
    }
    rms(RMS_BF16, true, at(input), Some(at(weights_bf16)), at(output), row_count, row_stride, n, eps, stream)
}

pub unsafe fn rms_norm_rows_weighted_f32_f32weights(input: *const f32, weights_f32: *const f32, output: *mut f32, row_count: u32, row_stride: u32, n: u32, eps: f32, stream: cudaStream_t) -> cudaError_t {
    if row_count == 0 || n == 0 || row_stride < n {
        return INVALID_VALUE;
    }
    rms(RMS_F32, true, at(input), Some(at(weights_f32)), at(output), row_count, row_stride, n, eps, stream)
}

pub unsafe fn rms_norm_rows_weighted_f32_f32weights_precise(input: *const f32, weights_f32: *const f32, output: *mut f32, row_count: u32, row_stride: u32, n: u32, eps: f32, stream: cudaStream_t) -> cudaError_t {
    if row_count == 0 || n == 0 || row_stride < n {
        return INVALID_VALUE;
    }
    let _timing = crate::launch_profile::Guard::start(c"rms_norm", stream, row_count, n);
    rms(RMS_F32_PRECISE, true, at(input), Some(at(weights_f32)), at(output), row_count, row_stride, n, eps, stream)
}

pub unsafe fn rms_norm_qwen3(input: *const f32, weights_f32: *const f32, output: *mut f32, row_count: u32, row_stride: u32, n: u32, eps: f32, stream: cudaStream_t) -> cudaError_t {
    if row_count == 0 || n == 0 || row_stride < n {
        return INVALID_VALUE;
    }
    rms(RMS_QWEN3, true, at(input), Some(at(weights_f32)), at(output), row_count, row_stride, n, eps, stream)
}

pub unsafe fn rms_norm_rows_no_scale_f32(input: *const f32, output: *mut f32, row_count: u32, row_stride: u32, n: u32, eps: f32, stream: cudaStream_t) -> cudaError_t {
    if row_count == 0 || n == 0 || row_stride < n {
        return INVALID_VALUE;
    }
    rms(RMS_NO_SCALE, false, at(input), None, at(output), row_count, row_stride, n, eps, stream)
}

pub unsafe fn rms_norm_rows_no_scale_f32_precise(input: *const f32, output: *mut f32, row_count: u32, row_stride: u32, n: u32, eps: f32, stream: cudaStream_t) -> cudaError_t {
    if row_count == 0 || n == 0 || row_stride < n {
        return INVALID_VALUE;
    }
    rms(RMS_NO_SCALE_PRECISE, false, at(input), None, at(output), row_count, row_stride, n, eps, stream)
}

pub unsafe fn rms_norm_weighted_bf16slab_f32(input: *const u16, weights_f32: *const f32, output: *mut f32, group_count: u32, groups_per_row: u32, in_stride: u32, col_off: u32, n: u32, eps: f32, stream: cudaStream_t) -> cudaError_t {
    if group_count == 0 || groups_per_row == 0 || n == 0
        || col_off.wrapping_add(groups_per_row.wrapping_mul(n)) > in_stride {
        return INVALID_VALUE;
    }
    let (constants, grid) = if groups_per_row <= GRID_YZ {
        (RMS_SLAB, [group_count.div_ceil(groups_per_row), groups_per_row, 1])
    } else {
        (RMS_SLAB_FLAT, [group_count, 1, 1])
    };
    dispatch(rms_kernel(true, n), constants, stream, grid,
             &[("x16", at(input)), ("w", at(weights_f32)), ("out", at(output))],
             &[("rows", group_count), ("groups_per_row", groups_per_row), ("in_stride", in_stride),
               ("col_off", col_off), ("n", n)], &[("eps", eps)])
}

// ---- RoPE, KV cache, fused QKV -----------------------------------------------------

fn rope_args_invalid(row_count: u32, row_stride: u32, head_dim: u32, rotary_dim: u32) -> bool {
    row_count == 0 || head_dim == 0 || row_stride < head_dim || rotary_dim > head_dim || rotary_dim & 1 != 0
}

pub unsafe fn rope_rows_f32(input: *const f32, output: *mut f32, row_count: u32, row_stride: u32, head_dim: u32, rotary_dim: u32, base: f32, position: u32, stream: cudaStream_t) -> cudaError_t {
    if rope_args_invalid(row_count, row_stride, head_dim, rotary_dim) {
        return INVALID_VALUE;
    }
    dispatch("ops_rope", &[], stream, flat(row_count.wrapping_mul(row_stride), 256),
             &[("x", at(input)), ("out", at(output))],
             &[("row_count", row_count), ("row_stride", row_stride), ("head_dim", head_dim),
               ("rotary_dim", rotary_dim), ("position", position)], &[("base", base)])
}

pub unsafe fn rope_rows_f32_device_u32(input: *const f32, output: *mut f32, row_count: u32, row_stride: u32, head_dim: u32, rotary_dim: u32, base: f32, position_device_u32: *const u32, stream: cudaStream_t) -> cudaError_t {
    if rope_args_invalid(row_count, row_stride, head_dim, rotary_dim) {
        return INVALID_VALUE;
    }
    dispatch("ops_rope_device", &[], stream, flat(row_count.wrapping_mul(row_stride), 256),
             &[("x", at(input)), ("out", at(output)), ("position_ptr", at(position_device_u32))],
             &[("row_count", row_count), ("row_stride", row_stride), ("head_dim", head_dim),
               ("rotary_dim", rotary_dim)], &[("base", base)])
}

pub unsafe fn kv_append_f32(keys: *const f32, values: *const f32, key_cache: *mut u16, value_cache: *mut u16, kv_head_count: u32, head_dim: u32, max_tokens: u32, slot: u32, stream: cudaStream_t) -> cudaError_t {
    if kv_head_count == 0 || head_dim == 0 || max_tokens == 0 || slot >= max_tokens {
        return INVALID_VALUE;
    }
    dispatch("ops_kv_append", &[], stream, [kv_head_count, head_dim.div_ceil(128), 1],
             &[("keys", at(keys)), ("values", at(values)), ("key_cache", at(key_cache)), ("value_cache", at(value_cache))],
             &[("kv_heads", kv_head_count), ("head_dim", head_dim), ("max_tokens", max_tokens), ("slot", slot)], &[])
}

pub unsafe fn kv_append_f32_device_u32(keys: *const f32, values: *const f32, key_cache: *mut u16, value_cache: *mut u16, kv_head_count: u32, head_dim: u32, max_tokens: u32, slot_device_u32: *const u32, stream: cudaStream_t) -> cudaError_t {
    if kv_head_count == 0 || head_dim == 0 || max_tokens == 0 {
        return INVALID_VALUE;
    }
    dispatch("ops_kv_append_device", &[], stream, [kv_head_count, head_dim.div_ceil(128), 1],
             &[("keys", at(keys)), ("values", at(values)), ("key_cache", at(key_cache)),
               ("value_cache", at(value_cache)), ("slot_ptr", at(slot_device_u32))],
             &[("kv_heads", kv_head_count), ("head_dim", head_dim), ("max_tokens", max_tokens)], &[])
}

struct Qkv {
    qkv: u64, q_weights: u64, k_weights: u64, q_out: u64, key_cache: u64, value_cache: u64,
    q_heads: u32, k_heads: u32, head_dim: u32, qkv_stride: u32, q_out_stride: u32,
    q_offset: u32, k_offset: u32, v_offset: u32, rotary_dim: u32, base: f32, eps: f32, max_tokens: u32,
}

impl Qkv {
    /// names: the 256-thread kernel and its 128-thread twin for head_dim <= 128.
    fn launch(&self, names: [&'static str; 2], grid: [u32; 3], row_count: u32, position: u32, slot: u32,
              device: &[(&'static str, u64)], stream: cudaStream_t) -> cudaError_t {
        let name = names[usize::from(self.head_dim <= 128)];
        let mut buffers = vec![("qkv", self.qkv), ("qw16", self.q_weights), ("kw16", self.k_weights),
                               ("q_out", self.q_out), ("key_cache", self.key_cache), ("value_cache", self.value_cache)];
        buffers.extend_from_slice(device);
        dispatch(name, &[], stream, grid, &buffers,
                 &[("q_heads", self.q_heads), ("k_heads", self.k_heads), ("head_dim", self.head_dim),
                   ("qkv_stride", self.qkv_stride), ("q_out_stride", self.q_out_stride),
                   ("q_offset", self.q_offset), ("k_offset", self.k_offset), ("v_offset", self.v_offset),
                   ("rotary_dim", self.rotary_dim), ("position", position), ("slot", slot),
                   ("max_tokens", self.max_tokens), ("row_count", row_count)],
                 &[("base", self.base), ("eps", self.eps)])
    }
}

pub unsafe fn qkv_norm_rope_cache_f32(qkv: *const f32, q_weights_bf16: *const u16, k_weights_bf16: *const u16, q_out: *mut f32, key_cache: *mut u16, value_cache: *mut u16, q_head_count: u32, k_head_count: u32, head_dim: u32, q_offset: u32, k_offset: u32, v_offset: u32, rotary_dim: u32, base: f32, position: u32, eps: f32, max_tokens: u32, slot: u32, stream: cudaStream_t) -> cudaError_t {
    if q_head_count == 0 || k_head_count == 0 || head_dim == 0 || rotary_dim > head_dim || rotary_dim & 1 != 0
        || max_tokens == 0 || slot >= max_tokens {
        return INVALID_VALUE;
    }
    let q = Qkv {
        qkv: at(qkv), q_weights: at(q_weights_bf16), k_weights: at(k_weights_bf16), q_out: at(q_out),
        key_cache: at(key_cache), value_cache: at(value_cache), q_heads: q_head_count, k_heads: k_head_count,
        head_dim, qkv_stride: 0, q_out_stride: 0, q_offset, k_offset, v_offset, rotary_dim, base, eps, max_tokens,
    };
    q.launch(["ops_qkv", "ops_qkv_128"], [q_head_count.wrapping_add(k_head_count.wrapping_mul(2)), 1, 1], 1,
             position, slot, &[], stream)
}

pub unsafe fn qkv_norm_rope_cache_rows_f32(qkv: *const f32, q_weights_bf16: *const u16, k_weights_bf16: *const u16, q_out: *mut f32, key_cache: *mut u16, value_cache: *mut u16, q_head_count: u32, k_head_count: u32, head_dim: u32, qkv_row_stride: u32, q_out_row_stride: u32, q_offset: u32, k_offset: u32, v_offset: u32, rotary_dim: u32, base: f32, start_position: u32, eps: f32, max_tokens: u32, start_slot: u32, row_count: u32, stream: cudaStream_t) -> cudaError_t {
    if row_count == 0 || max_tokens == 0 {
        return INVALID_VALUE;
    }
    let per_token = q_head_count.wrapping_add(k_head_count.wrapping_mul(2));
    if row_count.wrapping_mul(per_token) == 0 || per_token > GRID_YZ {
        return INVALID_CONFIGURATION;
    }
    let q = Qkv {
        qkv: at(qkv), q_weights: at(q_weights_bf16), k_weights: at(k_weights_bf16), q_out: at(q_out),
        key_cache: at(key_cache), value_cache: at(value_cache), q_heads: q_head_count, k_heads: k_head_count,
        head_dim, qkv_stride: qkv_row_stride, q_out_stride: q_out_row_stride, q_offset, k_offset, v_offset,
        rotary_dim, base, eps, max_tokens,
    };
    q.launch(["ops_qkv_rows", "ops_qkv_rows_128"], [row_count, per_token, 1], row_count, start_position, start_slot,
             &[], stream)
}

pub unsafe fn qkv_norm_rope_cache_f32_device_u32(qkv: *const f32, q_weights_bf16: *const u16, k_weights_bf16: *const u16, q_out: *mut f32, key_cache: *mut u16, value_cache: *mut u16, q_head_count: u32, k_head_count: u32, head_dim: u32, q_offset: u32, k_offset: u32, v_offset: u32, rotary_dim: u32, base: f32, position_device_u32: *const u32, eps: f32, max_tokens: u32, stream: cudaStream_t) -> cudaError_t {
    if q_head_count == 0 || k_head_count == 0 || head_dim == 0 || rotary_dim > head_dim || rotary_dim & 1 != 0
        || max_tokens == 0 {
        return INVALID_VALUE;
    }
    let q = Qkv {
        qkv: at(qkv), q_weights: at(q_weights_bf16), k_weights: at(k_weights_bf16), q_out: at(q_out),
        key_cache: at(key_cache), value_cache: at(value_cache), q_heads: q_head_count, k_heads: k_head_count,
        head_dim, qkv_stride: 0, q_out_stride: 0, q_offset, k_offset, v_offset, rotary_dim, base, eps, max_tokens,
    };
    q.launch(["ops_qkv_device", "ops_qkv_device_128"], [q_head_count.wrapping_add(k_head_count.wrapping_mul(2)), 1, 1],
             1, 0, 0,
             &[("position_ptr", at(position_device_u32))], stream)
}

pub unsafe fn qkv_norm_rope_cache_rows_f32_device_u32(qkv: *const f32, q_weights_bf16: *const u16, k_weights_bf16: *const u16, q_out: *mut f32, key_cache: *mut u16, value_cache: *mut u16, q_head_count: u32, k_head_count: u32, head_dim: u32, qkv_row_stride: u32, q_out_row_stride: u32, q_offset: u32, k_offset: u32, v_offset: u32, rotary_dim: u32, base: f32, start_position_device_u32: *const u32, eps: f32, max_tokens: u32, start_slot_device_u32: *const u32, row_count: u32, stream: cudaStream_t) -> cudaError_t {
    if row_count == 0 || max_tokens == 0 {
        return INVALID_VALUE;
    }
    let per_token = q_head_count.wrapping_add(k_head_count.wrapping_mul(2));
    if row_count.wrapping_mul(per_token) == 0 || per_token > GRID_YZ {
        return INVALID_CONFIGURATION;
    }
    let q = Qkv {
        qkv: at(qkv), q_weights: at(q_weights_bf16), k_weights: at(k_weights_bf16), q_out: at(q_out),
        key_cache: at(key_cache), value_cache: at(value_cache), q_heads: q_head_count, k_heads: k_head_count,
        head_dim, qkv_stride: qkv_row_stride, q_out_stride: q_out_row_stride, q_offset, k_offset, v_offset,
        rotary_dim, base, eps, max_tokens,
    };
    q.launch(["ops_qkv_rows_device", "ops_qkv_rows_device_128"], [row_count, per_token, 1], row_count, 0, 0,
             &[("position_ptr", at(start_position_device_u32)), ("slot_ptr", at(start_slot_device_u32))], stream)
}

// ---- attention ---------------------------------------------------------------------

pub unsafe fn attention_logits_seq_f32(q: *const f32, key_cache: *const u16, logits: *mut f32, q_head_count: u32, q_heads_per_kv: u32, head_dim: u32, kv_row_stride: u32, seq_len: u32, start_slot: u32, capacity: u32, logits_row_stride: u32, stream: cudaStream_t) -> cudaError_t {
    if q_head_count == 0 || q_heads_per_kv == 0 || head_dim == 0 || seq_len == 0 || capacity == 0
        || start_slot >= capacity || logits_row_stride < seq_len {
        return INVALID_VALUE;
    }
    dispatch("ops_logits", &[], stream, [q_head_count, seq_len.div_ceil(8), 1],
             &[("q", at(q)), ("key_cache", at(key_cache)), ("out", at(logits))],
             &[("q_heads", q_head_count), ("q_heads_per_kv", q_heads_per_kv), ("head_dim", head_dim),
               ("kv_row_stride", kv_row_stride), ("seq_len", seq_len), ("start_slot", start_slot),
               ("capacity", capacity), ("logits_row_stride", logits_row_stride)], &[])
}

pub unsafe fn attention_logits_seq_f32_device_u32(q: *const f32, key_cache: *const u16, logits: *mut f32, q_head_count: u32, q_heads_per_kv: u32, head_dim: u32, kv_row_stride: u32, seq_len_device_u32: *const u32, start_slot_device_u32: *const u32, capacity: u32, logits_row_stride: u32, stream: cudaStream_t) -> cudaError_t {
    if q_head_count == 0 || q_heads_per_kv == 0 || head_dim == 0 || capacity == 0 || logits_row_stride < capacity {
        return INVALID_VALUE;
    }
    dispatch("ops_logits_device", &[], stream, [q_head_count, capacity.div_ceil(8), 1],
             &[("q2", at(q)), ("k32", at(key_cache)), ("out", at(logits)),
               ("seq_len_ptr", at(seq_len_device_u32)), ("start_ptr", at(start_slot_device_u32))],
             &[("q_heads", q_head_count), ("q_heads_per_kv", q_heads_per_kv), ("head_dim", head_dim),
               ("kv_row_stride", kv_row_stride), ("capacity", capacity), ("logits_row_stride", logits_row_stride)], &[])
}

pub unsafe fn softmax_rows_f32(logits: *const f32, probs: *mut f32, row_count: u32, row_stride: u32, seq_len: u32, stream: cudaStream_t) -> cudaError_t {
    if row_count == 0 || row_stride < seq_len || seq_len == 0 {
        return INVALID_VALUE;
    }
    dispatch("ops_softmax_rows", &[], stream, [row_count, 1, 1], &[("logits", at(logits)), ("probs", at(probs))],
             &[("row_count", row_count), ("row_stride", row_stride), ("seq_len", seq_len)], &[])
}

pub unsafe fn softmax_rows_f32_device_u32(logits: *const f32, probs: *mut f32, row_count: u32, row_stride: u32, seq_len_device_u32: *const u32, stream: cudaStream_t) -> cudaError_t {
    if row_count == 0 || row_stride == 0 {
        return INVALID_VALUE;
    }
    dispatch("ops_softmax_rows_device", &[], stream, [row_count, 1, 1],
             &[("logits", at(logits)), ("probs", at(probs)), ("seq_len_ptr", at(seq_len_device_u32))],
             &[("row_count", row_count), ("row_stride", row_stride)], &[])
}

fn causal(name: &'static str, buffers: &[(&str, u64)], query_count: u32, row_count: u32, row_stride: u32,
          base_seq_len: u32, max_seq_len: u32, vision: [u32; 3], stream: cudaStream_t) -> cudaError_t {
    if query_count == 0 || row_count == 0 || row_stride < max_seq_len || max_seq_len == 0 {
        return INVALID_VALUE;
    }
    dispatch(name, &[], stream, [row_count, 1, 1], buffers,
             &[("query_count", query_count), ("row_count", row_count), ("row_stride", row_stride),
               ("base_seq_len", base_seq_len), ("max_seq_len", max_seq_len), ("chunk_start", vision[0]),
               ("vision_start", vision[1]), ("vision_end", vision[2])], &[])
}

pub unsafe fn softmax_rows_causal_f32(logits: *mut f32, query_count: u32, row_count: u32, row_stride: u32, base_seq_len: u32, max_seq_len: u32, stream: cudaStream_t) -> cudaError_t {
    causal("ops_softmax_causal_f32", &[("logits", at(logits))], query_count, row_count, row_stride,
           base_seq_len, max_seq_len, [0; 3], stream)
}

pub unsafe fn softmax_rows_causal_f32_device_u32(logits: *mut f32, query_count: u32, row_count: u32, row_stride: u32, base_seq_len_device_u32: *const u32, max_seq_len: u32, stream: cudaStream_t) -> cudaError_t {
    causal("ops_softmax_causal_f32_device", &[("logits", at(logits)), ("base_ptr", at(base_seq_len_device_u32))],
           query_count, row_count, row_stride, 0, max_seq_len, [0; 3], stream)
}

pub unsafe fn softmax_rows_causal_bf16(logits: *const f32, probs: *mut u16, query_count: u32, row_count: u32, row_stride: u32, base_seq_len: u32, max_seq_len: u32, stream: cudaStream_t) -> cudaError_t {
    causal("ops_softmax_causal_bf16", &[("logits", at(logits)), ("probs", at(probs))], query_count, row_count,
           row_stride, base_seq_len, max_seq_len, [0; 3], stream)
}

pub unsafe fn softmax_rows_causal_bf16_device_u32(logits: *const f32, probs: *mut u16, query_count: u32, row_count: u32, row_stride: u32, base_seq_len_device_u32: *const u32, max_seq_len: u32, stream: cudaStream_t) -> cudaError_t {
    causal("ops_softmax_causal_bf16_device",
           &[("logits", at(logits)), ("probs", at(probs)), ("base_ptr", at(base_seq_len_device_u32))],
           query_count, row_count, row_stride, 0, max_seq_len, [0; 3], stream)
}

pub unsafe fn softmax_rows_causal_vision_bf16(logits: *const f32, probs: *mut u16, query_count: u32, row_count: u32, row_stride: u32, base_seq_len: u32, max_seq_len: u32, chunk_start_position: u32, vision_start_position: u32, vision_end_position: u32, stream: cudaStream_t) -> cudaError_t {
    if vision_start_position > vision_end_position {
        return INVALID_VALUE;
    }
    causal("ops_softmax_causal_vision_bf16", &[("logits", at(logits)), ("probs", at(probs))], query_count,
           row_count, row_stride, base_seq_len, max_seq_len,
           [chunk_start_position, vision_start_position, vision_end_position], stream)
}

struct ValueSum {
    probs: u64, value_cache: u64, out: u64, q_heads: u32, q_heads_per_kv: u32, head_dim: u32,
    kv_row_stride: u32, capacity: u32, probs_row_stride: u32, out_row_stride: u32,
}

impl ValueSum {
    fn launch(&self, name: &'static str, seq_len: u32, start_slot: u32, device: &[(&'static str, u64)],
              stream: cudaStream_t) -> cudaError_t {
        // The plain value sums run 128 threads (one per dim) for heads up to 128.
        let (name, threads) = match (name, self.head_dim <= 128) {
            ("ops_weighted_sum", true) => ("ops_weighted_sum_128", 128),
            ("ops_weighted_sum_device", true) => ("ops_weighted_sum_device_128", 128),
            _ => (name, 256),
        };
        let mut buffers = vec![("probs", self.probs), ("value_cache", self.value_cache), ("vc4", self.value_cache),
                               ("out", self.out)];
        buffers.extend_from_slice(device);
        dispatch(name, &[], stream, [self.head_dim.div_ceil(threads), self.q_heads, 1], &buffers,
                 &[("vc_aligned16", aligned(&[self.value_cache], 16)), ("q_heads", self.q_heads), ("q_heads_per_kv", self.q_heads_per_kv), ("head_dim", self.head_dim),
                   ("kv_row_stride", self.kv_row_stride), ("seq_len", seq_len), ("start_slot", start_slot),
                   ("capacity", self.capacity), ("probs_row_stride", self.probs_row_stride),
                   ("out_row_stride", self.out_row_stride)], &[])
    }
}

pub unsafe fn attention_weighted_sum_f32(probs: *const f32, value_cache: *const u16, out: *mut f32, q_head_count: u32, q_heads_per_kv: u32, head_dim: u32, kv_row_stride: u32, seq_len: u32, start_slot: u32, capacity: u32, probs_row_stride: u32, out_row_stride: u32, stream: cudaStream_t) -> cudaError_t {
    if q_head_count == 0 || q_heads_per_kv == 0 || head_dim == 0 || seq_len == 0 || capacity == 0
        || start_slot >= capacity || probs_row_stride < seq_len || out_row_stride < head_dim {
        return INVALID_VALUE;
    }
    ValueSum {
        probs: at(probs), value_cache: at(value_cache), out: at(out), q_heads: q_head_count, q_heads_per_kv,
        head_dim, kv_row_stride, capacity, probs_row_stride, out_row_stride,
    }
    .launch("ops_weighted_sum", seq_len, start_slot, &[], stream)
}

pub unsafe fn attention_softmax_weighted_sum_f32(logits: *const f32, value_cache: *const u16, out: *mut f32, q_head_count: u32, q_heads_per_kv: u32, head_dim: u32, kv_row_stride: u32, seq_len: u32, start_slot: u32, capacity: u32, logits_row_stride: u32, out_row_stride: u32, stream: cudaStream_t) -> cudaError_t {
    if q_head_count == 0 || q_heads_per_kv == 0 || head_dim == 0 || seq_len == 0 || capacity == 0
        || start_slot >= capacity || logits_row_stride < seq_len || out_row_stride < head_dim {
        return INVALID_VALUE;
    }
    let Some(name) = bucket(SOFTMAX_WSUM, seq_len) else { return INVALID_VALUE };
    ValueSum {
        probs: at(logits), value_cache: at(value_cache), out: at(out), q_heads: q_head_count, q_heads_per_kv,
        head_dim, kv_row_stride, capacity, probs_row_stride: logits_row_stride, out_row_stride,
    }
    .launch(name, seq_len, start_slot, &[], stream)
}

pub unsafe fn attention_weighted_sum_f32_device_u32(probs: *const f32, value_cache: *const u16, out: *mut f32, q_head_count: u32, q_heads_per_kv: u32, head_dim: u32, kv_row_stride: u32, seq_len_device_u32: *const u32, capacity: u32, probs_row_stride: u32, out_row_stride: u32, stream: cudaStream_t) -> cudaError_t {
    if q_head_count == 0 || q_heads_per_kv == 0 || head_dim == 0 || capacity == 0 || probs_row_stride < capacity
        || out_row_stride < head_dim {
        return INVALID_VALUE;
    }
    ValueSum {
        probs: at(probs), value_cache: at(value_cache), out: at(out), q_heads: q_head_count, q_heads_per_kv,
        head_dim, kv_row_stride, capacity, probs_row_stride, out_row_stride,
    }
    .launch("ops_weighted_sum_device", 0, 0, &[("seq_len_ptr", at(seq_len_device_u32))], stream)
}

pub unsafe fn attention_softmax_weighted_sum_f32_device_u32(logits: *const f32, value_cache: *const u16, out: *mut f32, q_head_count: u32, q_heads_per_kv: u32, head_dim: u32, kv_row_stride: u32, seq_len_device_u32: *const u32, start_slot_device_u32: *const u32, capacity: u32, logits_row_stride: u32, out_row_stride: u32, stream: cudaStream_t) -> cudaError_t {
    if q_head_count == 0 || q_heads_per_kv == 0 || head_dim == 0 || capacity == 0 || logits_row_stride < capacity
        || out_row_stride < head_dim {
        return INVALID_VALUE;
    }
    let group = match q_heads_per_kv {
        2 if q_head_count % 2 == 0 => Some("ops_wsum_pair"),
        8 if q_head_count % 8 == 0 => Some("ops_wsum_group8"),
        _ => None,
    };
    if let Some(name) = group {
        // softmax the logits rows in place, then the grouped value sums
        let status = softmax_rows_f32_device_u32(logits, logits as *mut f32, q_head_count, logits_row_stride,
                                                 seq_len_device_u32, stream);
        if status != 0 {
            return status;
        }
        return dispatch(name, &[], stream, [head_dim, q_head_count / q_heads_per_kv, 1],
                        &[("probs", at(logits)), ("value_cache", at(value_cache)), ("out", at(out)),
                          ("seq_len_ptr", at(seq_len_device_u32)), ("start_ptr", at(start_slot_device_u32))],
                        &[("kv_heads", q_head_count / q_heads_per_kv), ("head_dim", head_dim),
                          ("kv_row_stride", kv_row_stride), ("capacity", capacity),
                          ("probs_row_stride", logits_row_stride), ("out_row_stride", out_row_stride)], &[]);
    }
    let Some(name) = bucket(SOFTMAX_WSUM_DEVICE, capacity) else { return INVALID_VALUE };
    ValueSum {
        probs: at(logits), value_cache: at(value_cache), out: at(out), q_heads: q_head_count, q_heads_per_kv,
        head_dim, kv_row_stride, capacity, probs_row_stride: logits_row_stride, out_row_stride,
    }
    .launch(name, 0, 0, &[("seq_len_ptr", at(seq_len_device_u32)), ("start_ptr", at(start_slot_device_u32))], stream)
}

struct SeqAttn {
    q: u64, key_cache: u64, value_cache: u64, out: u64, q_heads: u32, query_count: u32, q_heads_per_kv: u32,
    head_dim: u32, kv_row_stride: u32, q_row_stride: u32, out_row_stride: u32, capacity: u32,
}

impl SeqAttn {
    fn launch(&self, name: &'static str, seq_len: u32, start_slot: u32, len_ptr: Option<u64>,
              stream: cudaStream_t) -> cudaError_t {
        let mut buffers = vec![("q", self.q), ("key_cache", self.key_cache), ("value_cache", self.value_cache),
                               ("out", self.out)];
        buffers.extend(len_ptr.map(|p| ("len_ptr", p)));
        dispatch(name, &[], stream, [self.q_heads, self.query_count, 1], &buffers,
                 &[("q_heads", self.q_heads), ("query_count", self.query_count),
                   ("q_heads_per_kv", self.q_heads_per_kv), ("head_dim", self.head_dim),
                   ("kv_row_stride", self.kv_row_stride), ("q_row_stride", self.q_row_stride),
                   ("out_row_stride", self.out_row_stride), ("seq_len", seq_len), ("start_slot", start_slot),
                   ("capacity", self.capacity)], &[])
    }
}

pub unsafe fn attention_seq_softmax_weighted_sum_f32(q: *const f32, key_cache: *const u16, value_cache: *const u16, out: *mut f32, q_head_count: u32, q_heads_per_kv: u32, head_dim: u32, kv_row_stride: u32, seq_len: u32, start_slot: u32, capacity: u32, out_row_stride: u32, stream: cudaStream_t) -> cudaError_t {
    if q_head_count == 0 || q_heads_per_kv == 0 || head_dim == 0 || seq_len == 0 || capacity == 0
        || start_slot >= capacity || out_row_stride < head_dim {
        return INVALID_VALUE;
    }
    let Some(name) = bucket(SEQ, seq_len) else { return INVALID_VALUE };
    SeqAttn {
        q: at(q), key_cache: at(key_cache), value_cache: at(value_cache), out: at(out), q_heads: q_head_count,
        query_count: 1, q_heads_per_kv, head_dim, kv_row_stride, q_row_stride: 0, out_row_stride, capacity,
    }
    .launch(name, seq_len, start_slot, None, stream)
}

pub unsafe fn attention_seq_softmax_weighted_sum_rows_f32(q: *const f32, key_cache: *const u16, value_cache: *const u16, out: *mut f32, query_count: u32, q_head_count: u32, q_heads_per_kv: u32, head_dim: u32, kv_row_stride: u32, q_row_stride: u32, out_row_stride: u32, base_seq_len: u32, capacity: u32, stream: cudaStream_t) -> cudaError_t {
    if query_count == 0 || q_head_count == 0 || head_dim == 0 || capacity == 0 {
        return INVALID_VALUE;
    }
    let Some(name) = bucket(SEQ_ROWS, base_seq_len.wrapping_add(query_count).min(capacity)) else {
        return INVALID_VALUE;
    };
    SeqAttn {
        q: at(q), key_cache: at(key_cache), value_cache: at(value_cache), out: at(out), q_heads: q_head_count,
        query_count, q_heads_per_kv, head_dim, kv_row_stride, q_row_stride, out_row_stride, capacity,
    }
    .launch(name, base_seq_len, 0, None, stream)
}

pub unsafe fn attention_seq_softmax_weighted_sum_f32_device_u32(q: *const f32, key_cache: *const u16, value_cache: *const u16, out: *mut f32, q_head_count: u32, q_heads_per_kv: u32, head_dim: u32, kv_row_stride: u32, seq_len_device_u32: *const u32, capacity: u32, out_row_stride: u32, stream: cudaStream_t) -> cudaError_t {
    if q_head_count == 0 || q_heads_per_kv == 0 || head_dim == 0 || capacity == 0 || out_row_stride < head_dim {
        return INVALID_VALUE;
    }
    let Some(name) = bucket(SEQ_DEVICE, capacity) else { return INVALID_VALUE };
    SeqAttn {
        q: at(q), key_cache: at(key_cache), value_cache: at(value_cache), out: at(out), q_heads: q_head_count,
        query_count: 1, q_heads_per_kv, head_dim, kv_row_stride, q_row_stride: 0, out_row_stride, capacity,
    }
    .launch(name, 0, 0, Some(at(seq_len_device_u32)), stream)
}

pub unsafe fn attention_seq_softmax_weighted_sum_rows_f32_device_u32(q: *const f32, key_cache: *const u16, value_cache: *const u16, out: *mut f32, query_count: u32, q_head_count: u32, q_heads_per_kv: u32, head_dim: u32, kv_row_stride: u32, q_row_stride: u32, out_row_stride: u32, base_seq_len_device_u32: *const u32, capacity: u32, stream: cudaStream_t) -> cudaError_t {
    if query_count == 0 || q_head_count == 0 || head_dim == 0 || capacity == 0 {
        return INVALID_VALUE;
    }
    let Some(name) = bucket(SEQ_ROWS_DEVICE, capacity) else { return INVALID_VALUE };
    SeqAttn {
        q: at(q), key_cache: at(key_cache), value_cache: at(value_cache), out: at(out), q_heads: q_head_count,
        query_count, q_heads_per_kv, head_dim, kv_row_stride, q_row_stride, out_row_stride, capacity,
    }
    .launch(name, 0, 0, Some(at(base_seq_len_device_u32)), stream)
}

pub unsafe fn flash_attn_f32_packed(q: *const f32, k: *const f32, v: *const f32, out: *mut f32, seq_len: u32, num_heads: u32, head_dim: u32, scale: f32, stream: cudaStream_t) -> cudaError_t {
    if seq_len == 0 || num_heads == 0 || head_dim == 0 {
        return INVALID_VALUE;
    }
    let Some(name) = bucket(FLASH, seq_len) else { return INVALID_VALUE };
    dispatch(name, &[], stream, [num_heads, seq_len, 1],
             &[("q", at(q)), ("k", at(k)), ("v", at(v)), ("out", at(out))],
             &[("seq_len", seq_len), ("heads", num_heads), ("head_dim", head_dim)], &[("scale", scale)])
}

// ---- argmax ------------------------------------------------------------------------

pub unsafe fn argmax_f32(logits: *const f32, out_index: *mut u32, n: u32, stream: cudaStream_t) -> cudaError_t {
    if n == 0 {
        return INVALID_VALUE;
    }
    let l = at(logits);
    dispatch("ops_argmax", &[], stream, [1, 1, 1], &[("logits", l), ("logits4", l), ("out_index", at(out_index))],
             &[("n", n), ("aligned4", aligned(&[l], 16))], &[])
}

pub unsafe fn masked_argmax_f32(logits: *const f32, disallowed_token_ids: *const u32, disallowed_count: u32, out_index: *mut u32, n: u32, stream: cudaStream_t) -> cudaError_t {
    if n == 0 {
        return INVALID_VALUE;
    }
    if disallowed_count == 0 {
        return argmax_f32(logits, out_index, n, stream);
    }
    dispatch("ops_masked_argmax", &[], stream, [1, 1, 1],
             &[("logits", at(logits)), ("ids", at(disallowed_token_ids)), ("out_index", at(out_index))],
             &[("n", n), ("count", disallowed_count)], &[])
}

pub unsafe fn masked_argmax_f32_device_u32(logits: *const f32, disallowed_token_ids: *const u32, disallowed_count_device_u32: *const u32, out_index: *mut u32, n: u32, stream: cudaStream_t) -> cudaError_t {
    if n == 0 {
        return INVALID_VALUE;
    }
    dispatch("ops_masked_argmax_device", &[], stream, [1, 1, 1],
             &[("logits", at(logits)), ("ids", at(disallowed_token_ids)),
               ("count_ptr", at(disallowed_count_device_u32)), ("out_index", at(out_index))],
             &[("n", n)], &[])
}
