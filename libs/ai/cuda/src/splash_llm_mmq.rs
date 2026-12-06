//! LLM prefill MMQ (Slice 5d2) compiled from Splash into the device's primary context:
//! the q8_1_mmq activation quantizers and the J=128 Tensor Core MMQ with its stream-k
//! fixup for six GGUF kinds (`kernels/splash/llm_mmq.splash`, PTX-only, so it lives
//! beside the CUDA host outside the multi-target Vulkan kernel corpus).
//!
//! Every entry point mirrors its `llm_ops` op: the same arguments, the same validation
//! (1 = invalid value, 900 = a module missing during graph capture, 999 = anything else).
use crate::llm_ops::{CudaError, Stream, QUANT_IQ4NL, QUANT_IQ4XS, QUANT_Q3K, QUANT_Q4K, QUANT_Q5K, QUANT_Q6K};
use crate::ptx_driver::{current_device_ordinal, stream_is_capturing, PtxArgs, PtxDevice, PtxModule};
use crate::ptx_library::Library;
use crate::splash_llm::KernelKey;
use std::cell::RefCell;
use std::collections::{hash_map::Entry, HashMap};
use std::ffi::c_void;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

pub const MMQ_SPLASH_SOURCES: &[(&str, &str)] =
    &[("kernels/splash/llm_mmq.splash", include_str!("../kernels/splash/llm_mmq.splash"))];

// ---- specializations ---------------------------------------------------------------

/// (kind, kernel, weight buffer units per GGUF block: u32 words where every block is
/// 4-byte aligned, u16 halfwords otherwise).
const MMQ_KINDS: [(i32, &str, u64); 6] = [
    (QUANT_Q4K, "mmq_q4k", 36),
    (QUANT_Q5K, "mmq_q5k", 44),
    (QUANT_Q6K, "mmq_q6k", 105),
    (QUANT_Q3K, "mmq_q3k", 55),
    (QUANT_IQ4XS, "mmq_iq4xs", 34),
    (QUANT_IQ4NL, "mmq_iq4nl", 9),
];

fn mmq_key(name: &'static str, need_check: bool) -> KernelKey {
    KernelKey::new(name, &[("need_check", u32::from(need_check))])
}

fn fixup_key(need_check: bool) -> KernelKey {
    KernelKey::new("mmq_fixup", &[("need_check", u32::from(need_check))])
}

const QUANTIZE_DS4: KernelKey = KernelKey::base("quantize_mmq_ds4");
const QUANTIZE_D4: KernelKey = KernelKey::base("quantize_mmq_d4");

/// Every specialization a launch may pick: both quantizers, each kind's MMQ with and
/// without the row bounds check, and the fixup with and without it.
pub fn mmq_specs() -> Vec<KernelKey> {
    let mut keys = vec![QUANTIZE_DS4, QUANTIZE_D4];
    for need_check in [false, true] {
        keys.extend(MMQ_KINDS.iter().map(|&(_, name, _)| mmq_key(name, need_check)));
        keys.push(fixup_key(need_check));
    }
    keys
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

fn compile(device: &PtxDevice, key: KernelKey) -> Result<Arc<PtxModule>, String> {
    let compiled = COMPILER.with(|compiler| {
        let mut slot = compiler.borrow_mut();
        if slot.is_none() {
            *slot = Some(Library::new(MMQ_SPLASH_SOURCES)?);
        }
        slot.as_mut().unwrap().compile_constants(key.name, device.arch, key.constants())
    })?;
    Ok(Arc::new(device.load_ptx(key.name, &compiled)?))
}

/// Why a launch failed: a module missing while the stream captures a graph (900) or
/// anything else (999).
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
                eprintln!("Splash CUDA {what}: {e}");
                900
            }
            LaunchErr::Other(e) => {
                eprintln!("Splash CUDA {what}: {e}");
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

/// Compiles and loads every MMQ specialization not cached yet, before any CUDA graph
/// capture: a launch inside a capture cannot compile.
pub fn preload_llm_mmq_kernels(device_ordinal: i32) -> Result<(), String> {
    let (device, missing) = {
        let mut caches = cache();
        let entry = ensure_device(&mut caches, device_ordinal)?;
        let missing: Vec<_> = mmq_specs().into_iter().filter(|k| !entry.modules.contains_key(k)).collect();
        (entry.device.clone(), missing)
    };
    let mut modules = Vec::with_capacity(missing.len());
    for key in missing {
        modules.push((key, compile(&device, key)?));
    }
    let mut caches = cache();
    let entry = caches.get_mut(&device_ordinal).unwrap();
    for (key, module) in modules {
        entry.modules.entry(key).or_insert(module);
    }
    Ok(())
}

fn launch_args<'a>(
    module: &'a PtxModule,
    buffers: &[(&str, *const c_void)],
    set: impl FnOnce(PtxArgs<'a>) -> PtxArgs<'a>,
) -> PtxArgs<'a> {
    let mut args = module.args();
    for &(name, ptr) in buffers {
        args = args.buffer(name, ptr as usize as u64);
    }
    set(args)
}

// ---- quantize_mmq_{ds4,d4} ---------------------------------------------------------

unsafe fn quantize_mmq(
    key: KernelKey,
    x: *const f32,
    y: *mut c_void,
    k: i32,
    m: i32,
    stride_col: i32,
    stream: Stream,
) -> CudaError {
    if k <= 0 || m <= 0 || stride_col < k || k % 128 != 0 || stride_col % 4 != 0 {
        return 1;
    }
    // `y` is written as 32-bit words.
    if x.is_null() || y.is_null() || y as usize % 4 != 0 {
        return 1;
    }
    // One 128-thread group per 512 values of a column, as llama.cpp's launch.
    let grid = [m as u32, (k as u32).div_ceil(512), 1];
    if grid[1] > 65535 {
        return 1;
    }
    let run = || -> Result<(), LaunchErr> {
        let module = get_module(current_device_ordinal()?, key, stream)?;
        let args = launch_args(&module, &[("x", x.cast()), ("y", y.cast_const())], |a| {
            a.u32("k", k as u32).u32("m", m as u32).u32("stride_col", stride_col as u32)
        });
        unsafe { module.launch(&args, grid, stream) }.map_err(LaunchErr::Other)
    };
    match run() {
        Ok(()) => 0,
        Err(e) => e.status(key.name),
    }
}

/// `llm_ops::quantize_mmq_ds4`: f32 activations (columns `stride_col` floats apart) to
/// q8_1_mmq blocks with half2 (d, sum of the unquantized values) per 32 values.
pub unsafe fn try_quantize_mmq_ds4(
    x: *const f32,
    y: *mut c_void,
    k: i32,
    m: i32,
    stride_col: i32,
    stream: Stream,
) -> CudaError {
    quantize_mmq(QUANTIZE_DS4, x, y, k, m, stride_col, stream)
}

/// `llm_ops::quantize_mmq_d4`: as `try_quantize_mmq_ds4` with an f32 d per 32 values.
pub unsafe fn try_quantize_mmq_d4(
    x: *const f32,
    y: *mut c_void,
    k: i32,
    m: i32,
    stride_col: i32,
    stream: Stream,
) -> CudaError {
    quantize_mmq(QUANTIZE_D4, x, y, k, m, stride_col, stream)
}

// ---- mmq_kind_j128 -----------------------------------------------------------------

/// `llm_ops::mmq_kind_j128`: `dst[col * stride_col_dst + row]` = weight row `row` of `x`
/// (`n` rows of `k` values, `stride_row_x` blocks of its kind apart) dotted with q8_1_mmq
/// column `col` of `y` (`m` columns, a multiple of 128). With `nsm > 0` and a
/// `tmp_fixup` of `nsm * 128 * 128` floats, `nsm` groups split the K steps of all tiles
/// (stream-k) and a fixup pass adds the split tiles' partial sums.
pub unsafe fn try_mmq_kind_j128(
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
    if k <= 0 || n <= 0 || m <= 0 || k % 256 != 0 || m % 128 != 0 || stride_col_dst < n {
        return 1;
    }
    let blk_elems = if kind == QUANT_IQ4NL { 32 } else { 256 };
    if stride_row_x < k / blk_elems {
        return 1;
    }
    let Some(&(_, name, block_units)) = MMQ_KINDS.iter().find(|t| t.0 == kind) else {
        return 1;
    };
    if x.is_null() || y.is_null() || dst.is_null() {
        return 1;
    }
    // The kernels load `x` as 32-bit words (q4_K, q5_K, iq4_xs) or 16-bit halves, and
    // `y` as 32-bit words: a misaligned base would fault the context.
    let x_align = if matches!(kind, QUANT_Q4K | QUANT_Q5K | QUANT_IQ4XS) { 4 } else { 2 };
    if x as usize % x_align != 0 || y as usize % 4 != 0 {
        return 1;
    }
    let need_check = n % 128 != 0;
    let (iters, cols, rows) = ((k / 256) as u32, (m / 128) as u32, (n as u32).div_ceil(128));
    let tiles = u64::from(cols) * u64::from(rows);
    let stream_k = nsm > 0 && !tmp_fixup.is_null();
    let grid_x = if stream_k { nsm as u32 } else { tiles.min(u64::from(i32::MAX as u32)) as u32 };
    if !stream_k && tiles > u64::from(grid_x) {
        return 1;
    }
    let fixup = stream_k && tiles % u64::from(grid_x) != 0;
    // The scratch is only written for split tiles; bind dst when there is none.
    let tmp: *const c_void = if tmp_fixup.is_null() { dst.cast_const().cast() } else { tmp_fixup.cast_const().cast() };
    let aligned_y = u32::from(y as usize % 16 == 0);
    let aligned_output =
        u32::from((dst as usize | tmp as usize) % 16 == 0 && stride_col_dst % 4 == 0);
    let row_units = stride_row_x as u64 * block_units;
    // q6_K / q3_K read even K steps as words when the weights are word aligned.
    let x_words = u32::from(x as usize % 4 == 0 && row_units % 2 == 0);
    let run = || -> Result<(), LaunchErr> {
        let ordinal = current_device_ordinal()?;
        // Resolve both kernels before enqueueing the first.
        let main = get_module(ordinal, mmq_key(name, need_check), stream)?;
        let fix = if fixup { Some(get_module(ordinal, fixup_key(need_check), stream)?) } else { None };
        fn shared<'a>(a: PtxArgs<'a>, iters: u32, n: u32, m: u32, dst_stride: u32, grid_x: u32) -> PtxArgs<'a> {
            a.u32("iters", iters).u32("n_rows", n).u32("n_cols", m).u32("dst_stride", dst_stride).u32("grid_x", grid_x)
        }
        let dims = (iters, n as u32, m as u32, stride_col_dst as u32, grid_x);
        let args = launch_args(
            &main,
            &[("dst", dst.cast_const().cast()), ("tmp_fixup", tmp), ("w32", x), ("w16", x), ("y4", y), ("y32", y)],
            |a| shared(a, dims.0, dims.1, dims.2, dims.3, dims.4).u32("aligned_y", aligned_y).u64("row_units", row_units).u32("x_words", x_words),
        );
        unsafe { main.launch(&args, [grid_x, 1, 1], stream) }.map_err(LaunchErr::Other)?;
        if let Some(fix) = fix {
            let args = launch_args(
                &fix,
                &[("dst", dst.cast_const().cast()), ("tmp_fixup", tmp), ("output4", dst.cast_const().cast()), ("tmp_fixup4", tmp)],
                |a| shared(a, dims.0, dims.1, dims.2, dims.3, dims.4).u32("aligned_output", aligned_output),
            );
            unsafe { fix.launch(&args, [grid_x, 1, 1], stream) }.map_err(LaunchErr::Other)?;
        }
        Ok(())
    };
    match run() {
        Ok(()) => 0,
        Err(e) => e.status(name),
    }
}
