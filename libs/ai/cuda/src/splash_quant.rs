//! Quantized inference kernels compiled from Splash into the CUDA primary context.
use crate::ptx_driver::{current_device_ordinal, stream_is_capturing, PtxDevice, PtxModule};
use crate::ptx_library::Library;
use crate::{cudaError_t, cudaStream_t};
use crate::quant::{GGML_TYPE_F8_E4M3, GGML_TYPE_H3_NVFP4_PAIRS, GGML_TYPE_H3_NVFP4_PAIRS_PRESCALE,
    H3_NVFP4_PAIRS_HEADER_BYTES};
use std::cell::RefCell;
use std::ffi::c_void;
use std::collections::{hash_map::Entry, HashMap};
use std::sync::{Arc, Mutex, OnceLock};

pub const QUANT_SPLASH_SOURCES: &[(&str, &str)] = &[
    ("kernels/splash/linear_mma.splash", include_str!("../kernels/splash/linear_mma.splash")),
    ("kernels/splash/nvfp4.splash", include_str!("../kernels/splash/nvfp4.splash")),
    ("kernels/splash/q8.splash", include_str!("../kernels/splash/q8.splash")),
    ("kernels/splash/kquants.splash", include_str!("../kernels/splash/kquants.splash")),
    ("kernels/splash/nvfp4_mmq.splash", include_str!("../kernels/splash/nvfp4_mmq.splash")),
];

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
        Entry::Vacant(entry) => entry.insert(Arc::new(DeviceCache {
            device: PtxDevice::primary(ordinal)?,
            modules: Mutex::default(),
        })).clone(),
    })
}

impl DeviceCache {
    fn module(&self, name: &'static str, constants: Constants, stream: cudaStream_t) -> Result<Arc<PtxModule>, String> {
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
        let compiled = COMPILER.with_borrow_mut(|compiler| {
            if compiler.is_none() {
                *compiler = Some(Library::new(QUANT_SPLASH_SOURCES)?);
            }
            compiler.as_mut().unwrap().compile_constants(name, self.device.arch, constants)
        })?;
        let module = Arc::new(self.device.load_ptx(name, &compiled)?);
        Ok(cache().entry(key).or_insert(module).clone())
    }
}

fn status(result: Result<(), String>) -> cudaError_t {
    match result {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("Splash CUDA quant: {error}");
            error.split_once("CUDA ").and_then(|(_, s)| s.split_whitespace().next()?.parse().ok()).unwrap_or(999)
        }
    }
}

/// Load the projections and their BF16 fallbacks before a graph may use them.
pub fn preload_linear_kernels(ordinal: i32) -> Result<(), String> {
    let cache = device(ordinal)?;
    if crate::native_mma_enabled() {
        if cache.device.arch.supports_fp8_mma() {
            cache.module("linear_fp8", &[], std::ptr::null_mut())?;
        }
        if cache.device.arch.supports_fp4_mma() {
            for name in ["pack_h3_acts", "linear_h3"] {
                cache.module(name, &[], std::ptr::null_mut())?;
            }
        }
    }
    for name in ["dequant_q4_k_bf16", "dequant_q5_k_bf16", "dequant_q6_k_bf16",
        "dequant_q4_0_bf16", "dequant_nvfp4_pairs_bf16", "dequant_f8_e4m3_bf16",
        "quant_bf16_f8_e4m3", "get_rows_f8_e4m3_f32", "scaled_f8_scale"] {
        cache.module(name, &[], std::ptr::null_mut())?;
    }
    for flags in BF16 {
        for name in ["scaled_f8_absmax", "scaled_f8_quant"] {
            cache.module(name, flags, std::ptr::null_mut())?;
        }
    }
    Ok(())
}

pub fn preload_quant_kernels(ordinal: i32) -> Result<(), String> {
    preload_linear_kernels(ordinal)?;
    let cache = device(ordinal)?;
    if crate::native_mma_enabled() && cache.device.arch.supports_fp4_mma() {
        cache.module("linear_ggml_fp4", &[], std::ptr::null_mut())?;
    }
    for name in ["quantize_q8_1_mmq", "quant_bf16_q8_0", "quantize_nvfp4_f32",
        "nvfp4_get_row_host", "nvfp4_get_row_device", "nvfp4_get_row_batched"] {
        cache.module(name, &[], std::ptr::null_mut())?;
    }
    for name in GEMV_NAMES.iter().flatten().chain(&GEMV_TWO_ROWS) {
        cache.module(name, &[], std::ptr::null_mut())?;
    }
    for name in ["nvfp4_q8_1_matvec", "nvfp4_nvfp4_matvec_r1", "nvfp4_nvfp4_matvec_r4"] {
        cache.module(name, BATCHED[0], std::ptr::null_mut())?;
    }
    for name in ["nvfp4_q8_1_matvec", "nvfp4_nvfp4_matvec_r1"] {
        cache.module(name, BATCHED[1], std::ptr::null_mut())?;
    }
    Ok(())
}

const MMQ_X_TABLE: &[(u32, u32, &str, &str)] = &[
    (8, 45_056, "nvfp4_mmq_8", "nvfp4_mmq_fixup_8"),
    (16, 46_080, "nvfp4_mmq_16", "nvfp4_mmq_fixup_16"),
    (24, 47_104, "nvfp4_mmq_24", "nvfp4_mmq_fixup_24"),
    (32, 48_128, "nvfp4_mmq_32", "nvfp4_mmq_fixup_32"),
    (40, 49_152, "nvfp4_mmq_40", "nvfp4_mmq_fixup_40"),
    (48, 50_176, "nvfp4_mmq_48", "nvfp4_mmq_fixup_48"),
    (64, 52_224, "nvfp4_mmq_64", "nvfp4_mmq_fixup_64"),
    (80, 55_296, "nvfp4_mmq_80", "nvfp4_mmq_fixup_80"),
    (96, 57_344, "nvfp4_mmq_96", "nvfp4_mmq_fixup_96"),
    (112, 59_392, "nvfp4_mmq_112", "nvfp4_mmq_fixup_112"),
    (128, 61_440, "nvfp4_mmq_128", "nvfp4_mmq_fixup_128"),
];

fn mmq_tile(input_rows: u32, shared: u32) -> Result<(u32, &'static str, &'static str), String> {
    MMQ_X_TABLE.iter().filter(|t| t.1 <= shared).min_by_key(|t| input_rows.div_ceil(t.0))
        .map(|&(width, _, stream_k, fixup)| (width, stream_k, fixup))
        .ok_or_else(|| format!("insufficient shared memory for NVFP4 MMQ ({shared} bytes)"))
}

const MMQ_FLAGS: [Constants; 4] = [
    &[("need_check", 0), ("check_y", 0)], &[("need_check", 0), ("check_y", 1)],
    &[("need_check", 1), ("check_y", 0)], &[("need_check", 1), ("check_y", 1)],
];
const FIXUP_FLAGS: [Constants; 2] = [&[("need_check", 0)], &[("need_check", 1)]];

fn mmq_modules(cache: &DeviceCache, input_rows: u32, out_rows: u32, stream: cudaStream_t)
    -> Result<(u32, Arc<PtxModule>, Option<Arc<PtxModule>>), String>
{
    let (width, name, fixup) = mmq_tile(input_rows, cache.device.max_shared_optin)?;
    let check_rows = usize::from(out_rows % 128 != 0);
    let checks = 2 * check_rows + usize::from(input_rows % width != 0);
    let tiles = u64::from(out_rows.div_ceil(128)) * u64::from(input_rows.div_ceil(width));
    let main = cache.module(name, MMQ_FLAGS[checks], stream)?;
    let extra = if tiles % u64::from(cache.device.sm_count) != 0 {
        Some(cache.module(fixup, FIXUP_FLAGS[check_rows], stream)?)
    } else {
        None
    };
    Ok((width, main, extra))
}

pub fn preload_nvfp4_mmq(ordinal: i32, input_rows: u32, out_rows: u32) -> Result<(), String> {
    let cache = device(ordinal)?;
    mmq_modules(&cache, input_rows, out_rows, std::ptr::null_mut())?;
    Ok(())
}

pub unsafe fn nvfp4_q8_1_mmq_fixup_f32_len(len: *mut u32) -> cudaError_t {
    if len.is_null() { return 1 }
    status((|| {
        let cache = device(current_device_ordinal()?)?;
        if cache.device.sm_count == 0 { return Err("CUDA 101 (invalid device)".into()) }
        unsafe { *len = cache.device.sm_count * 128 * 128 };
        Ok(())
    })())
}

pub unsafe fn quantize_q8_1_mmq_f32_padded(
    input: *const f32, output: *mut u8, n_cols: u32, n_rows: u32, padded: u32, stream: cudaStream_t,
) -> cudaError_t {
    if input.is_null() || output.is_null() || n_cols == 0 || n_cols % 128 != 0 || n_rows == 0 || padded < n_rows {
        return 1
    }
    status((|| {
        let cache = device(current_device_ordinal()?)?;
        let module = cache.module("quantize_q8_1_mmq", &[], stream)?;
        let args = module.args().buffer("input", input as u64).buffer("output", output as u64)
            .u32("n_cols", n_cols).u32("n_rows", n_rows).u32("padded_rows", padded);
        unsafe { module.launch(&args, [padded, n_cols.div_ceil(512), 1], stream) }
    })())
}

pub unsafe fn quantize_q8_1_mmq_f32(
    input: *const f32, output: *mut u8, n_cols: u32, n_rows: u32, stream: cudaStream_t,
) -> cudaError_t {
    unsafe { quantize_q8_1_mmq_f32_padded(input, output, n_cols, n_rows, n_rows, stream) }
}

pub unsafe fn nvfp4_q8_1_mmq_matmul(
    input: *const u8, weights: *const u8, output: *mut f32, tmp: *mut f32, tmp_len: u32,
    n_cols: u32, out_rows: u32, input_rows: u32, stream: cudaStream_t,
) -> cudaError_t {
    if input.is_null() || weights.is_null() || output.is_null() || tmp.is_null() || n_cols == 0
        || n_cols % 128 != 0 || out_rows == 0 || input_rows == 0 {
        return 1
    }
    status((|| {
        let cache = device(current_device_ordinal()?)?;
        let groups = cache.device.sm_count;
        let (width, main, fixup) = mmq_modules(&cache, input_rows, out_rows, stream)?;
        if u64::from(tmp_len) < u64::from(groups) * u64::from(width) * 128 {
            return Err("CUDA 1 (short MMQ fixup buffer)".into())
        }
        for module in [Some(main), fixup].into_iter().flatten() {
            let args = module.args().buffer("input_q8_1", input as u64).buffer("weights", weights as u64)
                .buffer("input_words", input as u64).u32("aligned_input", u32::from(input as usize & 15 == 0))
                .buffer("output", output as u64).buffer("tmp_fixup", tmp as u64)
                .buffer("output4", output as u64).buffer("tmp_fixup4", tmp as u64)
                .u32("aligned_output", u32::from((output as usize | tmp as usize) & 15 == 0))
                .u32("ncols_x", n_cols).u32("out_rows", out_rows).u32("input_rows", input_rows)
                .u32("grid_x", groups);
            unsafe { module.launch(&args, [groups, 1, 1], stream)? };
        }
        Ok(())
    })())
}

const BF16: [Constants; 2] = [&[("bf16", 0)], &[("bf16", 1)]];

#[derive(Clone, Copy)]
enum Format {
    RawF8,
    H3 { prescale: bool },
}

/// One contiguous F32 activation and one or more projections. The activation
/// scratch is shared across parts except when AWQ changes the input per part.
pub struct NativeLinear {
    format: Format,
    m: u32,
    k: u32,
    ldc: u32,
}

impl NativeLinear {
    pub fn select(ty: u32, m: usize, k: usize, ldc: usize) -> Result<Option<Self>, String> {
        if !crate::native_mma_enabled()
            || !matches!(ty, GGML_TYPE_F8_E4M3 | GGML_TYPE_H3_NVFP4_PAIRS | GGML_TYPE_H3_NVFP4_PAIRS_PRESCALE)
            || m < 16 || k == 0
            || m.checked_mul(k).is_none_or(|len| len > u32::MAX as usize)
            || ldc < 16 || ldc > u32::MAX as usize {
            return Ok(None);
        }
        let arch = device(current_device_ordinal()?)?.device.arch;
        let format = match ty {
            GGML_TYPE_F8_E4M3 if k % 32 == 0 && arch.supports_fp8_mma() => Format::RawF8,
            GGML_TYPE_H3_NVFP4_PAIRS | GGML_TYPE_H3_NVFP4_PAIRS_PRESCALE
                if k % 64 == 0 && arch.supports_fp4_mma() =>
                Format::H3 { prescale: ty == GGML_TYPE_H3_NVFP4_PAIRS_PRESCALE },
            _ => return Ok(None),
        };
        Ok(Some(Self { format, m: m as u32, k: k as u32, ldc: ldc as u32 }))
    }

    pub fn supports_part(&self, n: usize) -> bool {
        n >= 16 && n <= self.ldc as usize && n <= (u32::MAX / self.k) as usize && n.div_ceil(32) <= 65535
    }

    pub fn scratch_bytes(&self) -> usize {
        let count = (self.m * self.k) as usize;
        match self.format {
            Format::RawF8 => count + 4,
            Format::H3 { .. } => count / 2 + count / 16,
        }
    }

    /// # Safety
    /// The selected device owns all buffers for the stream's lifetime. Input is
    /// M*K F32, weight is a validated N*K payload of the selected format, dst
    /// has N writable F32 values per row at stride ldc. Scratch has at least
    /// scratch_bytes() bytes and may be reused only for the same activation.
    pub unsafe fn project(&self, input: *const c_void, weight: *const c_void, n: usize,
        dst: *mut f32, scratch: *mut c_void, first: bool, stream: cudaStream_t) -> Result<(), String>
    {
        if !self.supports_part(n) { return Err("unsupported native linear part".into()) }
        let cache = device(current_device_ordinal()?)?;
        let count = self.m * self.k;
        let n = n as u32;
        let grid = [self.m.div_ceil(32), n.div_ceil(32), 1];
        let args = |atoms| [("m", self.m), ("n", n), ("atoms", atoms), ("ldc", self.ldc)];
        let x = scratch as u64;
        let w = weight as u64;
        match self.format {
            Format::RawF8 => {
                // Only the activation has an appended scale. Raw E4M3 weights
                // occupy exactly N*K bytes, unlike dynamic Lt weights.
                let scale = x + u64::from(count);
                if first {
                    // SAFETY: count is a multiple of 32 and the scale fits in scratch.
                    crate::check(unsafe { quant_scaled_f8_e4m3(input, scratch.cast(), scale as *mut f32,
                        count, 0, stream) }).map_err(|e| e.to_string())?;
                }
                run(&cache, "linear_fp8", &[], stream, grid,
                    &[("x", x), ("w", w), ("dst", dst as u64), ("scale", scale)], &args(self.k/32), &[])
            }
            Format::H3 { prescale } => {
                let sx = x + u64::from(count / 2);
                let sw = w + H3_NVFP4_PAIRS_HEADER_BYTES as u64;
                let pairs = sw + u64::from(n * self.k / 16);
                if first || prescale {
                    let pre = if prescale { pairs + u64::from(n * self.k / 2) } else { w };
                    run(&cache, "pack_h3_acts", &[], stream, [count.div_ceil(1024), 1, 1],
                        &[("src", input as u64), ("pairs", x), ("scales", sx), ("pre", pre)],
                        &[("count", count), ("k", self.k), ("prescale", u32::from(prescale))], &[])?;
                }
                run(&cache, "linear_h3", &[], stream, grid, &[("x", x), ("sx", sx), ("w", pairs),
                    ("sw", sw), ("scale2", w+16), ("dst", dst as u64)], &args(self.k/64), &[])
            }
        }
    }
}

fn run(
    cache: &DeviceCache, name: &'static str, constants: Constants, stream: cudaStream_t,
    grid: [u32; 3], buffers: &[(&str, u64)], integers: &[(&str, u32)], floats: &[(&str, f32)],
) -> Result<(), String> {
    let module = cache.module(name, constants, stream)?;
    let mut args = module.args();
    for &(key, address) in buffers { args = args.buffer(key, address) }
    for &(key, value) in integers { args = args.u32(key, value) }
    for &(key, value) in floats { args = args.f32(key, value) }
    unsafe { module.launch(&args, grid, stream) }
}

fn dispatch(
    name: &'static str, constants: Constants, stream: cudaStream_t, grid: [u32; 3],
    buffers: &[(&str, u64)], integers: &[(&str, u32)], floats: &[(&str, f32)],
) -> cudaError_t {
    if grid.contains(&0) { return 0 }
    if buffers.iter().any(|b| b.1 == 0) { return 1 }
    status((|| {
        let cache = device(current_device_ordinal()?)?;
        run(&cache, name, constants, stream, grid, buffers, integers, floats)
    })())
}

macro_rules! block_dequant {
    ($name:ident, $blocks_per_group:literal) => {
        pub unsafe fn $name(src: *const c_void, dst: *mut c_void, blocks: u32, stream: cudaStream_t) -> cudaError_t {
            dispatch(stringify!($name), &[], stream, [blocks.div_ceil($blocks_per_group), 1, 1],
                     &[("src", src as u64), ("dst", dst as u64), ("src32", src as u64), ("dst32", dst as u64)],
                     &[("blocks", blocks), ("aligned4", aligned4(src, dst))], &[])
        }
    }
}

block_dequant!(dequant_q4_k_bf16, 8);
block_dequant!(dequant_q5_k_bf16, 8);
block_dequant!(dequant_q6_k_bf16, 4);
block_dequant!(dequant_q4_0_bf16, 16);

fn row_grid(rows: u32, column_groups: u32) -> [u32; 3] {
    [rows, column_groups.min(65535), column_groups.div_ceil(65535)]
}

fn aligned4(src: *const c_void, dst: *const c_void) -> u32 {
    u32::from((src as usize | dst as usize) & 3 == 0)
}

pub unsafe fn dequant_nvfp4_pairs_bf16(src: *const c_void, dst: *mut c_void, rows: u32, cols: u32, stream: cudaStream_t) -> cudaError_t {
    let fast = src as usize & 3 == 0 && dst as usize & 15 == 0 && cols % 8 == 0
        && (u64::from(rows)*u64::from(cols >> 4)) % 4 == 0;
    dispatch("dequant_nvfp4_pairs_bf16", &[], stream, row_grid(rows, cols.div_ceil(2048)),
             &[("blob", src as u64), ("blob32", src as u64), ("dst", dst as u64), ("dst4", dst as u64)],
             &[("rows", rows), ("cols", cols), ("fast4", u32::from(fast))], &[])
}

pub unsafe fn dequant_f8_e4m3_bf16(src: *const c_void, dst: *mut c_void, count: u32, stream: cudaStream_t) -> cudaError_t {
    dispatch("dequant_f8_e4m3_bf16", &[], stream, [count.div_ceil(1024), 1, 1],
             &[("src", src as u64), ("src32", src as u64), ("dst", dst as u64), ("dst32", dst as u64)],
             &[("count", count), ("aligned4", aligned4(src,dst))], &[])
}

pub unsafe fn quant_bf16_f8_e4m3(src: *const c_void, dst: *mut c_void, inv_scale: f32, count: u32, stream: cudaStream_t) -> cudaError_t {
    dispatch("quant_bf16_f8_e4m3", &[], stream, [count.div_ceil(1024), 1, 1],
             &[("src", src as u64), ("src32", src as u64), ("dst", dst as u64), ("dst32", dst as u64)],
             &[("count", count), ("aligned4", aligned4(src,dst))], &[("inv_scale", inv_scale)])
}

pub unsafe fn quant_scaled_f8_e4m3(src: *const c_void, dst: *mut u8, scale: *mut f32, count: u32, bf16: i32, stream: cudaStream_t) -> cudaError_t {
    if count == 0 || src.is_null() || dst.is_null() || scale.is_null() { return 1 }
    let flags = BF16[usize::from(bf16 != 0)];
    let grid = [count.div_ceil(1024), 1, 1];
    let buffers = [("src16", src as u64), ("src32", src as u64), ("dst", dst as u64),
                   ("dst32", dst as u64), ("scale", scale as u64)];
    let integers = [("count", count), ("aligned4", aligned4(src, dst.cast()))];
    status((|| {
        let cache = device(current_device_ordinal()?)?;
        // Resolve all three kernels before enqueueing the first write.
        for (name, constants) in [("scaled_f8_absmax", flags), ("scaled_f8_scale", &[]), ("scaled_f8_quant", flags)] {
            cache.module(name, constants, stream)?;
        }
        cache.device.memset_u8(scale as u64, 0, 4, stream)?;
        run(&cache, "scaled_f8_absmax", flags, stream, grid, &buffers, &integers, &[])?;
        run(&cache, "scaled_f8_scale", &[], stream, [1; 3], &buffers, &[], &[])?;
        run(&cache, "scaled_f8_quant", flags, stream, grid, &buffers, &integers, &[])
    })())
}

pub unsafe fn get_rows_f8_e4m3_f32(src: *const c_void, indices: *const c_void, dst: *mut c_void,
                                    n_cols: u32, n_take: u32, stream: cudaStream_t) -> cudaError_t {
    let aligned = src as usize & 3 == 0 && dst as usize & 15 == 0 && n_cols % 4 == 0;
    dispatch("get_rows_f8_e4m3_f32", &[], stream, row_grid(n_take, n_cols.div_ceil(1024)),
             &[("src", src as u64), ("src32", src as u64), ("row_indices", indices as u64),
               ("dst", dst as u64), ("dst4", dst as u64)],
             &[("n_cols", n_cols), ("aligned4", u32::from(aligned))], &[])
}

pub unsafe fn quant_bf16_q8_0(src: *const u16, dst: *mut u8, blocks: u32, nonfinite: *mut u32, stream: cudaStream_t) -> cudaError_t {
    if blocks == 0 { return 1 }
    let aligned = (src as usize & 3) == 0 && (dst as usize & 1) == 0;
    dispatch("quant_bf16_q8_0", &[], stream, [blocks.div_ceil(8),1,1],
        &[("src", src as u64), ("src32", src as u64), ("dst", dst as u64), ("dst16", dst as u64),
          ("nonfinite", nonfinite as u64)], &[("blocks",blocks), ("aligned",u32::from(aligned))], &[])
}

const GEMV_NAMES: [[&str; 3]; 3] = [
    ["q8_0_gemv_w1_m1", "q8_0_gemv_w1_m2", "q8_0_gemv_w1_swiglu"],
    ["q8_0_gemv_w2_m1", "q8_0_gemv_w2_m2", "q8_0_gemv_w2_swiglu"],
    ["q8_0_gemv_w4_m1", "q8_0_gemv_w4_m2", "q8_0_gemv_w4_swiglu"],
];
const GEMV_TWO_ROWS: [&str; 2] = ["q8_0_gemv_w1r2_m1", "q8_0_gemv_w1r2_m2"];

fn gemv(x: *const f32, w: *const u8, out: *mut f32, m: u32, k: u32, n: u32, stride: u32, swiglu: bool, stream: cudaStream_t) -> cudaError_t {
    if !(1..=2).contains(&m) || k == 0 || k % 32 != 0 || n == 0 || stride < n || x.is_null() || w.is_null() || out.is_null() { return 1 }
    status((|| {
        let cache = device(current_device_ordinal()?)?;
        let target = u64::from(cache.device.sm_count)*4;
        let mode = if swiglu { 2 } else { (m-1) as usize };
        let (name, per_group) = if u64::from(n.div_ceil(4)) >= target { (GEMV_NAMES[2][mode],4) }
            else if u64::from(n.div_ceil(2)) >= target {
                if !swiglu && k <= 2048 { (GEMV_TWO_ROWS[mode],2) } else { (GEMV_NAMES[1][mode],2) }
            } else { (GEMV_NAMES[0][mode],1) };
        let module = cache.module(name, &[], stream)?;
        let args = module.args().buffer("x4", x as u64).buffer("w16",w as u64).buffer("w4",w as u64)
            .buffer("out", out as u64).u32("k",k).u32("n",n).u32("out_stride", stride)
            .u32("aligned16", u32::from((w as usize & 15) == 0 && k % 256 == 0));
        let _profile = crate::launch_profile::Guard::start(if swiglu { c"q8.gemv_swiglu" } else { c"q8.gemv" }, stream, n, k);
        unsafe { module.launch(&args, [n.div_ceil(per_group),1,1], stream) }
    })())
}

pub unsafe fn q8_0_gemv_f32(x: *const f32, weights: *const u8, out: *mut f32, m: u32, k: u32, n: u32, stride: u32, stream: cudaStream_t) -> cudaError_t {
    gemv(x,weights,out,m,k,n,stride,false,stream)
}
pub unsafe fn q8_0_gemv_swiglu_f32(x: *const f32, weights: *const u8, out: *mut f32, k: u32, n: u32, stream: cudaStream_t) -> cudaError_t {
    gemv(x,weights,out,1,k,n,n,true,stream)
}
pub unsafe fn mkq8_gemm_nt(x: *const f32,w: *const u8,y: *mut f32,m: i32,k: i32,n: i32,stream: cudaStream_t) -> cudaError_t {
    if m < 0 || k < 0 || n < 0 || k % 32 != 0 { return 1 }
    if m == 0 || n == 0 { return 0 }
    let (name, grid) = if m == 1 { ("mkq8_gemv_nt", [(n as u32).div_ceil(4),1,1]) }
                       else { ("mkq8_gemm_nt", [(n as u32).div_ceil(64),(m as u32).div_ceil(64),1]) };
    dispatch(name, &[], stream, grid, &[("x",x as u64),("w",w as u64),("y",y as u64)],
             &[("k",k as u32),("n",n as u32),("m",m as u32)], &[])
}

const BATCHED: [Constants; 2] = [&[("batched", 0)], &[("batched", 1)]];

fn nv_product(input: *const u8, weights: *const u8, out: *mut f32, scale: f32, blocks: u32,
    out_rows: u32, rows: u32, fp4: bool, batched: bool, stream: cudaStream_t) -> cudaError_t {
    if blocks == 0 || (!fp4 && blocks % 2 != 0) || rows == 0 { return 1 }
    if out_rows == 0 { return 9 }
    let blocks = if fp4 { blocks } else { blocks / 2 };
    if fp4 && batched && crate::native_mma_enabled() && rows >= 16 && out_rows >= 16
        && rows.div_ceil(16) <= 65535 && rows.max(out_rows) <= (u32::MAX/9)/blocks
        && aligned4(input.cast(), weights.cast()) != 0
        && current_device_ordinal().and_then(device).is_ok_and(|cache| cache.device.arch.supports_fp4_mma()) {
        return dispatch("linear_ggml_fp4", &[], stream, [out_rows.div_ceil(16), rows.div_ceil(16), 1],
            &[("x", input as u64), ("w", weights as u64), ("dst", out as u64)],
            &[("m", rows), ("n", out_rows), ("atoms", blocks), ("ldc", out_rows)], &[("input_scale", scale)]);
    }
    let (name, width) = if !fp4 { ("nvfp4_q8_1_matvec",1) }
        else if !batched && out_rows >= 32768 { ("nvfp4_nvfp4_matvec_r4",4) }
        else { ("nvfp4_nvfp4_matvec_r1",1) };
    dispatch(name, BATCHED[usize::from(batched)], stream, [out_rows.div_ceil(width), rows, 1],
        &[("input",input as u64),("weights",weights as u64),("output",out as u64)],
        &[("blocks",blocks),("out_rows",out_rows)], &[("input_scale",scale)])
}
pub unsafe fn nvfp4_q8_1_matvec(input: *const u8,w: *const u8,out: *mut f32,blocks: u32,n: u32,stream: cudaStream_t) -> cudaError_t {
    nv_product(input,w,out,1.0,blocks,n,1,false,false,stream)
}
pub unsafe fn nvfp4_q8_1_matmul(input: *const u8,w: *const u8,out: *mut f32,blocks: u32,n: u32,m: u32,stream: cudaStream_t) -> cudaError_t {
    nv_product(input,w,out,1.0,blocks,n,m,false,true,stream)
}
pub unsafe fn nvfp4_nvfp4_matvec(input: *const u8,w: *const u8,scale: f32,out: *mut f32,blocks: u32,n: u32,stream: cudaStream_t) -> cudaError_t {
    nv_product(input,w,out,scale,blocks,n,1,true,false,stream)
}
pub unsafe fn nvfp4_nvfp4_matmul(input: *const u8,w: *const u8,scale: f32,out: *mut f32,blocks: u32,n: u32,m: u32,stream: cudaStream_t) -> cudaError_t {
    nv_product(input,w,out,scale,blocks,n,m,true,true,stream)
}
pub unsafe fn quantize_nvfp4_f32(input: *const f32,scale: f32,out: *mut u8,n: u32,stream: cudaStream_t) -> cudaError_t {
    if n == 0 || n % 64 != 0 { return 1 }
    dispatch("quantize_nvfp4_f32", &[], stream, [(n/64).div_ceil(16),1,1],
             &[("input",input as u64),("input4",input as u64),("output",out as u64)],
             &[("aligned",u32::from(input as usize & 15 == 0)),("blocks",n/64)], &[("input_scale",scale)])
}
fn gather(name: &'static str,w: *const u8,out: *mut f32,cols: u32,row: u32,indices: *const u32,
          rows: u32,stride: u32,stream: cudaStream_t) -> cudaError_t {
    if cols % 64 != 0 || rows == 0 || stride < cols { return 1 }
    if cols == 0 { return 9 }
    dispatch(name, &[], stream, [cols/64,rows,1],
        &[("weights",w as u64),("output",out as u64),("indices",indices as u64)],
        &[("blocks_per_row",cols/64),("row_index",row),("out_stride",stride)], &[])
}
pub unsafe fn nvfp4_get_row_f32(w: *const u8,out: *mut f32,cols: u32,row: u32,stream: cudaStream_t) -> cudaError_t {
    gather("nvfp4_get_row_host",w,out,cols,row,w.cast(),1,cols,stream)
}
pub unsafe fn nvfp4_get_row_f32_device_u32(w: *const u8,out: *mut f32,cols: u32,ids: *const u32,stream: cudaStream_t) -> cudaError_t {
    gather("nvfp4_get_row_device",w,out,cols,0,ids,1,cols,stream)
}
pub unsafe fn nvfp4_get_rows_f32_device_u32(w: *const u8,ids: *const u32,out: *mut f32,cols: u32,rows: u32,stride: u32,stream: cudaStream_t) -> cudaError_t {
    gather("nvfp4_get_row_batched",w,out,cols,0,ids,rows,stride,stream)
}
