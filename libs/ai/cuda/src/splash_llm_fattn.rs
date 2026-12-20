//! LLM FlashAttention-2 (Slice 5d1) compiled from Splash into the device's primary
//! context: `fattn_vec` (one query token, split over the KV cache and combined) and
//! `fattn_mma` (tensor-core tiles of 64 query columns with the stream-K split and its
//! fixup). Both documents are PTX-only, so they live beside the CUDA host
//! (`kernels/splash/`), outside the multi-target Vulkan kernel corpus.
//!
//! The entry points take the `llm_ops::fattn_*` arguments and keep the validation of the
//! CUDA launchers they replaced (1 = invalid value, 900 = a module missing during graph
//! capture, 999 = anything else). The output is `[n_q, H, D]` f32, token outer: like
//! those launchers they ignore `d_nb1`/`d_nb2`.
use crate::llm_ops::{CudaError, Stream};
use crate::ptx_driver::{current_device_ordinal, stream_is_capturing, PtxArgs, PtxDevice, PtxModule};
use crate::ptx_library::Library;
use crate::splash_diff_mma::{fp8_fa2_enabled, preload_fp8_prefill, Fp8Fa2};
use crate::splash_llm::KernelKey;
use makepad_script::shader_ir_compute::CompiledKernel;
use std::cell::RefCell;
use std::collections::{hash_map::Entry, HashMap};
use std::ffi::c_void;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

pub const FATTN_SPLASH_SOURCES: &[(&str, &str)] = &[
    ("kernels/splash/llm_fattn_fp8.splash", include_str!("../kernels/splash/llm_fattn_fp8.splash")),
    ("kernels/splash/llm_fattn_vec.splash", include_str!("../kernels/splash/llm_fattn_vec.splash")),
    ("kernels/splash/llm_fattn_mma.splash", include_str!("../kernels/splash/llm_fattn_mma.splash")),
];

// ---- host formulas -----------------------------------------------------------------

/// The KV cache is padded to this many rows: both kernels read whole blocks of it, so a
/// context length that is no multiple is refused.
pub const KV_PAD: i32 = 256;

/// Scratch bytes for the stream-K fixup: per block 64
/// columns of (max, rowsum) twice and D/2 float2 partials, D = 256 bounding D = 128, for
/// up to 8 blocks per SM.
#[inline]
pub const fn fattn_mma_fixup_bytes(nsm: i32) -> usize {
    if nsm <= 0 {
        0
    } else {
        (nsm as usize) * 8 * 64 * 130 * 8
    }
}

/// Scratch bytes for the split partials and their (max, sum) pairs: the larger of the
/// D = 128 and D = 256 bounds.
#[inline]
pub const fn fattn_vec_tmp_bytes(n_q: i32, h: i32, kc: i32) -> usize {
    if n_q <= 0 || h <= 0 || kc <= 0 {
        return 0;
    }
    let kc = kc as usize;
    let b128 = kc.div_ceil(128) * (128 * 4 + 8);
    let b256 = kc.div_ceil(256) * (256 * 4 + 8);
    (if b128 > b256 { b128 } else { b256 }) * (n_q as usize) * (h as usize)
}

// ---- module cache ------------------------------------------------------------------

struct Loaded {
    module: Arc<PtxModule>,
    /// Resident blocks per SM at the module's own shared allocation (at least 1).
    occupancy: u32,
}

struct DeviceCache {
    device: Arc<PtxDevice>,
    modules: HashMap<KernelKey, Arc<Loaded>>,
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

/// Splash to PTX on this thread's compiler.
fn compile_ptx(device: &PtxDevice, key: KernelKey) -> Result<CompiledKernel, String> {
    COMPILER.with(|compiler| {
        let mut slot = compiler.borrow_mut();
        if slot.is_none() {
            *slot = Some(Library::new(FATTN_SPLASH_SOURCES)?);
        }
        slot.as_mut().unwrap().compile_constants(key.name, device.arch, key.constants())
    })
}

/// The driver's PTX JIT and the module's occupancy (any thread).
fn load(device: &PtxDevice, key: KernelKey, compiled: &CompiledKernel) -> Result<Arc<Loaded>, String> {
    let module = device.load_ptx(key.name, compiled)?;
    let occupancy = module.max_active_blocks_per_sm(0)?.max(1);
    Ok(Arc::new(Loaded { module: Arc::new(module), occupancy }))
}

fn compile(device: &PtxDevice, key: KernelKey) -> Result<Arc<Loaded>, String> {
    load(device, key, &compile_ptx(device, key)?)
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
        let (code, e) = match self {
            LaunchErr::CaptureUnsupported(e) => (900, e),
            LaunchErr::Other(e) => (999, e),
        };
        eprintln!("Splash CUDA {what}: {e}");
        code
    }
}

fn get_module(ordinal: i32, key: KernelKey, stream: Stream) -> Result<Arc<Loaded>, LaunchErr> {
    if let Some(loaded) = cache().get(&ordinal).and_then(|d| d.modules.get(&key)).cloned() {
        return Ok(loaded);
    }
    if stream_is_capturing(stream)? {
        return Err(LaunchErr::CaptureUnsupported(format!(
            "{key:?}: missing PTX module during graph capture on device {ordinal}; preload it first"
        )));
    }
    let device = ensure_device(&mut cache(), ordinal)?.device.clone();
    let loaded = compile(&device, key)?;
    Ok(cache().get_mut(&ordinal).unwrap().modules.entry(key).or_insert(loaded).clone())
}

/// Compiles and loads `keys` that are not cached yet (outside any capture).
fn preload_keys(ordinal: i32, keys: impl IntoIterator<Item = KernelKey>) -> Result<(), String> {
    let (device, missing) = {
        let mut caches = cache();
        let entry = ensure_device(&mut caches, ordinal)?;
        let missing: Vec<_> = keys.into_iter().filter(|k| !entry.modules.contains_key(k)).collect();
        (entry.device.clone(), missing)
    };
    // Splash lowering runs on this thread's compiler; the driver's PTX JIT, the bulk of
    // a cold preload, runs on up to PRELOAD_THREADS scoped threads.
    let compiled = missing.iter().map(|&key| Ok((key, compile_ptx(&device, key)?))).collect::<Result<Vec<_>, String>>()?;
    if compiled.is_empty() {
        return Ok(());
    }
    let per_thread = compiled.len().div_ceil(compiled.len().min(PRELOAD_THREADS));
    let device = &device;
    let loaded = std::thread::scope(|scope| {
        let jobs: Vec<_> = compiled
            .chunks(per_thread)
            .map(|chunk| {
                scope.spawn(move || {
                    chunk.iter().map(|(key, ptx)| Ok((*key, load(device, *key, ptx)?))).collect::<Result<Vec<_>, String>>()
                })
            })
            .collect();
        jobs.into_iter()
            .map(|job| job.join().unwrap_or_else(|_| Err("fattn preload: a load thread panicked".to_string())))
            .collect::<Result<Vec<_>, String>>()
    })?;
    let mut caches = cache();
    let entry = caches.get_mut(&ordinal).unwrap();
    for (key, module) in loaded.into_iter().flatten() {
        entry.modules.entry(key).or_insert(module);
    }
    Ok(())
}

/// Most driver JIT threads a preload runs at once.
const PRELOAD_THREADS: usize = 6;

// ---- specializations ---------------------------------------------------------------

/// The query-column split of a 64-column tile per GQA ratio (llama.cpp switch_ncols2):
/// `ncols1` tokens times `64 / ncols1` heads sharing one KV head.
const MMA_NCOLS1: [u32; 3] = [8, 16, 32];

fn mma_key(d: u32, ncols1: u32, kv_q8: u32) -> KernelKey {
    let name = if d == 128 { "fattn_mma_d128" } else { "fattn_mma_d256" };
    KernelKey::new(name, &[("ncols1", ncols1), ("ncols2", 64 / ncols1), ("kv_q8", kv_q8)])
}

fn fixup_key(d: u32, ncols1: u32) -> KernelKey {
    let name = if d == 128 { "fattn_mma_fixup_d128" } else { "fattn_mma_fixup_d256" };
    KernelKey::new(name, &[("ncols1", ncols1), ("ncols2", 64 / ncols1)])
}

fn vec_key(d: u32, kv_q8: u32) -> KernelKey {
    let name = if d == 128 { "fattn_vec_d128" } else { "fattn_vec_d256" };
    KernelKey::new(name, &[("kv_q8", kv_q8)])
}

fn fp8_key(d: u32) -> KernelKey {
    KernelKey::new("fattn_fp8", &[("fixed_d", d)])
}

fn combine_key(d: u32) -> KernelKey {
    KernelKey::base(if d == 128 { "fattn_vec_combine_d128" } else { "fattn_vec_combine_d256" })
}

/// Every specialization the entry points launch: 12 MMA tiles, 6 fixups, 4 vec kernels
/// and 2 combines, plus scaled FP8 decode/prefill.
pub fn fattn_specs() -> Vec<KernelKey> {
    let mut specs = vec![fp8_key(0)];
    for d in [128, 256] {
        for ncols1 in MMA_NCOLS1 {
            specs.extend([mma_key(d, ncols1, 0), mma_key(d, ncols1, 1), fixup_key(d, ncols1)]);
        }
        specs.extend([vec_key(d, 0), vec_key(d, 1), combine_key(d), fp8_key(d)]);
    }
    specs
}

/// Compiles and loads every FlashAttention specialization on `device_ordinal`, so a CUDA
/// graph capture of prefill or decode never compiles (a miss there answers 900).
pub fn preload_llm_fattn_kernels(device_ordinal: i32) -> Result<(), String> {
    if fp8_fa2_enabled() {
        preload_fp8_prefill(device_ordinal)?;
    }
    preload_keys(device_ordinal, fattn_specs())
}

/// Preloads only what one model's attention launches: head size `d` (128 or 256), GQA
/// ratio `gqa` (H / Hkv) and the KV cache type. Its MMA tile, fixup and the f16 tile
/// the q8_0 split reads its occupancy from, plus the vec kernel and its combine.
pub fn preload_llm_fattn_shape(device_ordinal: i32, d: u32, gqa: u32, kv_q8: bool) -> Result<(), String> {
    if d != 128 && d != 256 {
        return Err(format!("fattn preload: no kernels for head size {d}"));
    }
    let q8 = u32::from(kv_q8);
    let mut keys = vec![vec_key(d, q8), combine_key(d)];
    if let Some(ncols1) = mma_ncols1(gqa) {
        keys.extend([mma_key(d, ncols1, q8), mma_key(d, ncols1, 0), fixup_key(d, ncols1)]);
    }
    preload_keys(device_ordinal, keys)
}

/// `ncols1` of the MMA tile for GQA ratio `gqa`; None for an odd ratio (unserved).
fn mma_ncols1(gqa: u32) -> Option<u32> {
    match gqa {
        g if g % 8 == 0 => Some(8),
        g if g % 4 == 0 => Some(16),
        g if g % 2 == 0 => Some(32),
        _ => None,
    }
}

// ---- launches ----------------------------------------------------------------------

/// Launches `key` on `grid` with `buffers` (all non-null) and the scalar arguments `set`
/// adds. 0, or 1 for a grid the launch cannot take, else 900/999.
fn launch(
    loaded: &Loaded,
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
    let module = &loaded.module;
    let mut args = module.args();
    for &(name, ptr) in buffers {
        args = args.buffer(name, ptr as usize as u64);
    }
    let args = set(args);
    match unsafe { module.launch(&args, grid, stream) } {
        Ok(()) => 0,
        Err(e) => LaunchErr::Other(e).status(key.name),
    }
}

/// The module for `key` on the current device, or the launch status that reports why not.
fn module(key: KernelKey, stream: Stream) -> Result<Arc<Loaded>, CudaError> {
    let ordinal = current_device_ordinal().map_err(|e| LaunchErr::Other(e).status(key.name))?;
    get_module(ordinal, key, stream).map_err(|e| e.status(key.name))
}

fn aligned(ptr: *const c_void, to: usize) -> bool {
    ptr as usize % to == 0
}

/// KV rows a tile loads per softmax step (llama.cpp's Ampere+ nbatch_fa at 64 columns).
const fn mma_nbatch_fa(d: u32) -> u32 {
    if d == 128 {
        64
    } else {
        32
    }
}

/// `llm_ops::fattn_mma`: the 64-column tensor-core tiles, split over the SMs stream-K
/// style with a fixup pass, exactly when llama.cpp's launcher splits.
#[allow(clippy::too_many_arguments)]
pub unsafe fn try_fattn_mma(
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
    _d_nb1: usize,
    _d_nb2: usize,
    nsm: i32,
    cc: i32,
    kv_q8: i32,
    tmp_fixup: *mut f32,
    stream: Stream,
) -> CudaError {
    if (d != 128 && d != 256)
        || dv != d
        || n_q <= 0
        || kc <= 0
        || kc % KV_PAD != 0
        || h <= 0
        || hkv <= 0
        || h % hkv != 0
        || q.is_null()
        || k.is_null()
        || v.is_null()
        || mask.is_null()
        || dst.is_null()
    {
        return 1;
    }
    if kv_q8 != 0 {
        let granule = if d == 256 { 16 } else { 8 };
        if [k_nb1, k_nb2, v_nb1, v_nb2].iter().any(|nb| nb % granule != 0)
            || !aligned(k, granule)
            || !aligned(v, granule)
        {
            return 1;
        }
    } else if [k_nb1, k_nb2, v_nb1, v_nb2].iter().any(|nb| nb % 16 != 0) || !aligned(k, 16) || !aligned(v, 16) {
        // f16 rows land in shared memory as 16-byte cp.async chunks (as in llama.cpp's kernel).
        return 1;
    }
    if m_nb1 % 16 != 0 || !aligned(mask, 16) || q_nb1 % 8 != 0 || q_nb2 % 8 != 0 || !aligned(q, 8) || !aligned(dst, 8) {
        return 1;
    }
    let gqa = (h / hkv) as u32;
    let Some(ncols1) = mma_ncols1(gqa) else {
        return 1;
    };
    let ncols2 = 64 / ncols1;
    let (d, n_q, kc, h, hkv) = (d as u32, n_q as u32, kc as u32, h as u32, hkv as u32);
    let nbatch_fa = mma_nbatch_fa(d);
    let key = mma_key(d, ncols1, u32::from(kv_q8 != 0));
    let loaded = match module(key, stream) {
        Ok(m) => m,
        Err(status) => return status,
    };
    // The split over SMs comes from the f16 kernel for q8_0 K/V too: the two
    // caches then reduce in the same order.
    let occupancy = if kv_q8 != 0 {
        match module(mma_key(d, ncols1, 0), stream) {
            Ok(m) => m.occupancy,
            Err(status) => return status,
        }
    } else {
        loaded.occupancy
    };
    let iter_k = kc.div_ceil(nbatch_fa);
    let iter_j = n_q.div_ceil(ncols1);
    let iter_z = gqa / ncols2;
    let ntiles_dst = u64::from(iter_j) * u64::from(iter_z) * u64::from(hkv);
    let work = ntiles_dst * u64::from(iter_k);
    if work > u64::from(u32::MAX) {
        return 1;
    }
    let max_blocks = u64::from(occupancy) * u64::from(nsm.max(1) as u32);
    let nwaves = ntiles_dst.div_ceil(max_blocks);
    let efficiency = 100 * ntiles_dst / (max_blocks * nwaves);
    // The fixup's partials are written as float4 (cudaMalloc'd scratch always is).
    let use_stream_k =
        (cc >= 890 || efficiency < 75) && !tmp_fixup.is_null() && aligned(tmp_fixup.cast_const().cast(), 16) && nsm > 0;
    let nblocks = if use_stream_k { work.min(max_blocks) } else { ntiles_dst } as u32;
    let fixup: *const c_void = if use_stream_k { tmp_fixup.cast_const().cast() } else { dst.cast_const() };
    let status = launch(
        &loaded,
        key,
        stream,
        [nblocks, 1, 1],
        &[("q", q), ("k", k), ("v", v), ("mask", mask), ("dst", dst.cast_const()), ("fixup", fixup), ("fixup4", fixup)],
        |a| {
            a.u32("n_q", n_q)
                .u32("heads", h)
                .u32("gqa", gqa)
                .u32("kc", kc)
                .u32("iter_k", iter_k)
                .u32("iter_j", iter_j)
                .u32("iter_z", iter_z)
                .u32("work", work as u32)
                .u32("nblocks", nblocks)
                .f32("scale", scale)
                .u64("q1", (q_nb1 / 8) as u64)
                .u64("q2", (q_nb2 / 8) as u64)
                .u64("k1", (k_nb1 / 4) as u64)
                .u64("k2", (k_nb2 / 4) as u64)
                .u64("v1", (v_nb1 / 4) as u64)
                .u64("v2", (v_nb2 / 4) as u64)
                .u64("m1", (m_nb1 / 4) as u64)
        },
    );
    if status != 0 || !use_stream_k || ntiles_dst % u64::from(nblocks) == 0 {
        return status;
    }
    let fkey = fixup_key(d, ncols1);
    let floaded = match module(fkey, stream) {
        Ok(m) => m,
        Err(status) => return status,
    };
    // One block row per output tile, `gy` blocks striding over its live columns: about
    // six blocks per SM in all.
    let active_cols = ncols1.min(n_q) * ncols2;
    let target = (u64::from(nsm.max(1) as u32) * 6).max(64);
    let gy = target.div_ceil(ntiles_dst).clamp(1, u64::from(active_cols)) as u32;
    launch(
        &floaded,
        fkey,
        stream,
        [ntiles_dst as u32, gy, 1],
        &[("dst", dst.cast_const()), ("fixup", tmp_fixup.cast_const().cast())],
        |a| {
            a.u32("n_q", n_q)
                .u32("heads", h)
                .u32("gqa", gqa)
                .u32("iter_k", iter_k)
                .u32("iter_j", iter_j)
                .u32("iter_z", iter_z)
                .u32("work", work as u32)
                .u32("nblocks", nblocks)
                .u32("active_cols", active_cols)
                .u32("gy", gy)
        },
    )
}

/// `llm_ops::fattn_vec`: one query token, the KV cache split over `parallel_blocks`
/// blocks per head (llama.cpp's occupancy search) and combined.
#[allow(clippy::too_many_arguments)]
pub unsafe fn try_fattn_vec(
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
    _d_nb1: usize,
    _d_nb2: usize,
    nsm: i32,
    kv_q8: i32,
    tmp: *mut f32,
    stream: Stream,
) -> CudaError {
    let _ = (q_nb1, m_nb1);
    if (d != 128 && d != 256)
        || dv != d
        || n_q != 1
        || kc <= 0
        || kc % KV_PAD != 0
        || h <= 0
        || hkv <= 0
        || h % hkv != 0
        || q.is_null()
        || k.is_null()
        || v.is_null()
        || mask.is_null()
        || dst.is_null()
        || tmp.is_null()
    {
        return 1;
    }
    // f16 rows read as 16-byte vectors; q8_0 rows as u16.
    let unit = if kv_q8 != 0 { 2 } else { 16 };
    if [k_nb1, k_nb2, v_nb1, v_nb2].iter().any(|nb| nb % unit != 0)
        || !aligned(k, unit)
        || !aligned(v, unit)
        || q_nb2 % 8 != 0
        || !aligned(q, 8)
        || !aligned(mask, 2)
        || !aligned(dst, 4)
        || !aligned(tmp.cast_const().cast(), 8)
    {
        return 1;
    }
    let (d, kc, h, hkv) = (d as u32, kc as u32, h as u32, hkv as u32);
    let key = vec_key(d, u32::from(kv_q8 != 0));
    let loaded = match module(key, stream) {
        Ok(m) => m,
        Err(status) => return status,
    };
    let occupancy = if kv_q8 != 0 {
        match module(vec_key(d, 0), stream) {
            Ok(m) => m.occupancy,
            Err(status) => return status,
        }
    } else {
        loaded.occupancy
    };
    // As llama.cpp's launcher: the fewest waves at >= 95% efficiency.
    let ntiles_dst = h;
    let ntiles_kv = kc.div_ceil(d);
    let mut parallel_blocks = occupancy.min(ntiles_kv);
    let blocks_per_wave = (nsm.max(1) as u32) * occupancy;
    let (mut nwaves_best, mut efficiency_best) = (0, 0);
    for pb in parallel_blocks..=ntiles_kv {
        let total = ntiles_dst * pb;
        let nwaves = total.div_ceil(blocks_per_wave);
        let efficiency = 100 * total / (nwaves * blocks_per_wave);
        if efficiency_best >= 95 && nwaves > nwaves_best {
            break;
        }
        if efficiency > efficiency_best {
            nwaves_best = nwaves;
            efficiency_best = efficiency;
            parallel_blocks = pb;
        }
    }
    let split = parallel_blocks > 1;
    let out: *const c_void = if split { tmp.cast_const().cast() } else { dst.cast_const() };
    let (k1, k2, v1, v2) = if kv_q8 != 0 {
        (k_nb1 / 2, k_nb2 / 2, v_nb1 / 2, v_nb2 / 2)
    } else {
        (k_nb1 / 16, k_nb2 / 16, v_nb1 / 16, v_nb2 / 16)
    };
    let status = launch(
        &loaded,
        key,
        stream,
        [parallel_blocks, h, 1],
        &[("q", q), ("k", k), ("k16", k), ("v", v), ("v16", v), ("mask", mask), ("dst", out)],
        |a| {
            a.u32("kc", kc)
                .u32("gqa", h / hkv)
                .u32("heads", h)
                .u32("blocks", parallel_blocks)
                .u32("split", u32::from(split))
                .f32("scale", scale)
                .u64("q2", (q_nb2 / 8) as u64)
                .u64("k1", k1 as u64)
                .u64("k2", k2 as u64)
                .u64("v1", v1 as u64)
                .u64("v2", v2 as u64)
        },
    );
    if status != 0 || !split {
        return status;
    }
    let ckey = combine_key(d);
    let cloaded = match module(ckey, stream) {
        Ok(m) => m,
        Err(status) => return status,
    };
    launch(
        &cloaded,
        ckey,
        stream,
        [h, 1, 1],
        &[("parts", tmp.cast_const().cast()), ("dst", dst.cast_const())],
        |a| a.u32("blocks", parallel_blocks).u32("heads", h),
    )
}

/// Scaled E4M3 attention with a byte-strided F32 query, packed KV heads,
/// and an additive F16 or F32 mask. Only single-query decode splits the
/// context, using as many partials as fit the supplied scratch.
/// With MAKEPAD_CUDA_FP8_FA2=1 on SM89+, prefill of at least one full
/// query block (D rows, D=64/128) quantizes Q and the softmax weights
/// to E4M3 for native MMA. Short prompts keep the F32 query reader.
///
/// # Safety
/// All buffers must cover the given dimensions and strides and live through
/// stream completion. Output is contiguous [query, head, Dv] F32.
pub unsafe fn try_fattn_fp8(
    q: *const c_void,
    k: *const c_void,
    v: *const c_void,
    mask: *const c_void,
    dst: *mut c_void,
    d: usize,
    dv: usize,
    kc: usize,
    n_q: usize,
    heads: usize,
    hkv: usize,
    scale: f32,
    q_nb1: usize,
    q_nb2: usize,
    k_nb1: usize,
    v_nb1: usize,
    m_nb1: usize,
    mask_f32: bool,
    tmp: *mut f32,
    tmp_bytes: usize,
    stream: Stream,
) -> CudaError {
    let mask_unit = if mask_f32 { 4 } else { 2 };
    let Some(rows) = heads.checked_mul(n_q) else { return 1 };
    if [d, dv, kc, rows, hkv].iter().any(|&v| v == 0 || v > i32::MAX as usize)
        || heads % hkv != 0 || d % 4 != 0 || dv % 4 != 0
        || [q_nb1, q_nb2, k_nb1, v_nb1].iter().any(|v| v % 4 != 0)
        || k_nb1 / hkv < d + 4 || v_nb1 / hkv < dv + 4
        || m_nb1 % mask_unit != 0 || m_nb1 / mask_unit < kc
        || [q, k, v, dst.cast_const()].iter().any(|&p| p.is_null() || !aligned(p, 4))
        || mask.is_null() || !aligned(mask, mask_unit)
    {
        return 1;
    }
    if d == dv && matches!(d, 64 | 128) && n_q >= d && heads <= 65535 && fp8_fa2_enabled() {
        let fa2 = Fp8Fa2 {
            q: q as u64, k: k as u64, v: v as u64, mask: mask as u64, out: dst as u64,
            q_stride: [(q_nb1 / 4) as u64, (q_nb2 / 4) as u64],
            kv_stride: [(k_nb1 / 4) as u64, (v_nb1 / 4) as u64],
            mask_stride: (m_nb1 / mask_unit) as u64, mask_bytes: mask_unit as u32,
            seq: n_q as u32, kc: kc as u32, heads: heads as u32, gqa: (heads / hkv) as u32,
            d: d as u32, scale, causal: false,
        };
        // SAFETY: the checks above cover the shared kernel's word strides
        // and pointers. The caller supplies the full view on this stream.
        if let Some(status) = unsafe { fa2.prefill(stream) } {
            return status;
        }
    }
    let key = fp8_key(if d == dv && matches!(d, 128 | 256) { d as u32 } else { 0 });
    let loaded = match module(key, stream) {
        Ok(m) => m,
        Err(status) => return status,
    };
    let blocks = if n_q == 1 && matches!(dv, 128 | 256) && !tmp.is_null() && aligned(tmp.cast(), 4) {
        kc.div_ceil(dv).min(tmp_bytes / (heads * (dv + 2) * 4)).max(1)
    } else {
        1
    };
    let Ok(grid) = u32::try_from(rows * blocks) else { return 1 };
    let out = if blocks > 1 { tmp.cast() } else { dst };
    let status = launch(
        &loaded, key, stream, [grid, dv.div_ceil(256) as u32, 1],
        &[("q", q), ("k", k), ("v", v), ("mask16", mask), ("mask32", mask), ("dst", out.cast_const())],
        |a| a.u32("d", d as u32).u32("dv", dv as u32)
            .u32("kc", kc as u32).u32("heads", heads as u32).u32("gqa", (heads / hkv) as u32)
            .u32("blocks", blocks as u32).f32("scale", scale)
            .u64("q1", (q_nb1 / 4) as u64).u64("q2", (q_nb2 / 4) as u64)
            .u64("k1", (k_nb1 / 4) as u64).u64("v1", (v_nb1 / 4) as u64)
            .u64("m1", (m_nb1 / mask_unit) as u64).u32("mask_f32", u32::from(mask_f32)),
    );
    if status != 0 || blocks == 1 {
        return status;
    }
    let key = combine_key(dv as u32);
    let loaded = match module(key, stream) {
        Ok(m) => m,
        Err(status) => return status,
    };
    launch(
        &loaded, key, stream, [heads as u32, 1, 1],
        &[("parts", out.cast_const()), ("dst", dst.cast_const())],
        |a| a.u32("blocks", blocks as u32).u32("heads", heads as u32),
    )
}
