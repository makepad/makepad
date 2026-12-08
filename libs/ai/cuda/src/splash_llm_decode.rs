//! LLM decode kernels (Slice 5b) compiled from Splash into the device's primary context:
//! the q8_1 activation quantizer, the quantized mat-vecs (`llm_mmvq.splash`) and the
//! decode-path data movement, attention, sampling and state-cache kernels
//! (`llm_core.splash`). Both documents are PTX-only, so they live beside the CUDA host
//! (`kernels/splash/`), outside the multi-target Vulkan kernel corpus.
//!
//! Every entry point mirrors its `llm_ops` op: the same arguments, the same validation
//! (1 = invalid value, 900 = a module missing during graph capture, 999 = anything else).
use super::KernelKey;
use crate::llm_ops::{
    CudaError, Stream, QUANT_IQ3S, QUANT_IQ4NL, QUANT_IQ4XS, QUANT_Q3K, QUANT_Q4K, QUANT_Q5K, QUANT_Q6K,
    QUANT_Q80,
};
use crate::ptx_driver::{current_device_ordinal, stream_is_capturing, CUdeviceptr, PtxArgs, PtxDevice, PtxModule};
use crate::ptx_library::Library;
use std::cell::RefCell;
use std::collections::{hash_map::Entry, HashMap};
use std::ffi::c_void;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

pub const DECODE_SPLASH_SOURCES: &[(&str, &str)] = &[
    ("kernels/splash/llm_mmvq.splash", include_str!("../kernels/splash/llm_mmvq.splash")),
    ("kernels/splash/llm_core.splash", include_str!("../kernels/splash/llm_core.splash")),
];

// ---- module cache ------------------------------------------------------------------

struct DeviceCache {
    device: Arc<PtxDevice>,
    modules: HashMap<KernelKey, Arc<PtxModule>>,
    /// iq3s_grid (512 u32) uploaded once per device for the IQ3_S dequant.
    iq3s_grid: Option<CUdeviceptr>,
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
        Entry::Vacant(entry) => entry.insert(DeviceCache {
            device: PtxDevice::primary(ordinal)?,
            modules: HashMap::new(),
            iq3s_grid: None,
        }),
    })
}

fn compile(device: &PtxDevice, key: KernelKey) -> Result<Arc<PtxModule>, String> {
    let compiled = COMPILER.with(|compiler| {
        let mut slot = compiler.borrow_mut();
        if slot.is_none() {
            *slot = Some(Library::new(DECODE_SPLASH_SOURCES)?);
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

/// Compiles and loads `keys` that are not cached yet (outside any capture).
fn preload_keys(ordinal: i32, keys: impl IntoIterator<Item = KernelKey>) -> Result<(), String> {
    let (device, missing) = {
        let mut caches = cache();
        let entry = ensure_device(&mut caches, ordinal)?;
        let missing: Vec<_> = keys.into_iter().filter(|k| !entry.modules.contains_key(k)).collect();
        (entry.device.clone(), missing)
    };
    let mut modules = Vec::with_capacity(missing.len());
    for key in missing {
        modules.push((key, compile(&device, key)?));
    }
    let mut caches = cache();
    let entry = caches.get_mut(&ordinal).unwrap();
    for (key, module) in modules {
        entry.modules.entry(key).or_insert(module);
    }
    Ok(())
}

/// Launches `key` on `grid` with `buffers` (all non-null) and the scalar arguments `set`
/// adds. 0, or 1 for a grid the launch cannot take, else 900/999.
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

/// Every mode runs Splash: the nvcc decode kernels are gone.
fn routed(f: impl FnOnce() -> CudaError) -> Option<CudaError> {
    Some(f())
}

fn aligned(ptr: *const c_void, to: usize) -> bool {
    ptr as usize % to == 0
}

// ---- specializations ---------------------------------------------------------------

const MMVQ_KINDS: [(i32, &str); 7] = [
    (QUANT_Q4K, "mmvq_q81_q4k"),
    (QUANT_Q5K, "mmvq_q81_q5k"),
    (QUANT_Q6K, "mmvq_q81_q6k"),
    (QUANT_Q80, "mmvq_q81_q80"),
    (QUANT_Q3K, "mmvq_q81_q3k"),
    (QUANT_IQ4XS, "mmvq_q81_iq4xs"),
    (QUANT_IQ4NL, "mmvq_q81_iq4nl"),
];

const MMV_QUANT_KINDS: [(i32, &str); 4] =
    [(QUANT_Q4K, "mmv_quant_q4k"), (QUANT_Q5K, "mmv_quant_q5k"), (QUANT_Q6K, "mmv_quant_q6k"), (QUANT_Q80, "mmv_quant_q80")];

fn mmvq_key(name: &'static str, ncols: u32, fuse: u32) -> KernelKey {
    let warps = if ncols <= 4 { 4 } else { 2 };
    KernelKey::new(name, &[("ncols_dst", ncols), ("fuse_swiglu", fuse), ("workgroup_size_y", warps)])
}

fn mmv_quant_key(name: &'static str, m_max: u32) -> KernelKey {
    KernelKey::new(name, &[("m_max", m_max)])
}

/// The specializations a capture of ordinary decode launches: preloaded by
/// `preload_decode_kernels`. Batched MMVQ columns (2..=8) compile on first use outside a
/// capture, or through `preload_mmvq_batch`.
pub fn preload_specs() -> &'static [KernelKey] {
    static SPECS: OnceLock<Vec<KernelKey>> = OnceLock::new();
    SPECS.get_or_init(|| {
        let mut specs = vec![KernelKey::base("quantize_q81"), KernelKey::base("quantize_q81_batched")];
        for (kind, name) in MMVQ_KINDS {
            if kind != QUANT_Q80 {
                specs.extend([mmvq_key(name, 1, 0), mmvq_key(name, 1, 1)]);
            }
        }
        for (_, name) in MMV_QUANT_KINDS {
            specs.push(mmv_quant_key(name, 1));
        }
        specs.extend(core_preload_specs());
        specs
    })
}

/// Every specialization any entry point may launch (the emission tests compile them all).
pub fn decode_specs() -> Vec<KernelKey> {
    let mut specs = vec![KernelKey::base("quantize_q81"), KernelKey::base("quantize_q81_batched")];
    for (_, name) in MMVQ_KINDS {
        for ncols in 1..=8 {
            specs.extend([mmvq_key(name, ncols, 0), mmvq_key(name, ncols, 1)]);
        }
    }
    for (_, name) in MMV_QUANT_KINDS {
        specs.extend([1, 2, 4, 8].map(|m| mmv_quant_key(name, m)));
    }
    specs.extend(core_specs());
    specs
}

/// Preloads the decode hot set (and the device's IQ3_S grid) so a CUDA graph capture of
/// ordinary decode never compiles.
pub fn preload_decode_kernels(ordinal: i32) -> Result<(), String> {
    preload_keys(ordinal, preload_specs().iter().copied())?;
    iq3s_grid(ordinal).map(|_| ())
}

/// Preloads the MMVQ specialization a speculative-decode batch of `m` columns launches.
pub fn preload_mmvq_batch(ordinal: i32, kind: i32, m: i32) -> Result<(), String> {
    let name = MMVQ_KINDS.iter().find(|k| k.0 == kind).ok_or("unknown MMVQ kind")?.1;
    let m = u32::try_from(m).ok().filter(|m| (1..=8).contains(m)).ok_or("MMVQ batch must be 1..=8")?;
    preload_keys(ordinal, [mmvq_key(name, m, 0), mmvq_key(name, m, 1)])
}

// ---- llm_mmvq.splash ---------------------------------------------------------------

/// Bytes per GGUF block of `kind` and the buffer unit its blocks align to (4: read as
/// u32 words, 2: as u16 halfwords).
fn block_layout(kind: i32) -> Option<(usize, usize)> {
    Some(match kind {
        QUANT_Q4K => (144, 4),
        QUANT_Q5K => (176, 4),
        QUANT_IQ4XS => (136, 4),
        QUANT_Q6K => (210, 2),
        QUANT_Q3K => (110, 2),
        QUANT_Q80 => (34, 2),
        QUANT_IQ4NL => (18, 2),
        _ => return None,
    })
}

/// `y` = q8_1(`x`): `k` values, `k % 32 == 0`.
pub unsafe fn try_quantize_q81(x: *const f32, y: *mut c_void, k: i32, stream: Stream) -> Option<CudaError> {
    routed(|| {
        if k <= 0 || k % 32 != 0 || !aligned(y, 4) {
            return 1;
        }
        // One warp per q8_1 block.
        let k = k as u32;
        launch(KernelKey::base("quantize_q81"), stream, [k / 32, 1, 1], &[("x", x.cast()), ("y32", y)], |a| a)
    })
}

pub unsafe fn try_quantize_q81_batched(
    x: *const f32,
    q: *mut i8,
    d: *mut f32,
    k: i32,
    m: i32,
    col_stride: usize,
    stream: Stream,
) -> Option<CudaError> {
    routed(|| {
        if k <= 0 || m <= 0 || k % 32 != 0 || !aligned(q.cast(), 4) {
            return 1;
        }
        let nblk = (k / 32) as u32;
        launch(
            KernelKey::base("quantize_q81_batched"),
            stream,
            [nblk, m as u32, 1],
            &[("x", x.cast()), ("q32", q.cast()), ("d", d.cast())],
            |a| a.u32("nblk", nblk).u64("col_stride", col_stride as u64),
        )
    })
}

/// The shared MMVQ launch (llama.cpp `mul_mat_vec_q`, GENERIC table): `m` (1..=8)
/// q8_1 columns of `k / 32` blocks each, `n` weight rows, `dst[j * n + row]`.
#[allow(clippy::too_many_arguments)]
unsafe fn mmvq(
    kind: i32,
    src0: *const c_void,
    gate: *const c_void,
    y: *const c_void,
    dst: *mut f32,
    k: i32,
    n: i32,
    m: i32,
    row_bytes: usize,
    gate_row_bytes: usize,
    stream: Stream,
) -> CudaError {
    let fuse = !gate.is_null();
    let Some(&(_, name)) = MMVQ_KINDS.iter().find(|e| e.0 == kind) else { return 1 };
    let Some((blk, unit)) = block_layout(kind) else { return 1 };
    let per_256 = if matches!(kind, QUANT_Q80 | QUANT_IQ4NL) { blk * 8 } else { blk };
    if k <= 0 || n <= 0 || k % 256 != 0 || !(1..=8).contains(&m) {
        return 1;
    }
    if row_bytes < (k as usize / 256) * per_256 || row_bytes % blk != 0 || row_bytes % unit != 0 {
        return 1;
    }
    if !aligned(src0, unit) || !aligned(y, 4) {
        return 1;
    }
    let mut gate_delta = 0u64;
    if fuse {
        if gate_row_bytes != row_bytes || !aligned(gate, unit) {
            return 1;
        }
        let delta = (gate as i64).wrapping_sub(src0 as i64);
        gate_delta = (delta / unit as i64) as u64;
    }
    let (k, n, m) = (k as u32, n as u32, m as u32);
    let rows_per_block = if m == 1 { 1 } else { 2 };
    launch(
        mmvq_key(name, m, u32::from(fuse)),
        stream,
        [n.div_ceil(rows_per_block), 1, 1],
        &[("w32", src0), ("w16", src0), ("y32", y), ("dst", dst.cast())],
        |a| {
            a.u32("k", k)
                .u32("n", n)
                .u64("row_units", (row_bytes / unit) as u64)
                .u64("gate_delta", gate_delta)
        },
    )
}

#[allow(clippy::too_many_arguments)]
pub unsafe fn try_mmv_quant_q81(
    kind: i32,
    src0: *const c_void,
    y: *const c_void,
    dst: *mut f32,
    k: i32,
    n: i32,
    m: i32,
    src0_row_bytes: usize,
    _dst_col_elems: usize,
    stream: Stream,
) -> Option<CudaError> {
    routed(|| mmvq(kind, src0, std::ptr::null(), y, dst, k, n, m, src0_row_bytes, 0, stream))
}

#[allow(clippy::too_many_arguments)]
pub unsafe fn try_mmv_quant_q81_swiglu(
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
) -> Option<CudaError> {
    routed(|| {
        if gate.is_null() || gate_row_bytes == 0 {
            return 1;
        }
        mmvq(kind, up, gate, y, dst, k, n, m, up_row_bytes, gate_row_bytes, stream)
    })
}

/// The float-activation mat-vec over the legacy kinds (q8_0 in 272-byte units).
#[allow(clippy::too_many_arguments)]
pub unsafe fn try_mmv_quant(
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
) -> Option<CudaError> {
    routed(|| {
        let Some(&(_, name)) = MMV_QUANT_KINDS.iter().find(|e| e.0 == kind) else { return 1 };
        let unit = if matches!(kind, QUANT_Q4K | QUANT_Q5K) { 4 } else { 2 };
        if n <= 0 || m <= 0 || k <= 0 {
            return 0;
        }
        if m > 8 || !aligned(src0, unit) || src0_row_bytes % unit != 0 {
            return 1;
        }
        let m_max = match m {
            1 => 1,
            2 => 2,
            3 | 4 => 4,
            _ => 8,
        };
        let (k, n, m) = (k as u32, n as u32, m as u32);
        launch(
            mmv_quant_key(name, m_max),
            stream,
            [n.div_ceil(4), 1, 1],
            &[("w32", src0), ("w16", src0), ("x", src1.cast()), ("dst", dst.cast())],
            |a| {
                a.u32("k", k)
                    .u32("n", n)
                    .u32("m", m)
                    .u64("row_units", (src0_row_bytes / unit) as u64)
                    .u64("x_col", src1_col_elems as u64)
                    .u64("d_col", dst_col_elems as u64)
            },
        )
    })
}

// ---- llm_core.splash ---------------------------------------------------------------

/// The u16/u32 buffer unit, kernel suffix and 256-value unit (in buffer units) of a
/// dequantizable kind.
const DEQUANT_KINDS: [(i32, &str, &str, usize, u32); 8] = [
    (QUANT_Q4K, "dequant_bf16_q4k", "get_rows_q4k", 4, 36),
    (QUANT_Q5K, "dequant_bf16_q5k", "get_rows_q5k", 4, 44),
    (QUANT_Q6K, "dequant_bf16_q6k", "get_rows_q6k", 2, 105),
    (QUANT_Q80, "dequant_bf16_q80", "get_rows_q80", 2, 136),
    (QUANT_Q3K, "dequant_bf16_q3k", "get_rows_q3k", 2, 55),
    (QUANT_IQ4XS, "dequant_bf16_iq4xs", "get_rows_iq4xs", 4, 34),
    (QUANT_IQ4NL, "dequant_bf16_iq4nl", "get_rows_iq4nl", 2, 72),
    (QUANT_IQ3S, "dequant_bf16_iq3s", "get_rows_iq3s", 2, 55),
];

const MMV_F32_WG: [u32; 8] = [32, 64, 96, 128, 160, 192, 224, 256];

fn mmv_f32_m1_key(wg: u32) -> KernelKey {
    KernelKey::new("mmv_f32_m1", &[("workgroup_size", wg)])
}

const MMV_F32_V4_WG: [u32; 5] = [32, 64, 128, 256, 512];

fn mmv_f32_m1_v4_key(wg: u32) -> KernelKey {
    KernelKey::new("mmv_f32_m1_v4", &[("workgroup_size", wg)])
}

fn cast_key(src: u32, dst: u32) -> KernelKey {
    KernelKey::new("cast_contiguous", &[("src_type", src), ("dst_type", dst)])
}

fn copy_key(elem: u32, wide: u32) -> KernelKey {
    KernelKey::new("copy_strided", &[("elem", elem), ("wide", wide)])
}

fn flash_key(kv_q8: u32, chunks: u32) -> KernelKey {
    KernelKey::new("flash_decode", &[("kv_q8", kv_q8), ("chunks", chunks)])
}

/// The vec4 kernels for S_v 128 with 16-byte aligned operands (`vec4`), else the
/// scalar lane-strided one.
fn gdn_key(sv: u32, gate_g: u32, checkpoints: u32, vec4: bool) -> KernelKey {
    let kda = u32::from(gate_g != 1);
    match sv {
        128 if vec4 && kda == 1 => KernelKey::new("gdn_v4_vecg_state_cache", &[("checkpoints", checkpoints)]),
        128 if vec4 => KernelKey::new("gdn_v4_state_cache", &[("checkpoints", checkpoints)]),
        _ => KernelKey::new(
            "gdn_state_cache",
            &[("per", sv / 32), ("gate_mode", 1 + kda), ("checkpoints", checkpoints)],
        ),
    }
}

fn core_preload_specs() -> Vec<KernelKey> {
    let mut specs: Vec<KernelKey> = MMV_F32_WG.iter().map(|&wg| mmv_f32_m1_key(wg)).collect();
    specs.extend(MMV_F32_V4_WG.iter().map(|&wg| mmv_f32_m1_v4_key(wg)));
    specs.extend([
        KernelKey::base("mmv_f32_multi"),
        KernelKey::base("get_rows_f32"),
        KernelKey::new("get_rows_16", &[("mode", 0)]),
        KernelKey::new("get_rows_16", &[("mode", 1)]),
        KernelKey::new("set_rows", &[("mode", 0)]),
        KernelKey::new("set_rows", &[("mode", 1)]),
        KernelKey::base("set_rows_q8_0"),
        KernelKey::base("dequant_q8_0_f16"),
        copy_key(2, 0),
        copy_key(4, 0),
        flash_key(0, 2),
        flash_key(1, 2),
        KernelKey::base("mks_prep"),
        KernelKey::base("mks_exp"),
        KernelKey::base("mks_select"),
    ]);
    for (s, d) in (0..3).flat_map(|s| (0..3).map(move |d| (s, d))) {
        specs.push(cast_key(s, d));
    }
    for ck in 0..2 {
        specs.extend([gdn_key(128, 1, ck, true), gdn_key(128, 128, ck, true)]);
    }
    specs
}

fn core_specs() -> Vec<KernelKey> {
    let mut specs = core_preload_specs();
    for (_, dequant, gather, _, _) in DEQUANT_KINDS {
        specs.extend([KernelKey::base(dequant), KernelKey::base(gather)]);
    }
    specs.extend([
        KernelKey::base("cast_f32_bf16"),
        KernelKey::base("cast_f32_f16_split"),
        KernelKey::new("mul_mat_batched", &[("a_f16", 0)]),
        KernelKey::new("mul_mat_batched", &[("a_f16", 1)]),
        KernelKey::base("rope_vision"),
        KernelKey::new("upscale_bilinear", &[("aa", 0)]),
        KernelKey::new("upscale_bilinear", &[("aa", 1)]),
        KernelKey::base("im2col_1d_f32"),
        copy_key(2, 1),
        copy_key(4, 1),
        flash_key(0, 8),
        flash_key(1, 8),
    ]);
    for ck in 0..2 {
        for sv in [32, 64, 128] {
            specs.extend([gdn_key(sv, 1, ck, false), gdn_key(sv, sv, ck, false)]);
        }
    }
    specs
}

/// The device's iq3s_grid buffer (512 u32), uploaded on first use.
fn iq3s_grid(ordinal: i32) -> Result<CUdeviceptr, String> {
    let mut caches = cache();
    let entry = ensure_device(&mut caches, ordinal)?;
    if let Some(grid) = entry.iq3s_grid {
        return Ok(grid);
    }
    let bytes: Vec<u8> = IQ3S_GRID.iter().flat_map(|w| w.to_le_bytes()).collect();
    let ptr = entry.device.alloc(bytes.len())?;
    entry.device.upload(ptr, &bytes, std::ptr::null_mut())?;
    entry.device.sync_stream(std::ptr::null_mut())?;
    entry.iq3s_grid = Some(ptr);
    Ok(ptr)
}

/// The grid for an IQ3_S launch on `stream`: 900 while a capture would have to upload it.
fn iq3s_grid_for(stream: Stream) -> Result<*const c_void, CudaError> {
    let run = || -> Result<CUdeviceptr, LaunchErr> {
        let ordinal = current_device_ordinal()?;
        if let Some(grid) = cache().get(&ordinal).and_then(|d| d.iq3s_grid) {
            return Ok(grid);
        }
        if stream_is_capturing(stream)? {
            return Err(LaunchErr::CaptureUnsupported("iq3s_grid not uploaded before graph capture".into()));
        }
        Ok(iq3s_grid(ordinal)?)
    };
    run().map(|p| p as usize as *const c_void).map_err(|e| e.status("iq3s_grid"))
}

/// `bytes` in `unit`s, when it divides.
fn units(bytes: usize, unit: usize) -> Option<u64> {
    (bytes % unit == 0).then_some((bytes / unit) as u64)
}

/// Non-negative i32 arguments as u32.
fn dims<const N: usize>(v: [i32; N]) -> Option<[u32; N]> {
    let mut out = [0u32; N];
    for (o, x) in out.iter_mut().zip(v) {
        *o = u32::try_from(x).ok()?;
    }
    Some(out)
}

pub unsafe fn try_mmv_f32(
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
) -> Option<CudaError> {
    routed(|| {
        let Some([k, n, m]) = dims([k, n, m]) else { return 1 };
        if n == 0 || m == 0 {
            return 0;
        }
        let bufs = |a: &'static str, b: &'static str| [(a, src0.cast()), (b, src1.cast()), ("dst", dst.cast_const().cast())];
        // One column of 16-byte aligned float4 rows: the block size with the fewest
        // iterations, up to 512 (a short N leaves most SMs idle otherwise).
        if m == 1
            && k % 4 == 0
            && src0_row_elems % 4 == 0
            && src1_col_elems == k as usize
            && aligned(src0.cast(), 16)
            && aligned(src1.cast(), 16)
        {
            let ncols4 = k / 4;
            let iters = |wg: u32| ncols4.div_ceil(wg);
            let wg = MMV_F32_V4_WG.iter().copied().fold(32, |best, wg| if iters(wg) < iters(best) { wg } else { best });
            return launch(mmv_f32_m1_v4_key(wg), stream, [n, 1, 1], &bufs("x4", "y4"), |a| {
                a.u32("ncols4", ncols4).u64("row4", (src0_row_elems / 4) as u64)
            });
        }
        // llama.cpp mmvf: one column, float2 rows, the block size with the fewest
        // iterations (mmvf.cu:426-438).
        if m == 1
            && k % 2 == 0
            && src0_row_elems % 2 == 0
            && src1_col_elems == k as usize
            && aligned(src0.cast(), 8)
            && aligned(src1.cast(), 8)
        {
            let iters = |wg: u32| k.div_ceil(2 * wg);
            let wg = MMV_F32_WG.iter().copied().fold(32, |best, wg| if iters(wg) < iters(best) { wg } else { best });
            return launch(mmv_f32_m1_key(wg), stream, [n, 1, 1], &bufs("x2", "y2"), |a| {
                a.u32("ncols2", k / 2).u64("row2", (src0_row_elems / 2) as u64)
            });
        }
        launch(KernelKey::base("mmv_f32_multi"), stream, [n.div_ceil(4), 1, 1], &bufs("w", "x"), |a| {
            a.u32("k", k)
                .u32("n", n)
                .u32("m", m)
                .u64("row", src0_row_elems as u64)
                .u64("x_col", src1_col_elems as u64)
                .u64("d_col", dst_col_elems as u64)
        })
    })
}

pub unsafe fn try_dequant_rows_bf16(
    kind: i32,
    src: *const c_void,
    dst: *mut c_void,
    rows: i32,
    k: i32,
    src_row_bytes: usize,
    stream: Stream,
) -> Option<CudaError> {
    routed(|| {
        let Some(&(_, name, _, unit, _)) = DEQUANT_KINDS.iter().find(|e| e.0 == kind) else { return 1 };
        let Some([rows, k]) = dims([rows, k]) else { return 1 };
        let Some(src_row) = units(src_row_bytes, unit) else { return 1 };
        if rows == 0 || k == 0 || k % 256 != 0 || !aligned(src, unit) || !aligned(dst, 4) {
            return 1;
        }
        let mut bufs = vec![("w32", src), ("w16", src), ("out32", dst.cast_const())];
        if kind == QUANT_IQ3S {
            match iq3s_grid_for(stream) {
                Ok(grid) => bufs.push(("grid", grid)),
                Err(status) => return status,
            }
        }
        launch(KernelKey::base(name), stream, [k / 256, rows, 1], &bufs, |a| {
            a.u32("ne0", k).u64("src_row", src_row).u64("dst_row", u64::from(k / 2))
        })
    })
}

pub unsafe fn try_get_rows_quant(
    kind: i32,
    src: *const c_void,
    rows: *const i32,
    dst: *mut c_void,
    ne0: i32,
    nrows: i32,
    src_nb1: usize,
    dst_nb1: usize,
    stream: Stream,
) -> Option<CudaError> {
    routed(|| {
        let Some(&(_, _, name, unit, _)) = DEQUANT_KINDS.iter().find(|e| e.0 == kind) else { return 1 };
        let Some([ne0, nrows]) = dims([ne0, nrows]) else { return 1 };
        if ne0 == 0 || nrows == 0 {
            return 0;
        }
        let block = if kind == QUANT_Q80 { 32 } else { 256 };
        let (Some(src_row), Some(dst_row)) = (units(src_nb1, unit), units(dst_nb1, 4)) else { return 1 };
        if ne0 % block != 0 || !aligned(src, unit) || !aligned(dst, 4) {
            return 1;
        }
        let mut bufs = vec![("w32", src), ("w16", src), ("rows", rows.cast()), ("outf", dst.cast_const())];
        if kind == QUANT_IQ3S {
            match iq3s_grid_for(stream) {
                Ok(grid) => bufs.push(("grid", grid)),
                Err(status) => return status,
            }
        }
        launch(KernelKey::base(name), stream, [ne0.div_ceil(256), nrows, 1], &bufs, |a| {
            a.u32("ne0", ne0).u64("src_row", src_row).u64("dst_row", dst_row)
        })
    })
}

/// get_rows_f32 / get_rows_16 / set_rows (f32, f16): `src_unit` and `dst_unit` the
/// element sizes the strides divide by.
#[allow(clippy::too_many_arguments)]
unsafe fn rows_op(
    key: KernelKey,
    src: *const c_void,
    rows: *const i32,
    dst: *mut c_void,
    ne0: i32,
    nrows: i32,
    src_nb1: usize,
    dst_nb1: usize,
    src_unit: usize,
    dst_unit: usize,
    stream: Stream,
) -> CudaError {
    let Some([ne0, nrows]) = dims([ne0, nrows]) else { return 1 };
    if ne0 == 0 || nrows == 0 {
        return 0;
    }
    let (Some(src_row), Some(dst_row)) = (units(src_nb1, src_unit), units(dst_nb1, dst_unit)) else { return 1 };
    if !aligned(src, src_unit) || !aligned(dst, dst_unit) {
        return 1;
    }
    launch(
        key,
        stream,
        [ne0.div_ceil(256), nrows, 1],
        &[("src32", src), ("src16", src), ("rows", rows.cast()), ("dst32", dst.cast_const()), ("dst16", dst.cast_const())],
        |a| a.u32("ne0", ne0).u64("src_row", src_row).u64("dst_row", dst_row),
    )
}

pub unsafe fn try_get_rows_f32(
    src: *const c_void,
    rows: *const i32,
    dst: *mut c_void,
    ne0: i32,
    nrows: i32,
    src_nb1: usize,
    dst_nb1: usize,
    stream: Stream,
) -> Option<CudaError> {
    routed(|| rows_op(KernelKey::base("get_rows_f32"), src, rows, dst, ne0, nrows, src_nb1, dst_nb1, 4, 4, stream))
}

pub unsafe fn try_get_rows_16(
    is_bf16: i32,
    src: *const c_void,
    rows: *const i32,
    dst: *mut c_void,
    ne0: i32,
    nrows: i32,
    src_nb1: usize,
    dst_nb1: usize,
    stream: Stream,
) -> Option<CudaError> {
    routed(|| {
        let key = KernelKey::new("get_rows_16", &[("mode", u32::from(is_bf16 != 0))]);
        rows_op(key, src, rows, dst, ne0, nrows, src_nb1, dst_nb1, 2, 4, stream)
    })
}

pub unsafe fn try_set_rows(
    dst_is_f16: i32,
    src: *const c_void,
    rows: *const i32,
    dst: *mut c_void,
    ne0: i32,
    nrows: i32,
    src_nb1: usize,
    dst_nb1: usize,
    stream: Stream,
) -> Option<CudaError> {
    routed(|| {
        if dst_is_f16 != 2 {
            let f16 = u32::from(dst_is_f16 != 0);
            let key = KernelKey::new("set_rows", &[("mode", f16)]);
            return rows_op(key, src, rows, dst, ne0, nrows, src_nb1, dst_nb1, 4, if f16 == 1 { 2 } else { 4 }, stream);
        }
        // q8_0 rows: one warp per 32-value block, eight blocks per workgroup.
        let Some([ne0, nrows]) = dims([ne0, nrows]) else { return 1 };
        let blocks = ne0 / 32;
        if blocks == 0 || nrows == 0 {
            return 0;
        }
        let (Some(src_row), Some(dst_row)) = (units(src_nb1, 4), units(dst_nb1, 2)) else { return 1 };
        if !aligned(src, 4) || !aligned(dst, 2) {
            return 1;
        }
        launch(
            KernelKey::base("set_rows_q8_0"),
            stream,
            [blocks.div_ceil(8), nrows, 1],
            &[("src", src), ("rows", rows.cast()), ("dst16", dst.cast_const())],
            |a| a.u32("ne0", ne0).u64("src_row", src_row).u64("dst_row", dst_row),
        )
    })
}

pub unsafe fn try_dequant_q8_0_f16(
    src: *const c_void,
    dst: *mut c_void,
    ne0: i32,
    ne1: i32,
    ne2: i32,
    nb1: usize,
    nb2: usize,
    stream: Stream,
) -> Option<CudaError> {
    routed(|| {
        let Some([ne0, ne1, ne2]) = dims([ne0, ne1, ne2]) else { return 1 };
        if ne0 == 0 || ne1 == 0 || ne2 == 0 {
            return 0;
        }
        let (Some(nb1), Some(nb2)) = (units(nb1, 2), units(nb2, 2)) else { return 1 };
        if !aligned(src, 2) || !aligned(dst, 2) {
            return 1;
        }
        let nblk = ne0.div_ceil(32);
        let Some(gx) = ne1.checked_mul(nblk) else { return 1 };
        launch(
            KernelKey::base("dequant_q8_0_f16"),
            stream,
            [gx, ne2, 1],
            &[("src16", src), ("dst16", dst.cast_const())],
            |a| a.u32("ne0", ne0).u32("ne1", ne1).u32("nblk", nblk).u64("nb1", nb1).u64("nb2", nb2),
        )
    })
}

#[allow(clippy::too_many_arguments)]
unsafe fn cast_f32(
    name: &'static str,
    src: *const c_void,
    hi: *mut c_void,
    lo: *mut c_void,
    k: i32,
    m: i32,
    src_nb0: usize,
    src_nb1: usize,
    stream: Stream,
) -> CudaError {
    let Some([k, m]) = dims([k, m]) else { return 1 };
    if k == 0 || m == 0 {
        return 0;
    }
    let (Some(s0), Some(s1)) = (units(src_nb0, 4), units(src_nb1, 4)) else { return 1 };
    if !aligned(src, 4) || !aligned(hi, 2) || !aligned(lo, 2) {
        return 1;
    }
    launch(
        KernelKey::base(name),
        stream,
        [k.div_ceil(256), m.min(65535), 1],
        &[("src", src), ("dst16", hi.cast_const()), ("lo16", lo.cast_const())],
        |a| a.u32("k", k).u32("m", m).u64("s0", s0).u64("s1", s1),
    )
}

pub unsafe fn try_cast_f32_bf16(
    src: *const c_void,
    dst: *mut c_void,
    k: i32,
    m: i32,
    src_nb0: usize,
    src_nb1: usize,
    stream: Stream,
) -> Option<CudaError> {
    routed(|| cast_f32("cast_f32_bf16", src, dst, dst, k, m, src_nb0, src_nb1, stream))
}

pub unsafe fn try_cast_f32_f16_split(
    src: *const c_void,
    hi: *mut c_void,
    lo: *mut c_void,
    k: i32,
    m: i32,
    src_nb0: usize,
    src_nb1: usize,
    stream: Stream,
) -> Option<CudaError> {
    routed(|| cast_f32("cast_f32_f16_split", src, hi, lo, k, m, src_nb0, src_nb1, stream))
}

pub unsafe fn try_cast_contiguous(
    src_type: i32,
    dst_type: i32,
    src: *const c_void,
    dst: *mut c_void,
    n: usize,
    stream: Stream,
) -> Option<CudaError> {
    routed(|| {
        if !(0..=2).contains(&src_type) || !(0..=2).contains(&dst_type) {
            return 1;
        }
        if n == 0 {
            return 0;
        }
        let size = |t: i32| if t == 0 { 4 } else { 2 };
        if !aligned(src, size(src_type)) || !aligned(dst, size(dst_type)) {
            return 1;
        }
        let Ok(groups) = u32::try_from(n.div_ceil(256)) else { return 1 };
        launch(
            cast_key(src_type as u32, dst_type as u32),
            stream,
            [groups, 1, 1],
            &[("s32", src), ("s16", src), ("d32", dst.cast_const()), ("d16", dst.cast_const())],
            |a| a.u64("n", n as u64),
        )
    })
}

pub unsafe fn try_mul_mat_batched(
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
) -> Option<CudaError> {
    routed(|| {
        let Some([k, n, m, ne2, ne3, a_ne2, a_ne3]) = dims([k, n, m, ne2, ne3, a_ne2, a_ne3]) else { return 1 };
        if n == 0 || m == 0 || ne2 == 0 || ne3 == 0 {
            return 0;
        }
        if a_ne2 == 0 || a_ne3 == 0 || ne2 / a_ne2 == 0 || ne3 / a_ne3 == 0 {
            return 1;
        }
        let au = if a_is_f16 != 0 { 2 } else { 4 };
        let strides = [
            units(a_nb0, au),
            units(a_nb1, au),
            units(a_nb2, au),
            units(a_nb3, au),
            units(b_nb0, 4),
            units(b_nb1, 4),
            units(b_nb2, 4),
            units(b_nb3, 4),
            units(d_nb0, 4),
            units(d_nb1, 4),
            units(d_nb2, 4),
            units(d_nb3, 4),
        ];
        let Some([a0, a1, a2, a3, b0, b1, b2, b3, d0, d1, d2, d3]) = strides.into_iter().collect::<Option<Vec<_>>>().map(|v| <[u64; 12]>::try_from(v).unwrap()) else {
            return 1;
        };
        let Some(batches) = ne2.checked_mul(ne3) else { return 1 };
        if !aligned(a, au) || !aligned(b, 4) || !aligned(dst, 4) {
            return 1;
        }
        launch(
            KernelKey::new("mul_mat_batched", &[("a_f16", u32::from(a_is_f16 != 0))]),
            stream,
            [n.div_ceil(4), m, batches],
            &[("a32", a), ("a16", a), ("b", b), ("dst", dst.cast_const())],
            |p| {
                p.u32("k", k)
                    .u32("n", n)
                    .u32("ne2", ne2)
                    .u32("g2", ne2 / a_ne2)
                    .u32("g3", ne3 / a_ne3)
                    .u64("a0", a0)
                    .u64("a1", a1)
                    .u64("a2", a2)
                    .u64("a3", a3)
                    .u64("b0", b0)
                    .u64("b1", b1)
                    .u64("b2", b2)
                    .u64("b3", b3)
                    .u64("d0", d0)
                    .u64("d1", d1)
                    .u64("d2", d2)
                    .u64("d3", d3)
            },
        )
    })
}

/// Byte strides in floats.
fn f32_strides<const N: usize>(nb: [usize; N]) -> Option<[u64; N]> {
    let mut out = [0u64; N];
    for (o, b) in out.iter_mut().zip(nb) {
        *o = units(b, 4)?;
    }
    Some(out)
}

pub unsafe fn try_rope_vision(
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
) -> Option<CudaError> {
    routed(|| {
        let Some([ne0, ne1, ne2, ne3, n_dims, sect_0, sect_1]) = dims([ne0, ne1, ne2, ne3, n_dims, sect_0, sect_1])
        else {
            return 1;
        };
        if ne1 == 0 || ne2 == 0 || ne3 == 0 {
            return 0;
        }
        let Some([s0, s1, s2, s3, d0, d1, d2, d3]) =
            f32_strides([s_nb0, s_nb1, s_nb2, s_nb3, d_nb0, d_nb1, d_nb2, d_nb3])
        else {
            return 1;
        };
        if n_dims == 0 || sect_0 + sect_1 == 0 || !aligned(src, 4) || !aligned(dst, 4) {
            return 1;
        }
        // powf(freq_base, -2 p / n_dims) as exp2(p * theta_k); the YaRN magnitude as
        // kernels.cu folds it.
        let theta_k = (-2.0 / f64::from(n_dims) * f64::from(freq_base).log2()) as f32;
        let mut mscale = attn_factor;
        if ext_factor != 0.0 {
            mscale *= 1.0 + 0.1 * (1.0 / freq_scale).ln();
        }
        launch(
            KernelKey::base("rope_vision"),
            stream,
            [ne1, ne2, ne3],
            &[("src", src), ("pos", pos.cast()), ("dst", dst.cast_const())],
            |a| {
                a.u32("ne0", ne0)
                    .u32("ne2", ne2)
                    .u32("n_dims", n_dims)
                    .u32("sect_0", sect_0)
                    .u32("sect_1", sect_1)
                    .f32("theta_k", theta_k)
                    .f32("freq_scale", freq_scale)
                    .f32("ext_factor", ext_factor)
                    .f32("mscale", mscale)
                    .f32("corr_dim0", corr_dim0)
                    .f32("corr_dim1", corr_dim1)
                    .u64("s0", s0)
                    .u64("s1", s1)
                    .u64("s2", s2)
                    .u64("s3", s3)
                    .u64("d0", d0)
                    .u64("d1", d1)
                    .u64("d2", d2)
                    .u64("d3", d3)
            },
        )
    })
}

pub unsafe fn try_upscale_bilinear(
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
) -> Option<CudaError> {
    routed(|| {
        let Some([_, _, ne0, ne1, ne2, ne3]) = dims([ne00, ne01, ne0, ne1, ne2, ne3]) else { return 1 };
        if ne1 == 0 || ne2 == 0 || ne3 == 0 {
            return 0;
        }
        let Some([s00, s01, s02, s03, d1, d2, d3]) = f32_strides([s_nb00, s_nb01, s_nb02, s_nb03, d_nb1, d_nb2, d_nb3])
        else {
            return 1;
        };
        if !aligned(src, 4) || !aligned(dst, 4) {
            return 1;
        }
        launch(
            KernelKey::new("upscale_bilinear", &[("aa", u32::from(aa != 0))]),
            stream,
            [ne1, ne2, ne3],
            &[("src", src), ("dst", dst.cast_const())],
            |a| {
                a.i32("ne00", ne00)
                    .i32("ne01", ne01)
                    .u32("ne0", ne0)
                    .f32("sf2", sf2)
                    .f32("sf3", sf3)
                    .f32("sfx", sfx)
                    .f32("sfy", sfy)
                    .f32("poffs", poffs)
                    .u64("s00", s00)
                    .u64("s01", s01)
                    .u64("s02", s02)
                    .u64("s03", s03)
                    .u64("d1", d1)
                    .u64("d2", d2)
                    .u64("d3", d3)
            },
        )
    })
}

pub unsafe fn try_im2col_1d_f32(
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
) -> Option<CudaError> {
    routed(|| {
        let Some([iw, ic, n, kw, ow, s0, p0, d0]) = dims([iw, ic, n, kw, ow, s0, p0, d0]) else { return 1 };
        if ic == 0 || n == 0 || kw == 0 || ow == 0 {
            return 0;
        }
        let Some(cols) = ic.checked_mul(kw) else { return 1 };
        let cb = cols.div_ceil(256);
        let Some(gx) = ow.checked_mul(cb) else { return 1 };
        if !aligned(src, 4) || !aligned(dst, 4) {
            return 1;
        }
        launch(KernelKey::base("im2col_1d_f32"), stream, [gx, n, 1], &[("src", src), ("dst", dst.cast_const())], |a| {
            a.u32("iw", iw)
                .u32("ic", ic)
                .u32("kw", kw)
                .u32("ow", ow)
                .u32("s0", s0)
                .u32("p0", p0)
                .u32("d0", d0)
                .u32("cols", cols)
                .u32("cb", cb)
        })
    })
}

/// ggml's fastdiv magic (init_fastdiv_values): q = (mulhi(x, m) + x) >> l for x < 2^31.
fn fastdiv(d: u32) -> (u32, u32) {
    let l = 32 - (d - 1).leading_zeros();
    let m = ((1u64 << 32) * ((1u64 << l) - u64::from(d)) / u64::from(d) + 1) as u32;
    (m, l)
}

pub unsafe fn try_copy_strided(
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
) -> Option<CudaError> {
    routed(|| {
        let Some(se) = dims([s_ne0, s_ne1, s_ne2, s_ne3]) else { return 1 };
        let Some(de) = dims([d_ne0, d_ne1, d_ne2, d_ne3]) else { return 1 };
        let count = |e: [u32; 4]| e.iter().map(|&x| u64::from(x)).product::<u64>();
        let total = count(de);
        if total != count(se) {
            return 1;
        }
        if total == 0 {
            return 0;
        }
        let elem = if elem_size == 2 { 2 } else { 4 };
        let strides = [s_nb0, s_nb1, s_nb2, s_nb3, d_nb0, d_nb1, d_nb2, d_nb3].map(|b| units(b, elem));
        let Some([sb0, sb1, sb2, sb3, db0, db1, db2, db3]) = strides.into_iter().collect::<Option<Vec<_>>>().map(|v| <[u64; 8]>::try_from(v).unwrap()) else {
            return 1;
        };
        let Ok(groups) = u32::try_from(total.div_ceil(256)) else { return 1 };
        if !aligned(src, elem) || !aligned(dst, elem) {
            return 1;
        }
        let wide = u32::from(total >= 1 << 31);
        let [(sm0, sl0), (sm1, sl1), (sm2, sl2)] = [se[0], se[1], se[2]].map(fastdiv);
        let [(dm0, dl0), (dm1, dl1), (dm2, dl2)] = [de[0], de[1], de[2]].map(fastdiv);
        launch(
            copy_key(elem as u32, wide),
            stream,
            [groups, 1, 1],
            &[("s32", src), ("s16", src), ("d32", dst.cast_const()), ("d16", dst.cast_const())],
            |a| {
                a.u64("total", total)
                    .u32("sn0", se[0])
                    .u32("sn1", se[1])
                    .u32("sn2", se[2])
                    .u32("dn0", de[0])
                    .u32("dn1", de[1])
                    .u32("dn2", de[2])
                    .u32("sm0", sm0)
                    .u32("sm1", sm1)
                    .u32("sm2", sm2)
                    .u32("dm0", dm0)
                    .u32("dm1", dm1)
                    .u32("dm2", dm2)
                    .u32("sl0", sl0)
                    .u32("sl1", sl1)
                    .u32("sl2", sl2)
                    .u32("dl0", dl0)
                    .u32("dl1", dl1)
                    .u32("dl2", dl2)
                    .u64("sb0", sb0)
                    .u64("sb1", sb1)
                    .u64("sb2", sb2)
                    .u64("sb3", sb3)
                    .u64("db0", db0)
                    .u64("db1", db1)
                    .u64("db2", db2)
                    .u64("db3", db3)
            },
        )
    })
}

pub unsafe fn try_flash_decode(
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
) -> Option<CudaError> {
    routed(|| {
        let Some([d, dv, kc, n_q, h, hkv]) = dims([d, dv, kc, n_q, h, hkv]) else { return 1 };
        if kv_q8 != 0 && (d % 32 != 0 || dv % 32 != 0) {
            return 1;
        }
        if n_q == 0 || h == 0 {
            return 0;
        }
        // q and the output row sit in registers: 128 lanes x `chunks`.
        let chunks = match d.max(dv) {
            0..=256 => 2,
            257..=1024 => 8,
            _ => {
                eprintln!("Splash CUDA flash_decode: head size {} beyond 1024", d.max(dv));
                return 1;
            }
        };
        if hkv == 0 || h / hkv == 0 {
            return 1;
        }
        let (Some(q1), Some(q2), Some(d1), Some(d2)) = (units(q_nb1, 4), units(q_nb2, 4), units(d_nb1, 4), units(d_nb2, 4))
        else {
            return 1;
        };
        let (Some(k1), Some(k2), Some(v1), Some(v2), Some(m1)) =
            (units(k_nb1, 2), units(k_nb2, 2), units(v_nb1, 2), units(v_nb2, 2), units(m_nb1, 2))
        else {
            return 1;
        };
        if !aligned(q, 4) || !aligned(dst, 4) || !aligned(k, 2) || !aligned(v, 2) || !aligned(mask, 2) {
            return 1;
        }
        launch(
            flash_key(u32::from(kv_q8 != 0), chunks),
            stream,
            [h, n_q, 1],
            &[("q", q), ("k16", k), ("v16", v), ("mask", mask), ("dst", dst.cast_const())],
            |a| {
                a.u32("d", d)
                    .u32("dv", dv)
                    .u32("kc", kc)
                    .u32("gqa", h / hkv)
                    .f32("scale", scale)
                    .u64("q1", q1)
                    .u64("q2", q2)
                    .u64("k1", k1)
                    .u64("k2", k2)
                    .u64("v1", v1)
                    .u64("v2", v2)
                    .u64("m1", m1)
                    .u64("d1", d1)
                    .u64("d2", d2)
            },
        )
    })
}

pub unsafe fn try_sample_weigh(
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
) -> Option<CudaError> {
    routed(|| {
        if vocab <= 0 || rows <= 0 || cap <= 0 || cap > 1024 {
            return 1;
        }
        let Some(ostride) = units(out_stride, 4) else { return 1 };
        if !aligned(out, 4) {
            return 1;
        }
        let (vocab, rows, cap) = (vocab as u32, rows as u32, cap as u32);
        let nchunks = vocab.div_ceil(1024);
        // Empty penalty lists never read the token and value arrays.
        let pen_tok: *const c_void = if pen_tok.is_null() { pen_off.cast() } else { pen_tok.cast() };
        let pen_val: *const c_void = if pen_val.is_null() { pen_off.cast() } else { pen_val.cast() };
        let (w, cmax, csum) = (w.cast_const().cast(), cmax.cast_const().cast(), csum.cast_const().cast());
        let status = launch(
            KernelKey::base("mks_prep"),
            stream,
            [nchunks, rows, 1],
            &[
                ("logits", logits),
                ("row_idx", row_idx.cast()),
                ("pen_off", pen_off.cast()),
                ("pen_tok", pen_tok),
                ("pen_val", pen_val),
                ("w", w),
                ("cmax", cmax),
            ],
            |a| {
                a.u32("vocab", vocab)
                    .u32("nchunks", nchunks)
                    .u64("lstride", logits_stride as u64)
                    .u64("wstride", w_stride as u64)
            },
        );
        if status != 0 {
            return status;
        }
        let status = launch(
            KernelKey::base("mks_exp"),
            stream,
            [nchunks, rows, 1],
            &[("w", w), ("cmax", cmax), ("temps", temps.cast()), ("csum", csum)],
            |a| a.u32("vocab", vocab).u32("nchunks", nchunks).u64("wstride", w_stride as u64),
        );
        if status != 0 {
            return status;
        }
        launch(
            KernelKey::base("mks_select"),
            stream,
            [rows, 1, 1],
            &[("wb", w), ("cmax", cmax), ("csum", csum), ("out", out.cast_const())],
            |a| {
                a.u32("vocab", vocab)
                    .u32("nchunks", nchunks)
                    .u32("cap", cap)
                    .u64("wstride", w_stride as u64)
                    .u64("ostride", ostride)
            },
        )
    })
}

/// gated_delta_net with a state cache (llama.cpp's gated_delta_net_cuda in state-cache
/// mode): sequence `i` resumes from cache row `state_read_rows[i]` and writes its
/// state(s) to the rows `state_write_rows` names, `state_row_stride` floats apart; `dst`
/// keeps only the outputs.
pub unsafe fn try_gated_delta_net_state_cache(
    q: *const c_void,
    k: *const c_void,
    v: *const c_void,
    g: *const c_void,
    b: *const c_void,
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
) -> Option<CudaError> {
    routed(|| {
        let Some([sv, h, n_tokens, n_seqs, gate_g, q_heads, k_heads]) =
            dims([sv, h, n_tokens, n_seqs, gate_g, q_heads, k_heads])
        else {
            return 1;
        };
        // The state-cache scan is llama.cpp's kernel: S_v 32/64/128, q and k sharing
        // their heads and strides, a scalar or a per-row gate.
        let plane = u64::from(sv) * u64::from(sv) * u64::from(h);
        if !matches!(sv, 32 | 64 | 128)
            || state_read_rows.is_null()
            || state_write_rows.is_null()
            || state_row_stride < 0
            || (state_row_stride as u64) < plane
            || q_heads != k_heads
            || (q_h_elems, q_t_elems, q_s_elems) != (k_h_elems, k_t_elems, k_s_elems)
            || (gate_g != 1 && gate_g != sv)
            || h == 0
            || n_tokens == 0
            || n_seqs == 0
            || q_heads == 0
        {
            return 1;
        }
        // Element offsets the kernel forms in u32.
        let span = |s: usize, hh: usize, t: usize, heads: u32| {
            (u64::from(n_seqs) - 1) * s as u64
                + (u64::from(heads) - 1) * hh as u64
                + (u64::from(n_tokens) - 1) * t as u64
                + u64::from(sv)
        };
        let flat = u64::from(n_seqs) * u64::from(n_tokens) * u64::from(h) * u64::from(sv);
        if span(q_s_elems, q_h_elems, q_t_elems, q_heads) > u64::from(u32::MAX)
            || span(v_s_elems, v_h_elems, v_t_elems, h) > u64::from(u32::MAX)
            || flat > u64::from(u32::MAX)
        {
            return 1;
        }
        let ck = u32::from(state_checkpoints != 0);
        // The vec4 kernel reads q, k, the vector gate and the cache as 16-byte vec4s.
        let vec4 = sv == 128
            && aligned(q, 16)
            && aligned(k, 16)
            && aligned(state_cache, 16)
            && q_h_elems % 4 == 0
            && q_t_elems % 4 == 0
            && q_s_elems % 4 == 0
            && state_row_stride % 4 == 0
            && (gate_g == 1 || aligned(g, 16));
        launch(
            gdn_key(sv, gate_g, ck, vec4),
            stream,
            [sv / 4, h, n_seqs],
            // Both kernels' names: each module binds the ones it declares.
            &[
                ("q", q),
                ("q4", q),
                ("k", k),
                ("k4", k),
                ("v", v),
                ("g", g),
                ("g4", g),
                ("beta", b),
                ("dst", dst.cast_const()),
                ("cache", state_cache.cast_const()),
                ("cache4", state_cache.cast_const()),
                ("read_rows", state_read_rows),
                ("write_rows", state_write_rows),
            ],
            |a| {
                a.u32("sv", sv)
                    .u32("h", h)
                    .u32("n_tokens", n_tokens)
                    .u32("n_seqs", n_seqs)
                    .u32("q_heads", q_heads)
                    .u32("q_h", q_h_elems as u32)
                    .u32("q_t", q_t_elems as u32)
                    .u32("q_s", q_s_elems as u32)
                    .u32("v_h", v_h_elems as u32)
                    .u32("v_t", v_t_elems as u32)
                    .u32("v_s", v_s_elems as u32)
                    .f32("scale", 1.0 / (sv as f32).sqrt())
                    .u64("row_stride", state_row_stride as u64)
            },
        )
    })
}

/// ggml's iq3s_grid (ggml-common.h, MIT, the ggml authors): 512 packed groups of four
/// 3-bit magnitudes.
pub const IQ3S_GRID: [u32; 512] = [
    0x01010101, 0x01010103, 0x01010105, 0x0101010b, 0x0101010f, 0x01010301, 0x01010303, 0x01010305,
    0x01010309, 0x0101030d, 0x01010501, 0x01010503, 0x0101050b, 0x01010707, 0x01010901, 0x01010905,
    0x0101090b, 0x0101090f, 0x01010b03, 0x01010b07, 0x01010d01, 0x01010d05, 0x01010f03, 0x01010f09,
    0x01010f0f, 0x01030101, 0x01030103, 0x01030105, 0x01030109, 0x01030301, 0x01030303, 0x0103030b,
    0x01030501, 0x01030507, 0x0103050f, 0x01030703, 0x0103070b, 0x01030909, 0x01030d03, 0x01030d0b,
    0x01030f05, 0x01050101, 0x01050103, 0x0105010b, 0x0105010f, 0x01050301, 0x01050307, 0x0105030d,
    0x01050503, 0x0105050b, 0x01050701, 0x01050709, 0x01050905, 0x0105090b, 0x0105090f, 0x01050b03,
    0x01050b07, 0x01050f01, 0x01050f07, 0x01070107, 0x01070303, 0x0107030b, 0x01070501, 0x01070505,
    0x01070703, 0x01070707, 0x0107070d, 0x01070909, 0x01070b01, 0x01070b05, 0x01070d0f, 0x01070f03,
    0x01070f0b, 0x01090101, 0x01090307, 0x0109030f, 0x01090503, 0x01090509, 0x01090705, 0x01090901,
    0x01090907, 0x01090b03, 0x01090f01, 0x010b0105, 0x010b0109, 0x010b0501, 0x010b0505, 0x010b050d,
    0x010b0707, 0x010b0903, 0x010b090b, 0x010b090f, 0x010b0d0d, 0x010b0f07, 0x010d010d, 0x010d0303,
    0x010d0307, 0x010d0703, 0x010d0b05, 0x010d0f03, 0x010f0101, 0x010f0105, 0x010f0109, 0x010f0501,
    0x010f0505, 0x010f050d, 0x010f0707, 0x010f0b01, 0x010f0b09, 0x03010101, 0x03010103, 0x03010105,
    0x03010109, 0x03010301, 0x03010303, 0x03010307, 0x0301030b, 0x0301030f, 0x03010501, 0x03010505,
    0x03010703, 0x03010709, 0x0301070d, 0x03010b09, 0x03010b0d, 0x03010d03, 0x03010f05, 0x03030101,
    0x03030103, 0x03030107, 0x0303010d, 0x03030301, 0x03030309, 0x03030503, 0x03030701, 0x03030707,
    0x03030903, 0x03030b01, 0x03030b05, 0x03030f01, 0x03030f0d, 0x03050101, 0x03050305, 0x0305030b,
    0x0305030f, 0x03050501, 0x03050509, 0x03050705, 0x03050901, 0x03050907, 0x03050b0b, 0x03050d01,
    0x03050f05, 0x03070103, 0x03070109, 0x0307010f, 0x03070301, 0x03070307, 0x03070503, 0x0307050f,
    0x03070701, 0x03070709, 0x03070903, 0x03070d05, 0x03070f01, 0x03090107, 0x0309010b, 0x03090305,
    0x03090309, 0x03090703, 0x03090707, 0x03090905, 0x0309090d, 0x03090b01, 0x03090b09, 0x030b0103,
    0x030b0301, 0x030b0307, 0x030b0503, 0x030b0701, 0x030b0705, 0x030b0b03, 0x030d0501, 0x030d0509,
    0x030d050f, 0x030d0909, 0x030d090d, 0x030f0103, 0x030f0107, 0x030f0301, 0x030f0305, 0x030f0503,
    0x030f070b, 0x030f0903, 0x030f0d05, 0x030f0f01, 0x05010101, 0x05010103, 0x05010107, 0x0501010b,
    0x0501010f, 0x05010301, 0x05010305, 0x05010309, 0x0501030d, 0x05010503, 0x05010507, 0x0501050f,
    0x05010701, 0x05010705, 0x05010903, 0x05010907, 0x0501090b, 0x05010b01, 0x05010b05, 0x05010d0f,
    0x05010f01, 0x05010f07, 0x05010f0b, 0x05030101, 0x05030105, 0x05030301, 0x05030307, 0x0503030f,
    0x05030505, 0x0503050b, 0x05030703, 0x05030709, 0x05030905, 0x05030b03, 0x05050103, 0x05050109,
    0x0505010f, 0x05050503, 0x05050507, 0x05050701, 0x0505070f, 0x05050903, 0x05050b07, 0x05050b0f,
    0x05050f03, 0x05050f09, 0x05070101, 0x05070105, 0x0507010b, 0x05070303, 0x05070505, 0x05070509,
    0x05070703, 0x05070707, 0x05070905, 0x05070b01, 0x05070d0d, 0x05090103, 0x0509010f, 0x05090501,
    0x05090507, 0x05090705, 0x0509070b, 0x05090903, 0x05090f05, 0x05090f0b, 0x050b0109, 0x050b0303,
    0x050b0505, 0x050b070f, 0x050b0901, 0x050b0b07, 0x050b0f01, 0x050d0101, 0x050d0105, 0x050d010f,
    0x050d0503, 0x050d0b0b, 0x050d0d03, 0x050f010b, 0x050f0303, 0x050f050d, 0x050f0701, 0x050f0907,
    0x050f0b01, 0x07010105, 0x07010303, 0x07010307, 0x0701030b, 0x0701030f, 0x07010505, 0x07010703,
    0x07010707, 0x0701070b, 0x07010905, 0x07010909, 0x0701090f, 0x07010b03, 0x07010d07, 0x07010f03,
    0x07030103, 0x07030107, 0x0703010b, 0x07030309, 0x07030503, 0x07030507, 0x07030901, 0x07030d01,
    0x07030f05, 0x07030f0d, 0x07050101, 0x07050305, 0x07050501, 0x07050705, 0x07050709, 0x07050b01,
    0x07070103, 0x07070301, 0x07070309, 0x07070503, 0x07070507, 0x0707050f, 0x07070701, 0x07070903,
    0x07070907, 0x0707090f, 0x07070b0b, 0x07070f07, 0x07090107, 0x07090303, 0x0709030d, 0x07090505,
    0x07090703, 0x07090b05, 0x07090d01, 0x07090d09, 0x070b0103, 0x070b0301, 0x070b0305, 0x070b050b,
    0x070b0705, 0x070b0909, 0x070b0b0d, 0x070b0f07, 0x070d030d, 0x070d0903, 0x070f0103, 0x070f0107,
    0x070f0501, 0x070f0505, 0x070f070b, 0x09010101, 0x09010109, 0x09010305, 0x09010501, 0x09010509,
    0x0901050f, 0x09010705, 0x09010903, 0x09010b01, 0x09010f01, 0x09030105, 0x0903010f, 0x09030303,
    0x09030307, 0x09030505, 0x09030701, 0x0903070b, 0x09030907, 0x09030b03, 0x09030b0b, 0x09050103,
    0x09050107, 0x09050301, 0x0905030b, 0x09050503, 0x09050707, 0x09050901, 0x09050b0f, 0x09050d05,
    0x09050f01, 0x09070109, 0x09070303, 0x09070307, 0x09070501, 0x09070505, 0x09070703, 0x0907070b,
    0x09090101, 0x09090105, 0x09090509, 0x0909070f, 0x09090901, 0x09090f03, 0x090b010b, 0x090b010f,
    0x090b0503, 0x090b0d05, 0x090d0307, 0x090d0709, 0x090d0d01, 0x090f0301, 0x090f030b, 0x090f0701,
    0x090f0907, 0x090f0b03, 0x0b010105, 0x0b010301, 0x0b010309, 0x0b010505, 0x0b010901, 0x0b010909,
    0x0b01090f, 0x0b010b05, 0x0b010d0d, 0x0b010f09, 0x0b030103, 0x0b030107, 0x0b03010b, 0x0b030305,
    0x0b030503, 0x0b030705, 0x0b030f05, 0x0b050101, 0x0b050303, 0x0b050507, 0x0b050701, 0x0b05070d,
    0x0b050b07, 0x0b070105, 0x0b07010f, 0x0b070301, 0x0b07050f, 0x0b070909, 0x0b070b03, 0x0b070d0b,
    0x0b070f07, 0x0b090103, 0x0b090109, 0x0b090501, 0x0b090705, 0x0b09090d, 0x0b0b0305, 0x0b0b050d,
    0x0b0b0b03, 0x0b0b0b07, 0x0b0d0905, 0x0b0f0105, 0x0b0f0109, 0x0b0f0505, 0x0d010303, 0x0d010307,
    0x0d01030b, 0x0d010703, 0x0d010707, 0x0d010d01, 0x0d030101, 0x0d030501, 0x0d03050f, 0x0d030d09,
    0x0d050305, 0x0d050709, 0x0d050905, 0x0d050b0b, 0x0d050d05, 0x0d050f01, 0x0d070101, 0x0d070309,
    0x0d070503, 0x0d070901, 0x0d09050b, 0x0d090907, 0x0d090d05, 0x0d0b0101, 0x0d0b0107, 0x0d0b0709,
    0x0d0b0d01, 0x0d0d010b, 0x0d0d0901, 0x0d0f0303, 0x0d0f0307, 0x0f010101, 0x0f010109, 0x0f01010f,
    0x0f010501, 0x0f010505, 0x0f01070d, 0x0f010901, 0x0f010b09, 0x0f010d05, 0x0f030105, 0x0f030303,
    0x0f030509, 0x0f030907, 0x0f03090b, 0x0f050103, 0x0f050109, 0x0f050301, 0x0f05030d, 0x0f050503,
    0x0f050701, 0x0f050b03, 0x0f070105, 0x0f070705, 0x0f07070b, 0x0f070b07, 0x0f090103, 0x0f09010b,
    0x0f090307, 0x0f090501, 0x0f090b01, 0x0f0b0505, 0x0f0b0905, 0x0f0d0105, 0x0f0d0703, 0x0f0f0101,
];
