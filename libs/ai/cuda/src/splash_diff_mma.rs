//! Tensor-core attention, grouped-query decode and 3x3 convolution kernels for
//! the diffusion, audio and vision models, compiled from Splash into the CUDA
//! primary context. Every function keeps the contract of the CUDA C export it
//! replaces (named the same without the `makepad_cuda_` prefix): its argument
//! checks, status codes and launch geometry. Tensor-core work needs sm_80 or
//! newer; below that the MMA functions return 801 (not supported).
use crate::ptx_driver::{current_device_ordinal, device_info, stream_is_capturing, PtxDevice, PtxModule};
use crate::ptx_library::Library;
use crate::{cudaError_t, cudaStream_t};
use std::cell::RefCell;
use std::collections::{hash_map::Entry, HashMap};
use std::sync::{Arc, Mutex, OnceLock};

pub const DIFF_MMA_SOURCES: &[(&str, &str)] = &[
    ("kernels/splash/diff_fa2.splash", include_str!("../kernels/splash/diff_fa2.splash")),
    ("kernels/splash/diff_gqa_decode.splash", include_str!("../kernels/splash/diff_gqa_decode.splash")),
    ("kernels/splash/diff_conv3x3_mma.splash", include_str!("../kernels/splash/diff_conv3x3_mma.splash")),
];

pub const FP8_FA2_SOURCES: &[(&str, &str)] = &[
    ("kernels/splash/diff_fa2_fp8.splash", include_str!("../kernels/splash/diff_fa2_fp8.splash")),
];

thread_local! {
    static COMPILER: RefCell<Option<Library>> = const { RefCell::new(None) };
    static FP8_COMPILER: RefCell<Option<Library>> = const { RefCell::new(None) };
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
        Entry::Vacant(entry) => {
            // PtxDevice refuses devices below sm_80: report them as the
            // legacy exports did, not supported.
            let device = PtxDevice::primary(ordinal).map_err(|error| match error.starts_with("unsupported PTX device") {
                true => format!("CUDA 801 {error}"),
                false => error,
            })?;
            entry.insert(Arc::new(DeviceCache { device, modules: Mutex::default() })).clone()
        }
    })
}

fn current() -> Result<Arc<DeviceCache>, String> {
    device(current_device_ordinal()?)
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
        let (library, sources) = if name.starts_with("fa2_fp8_") {
            (&FP8_COMPILER, FP8_FA2_SOURCES)
        } else {
            (&COMPILER, DIFF_MMA_SOURCES)
        };
        let compiled = library.with_borrow_mut(|compiler| {
            if compiler.is_none() {
                *compiler = Some(Library::new(sources)?);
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
            eprintln!("Splash CUDA diffusion MMA: {error}");
            error.split_once("CUDA ").and_then(|(_, s)| s.split_whitespace().next()?.parse().ok()).unwrap_or(999)
        }
    }
}

/// One launch: buffers by address, then u32, u64 and f32 uniforms.
struct Launch<'a> {
    buffers: &'a [(&'a str, u64)],
    u32s: &'a [(&'a str, u32)],
    u64s: &'a [(&'a str, u64)],
    f32s: &'a [(&'a str, f32)],
}

impl Launch<'_> {
    fn run(&self, cache: &DeviceCache, name: &'static str, constants: Constants, grid: [u32; 3], stream: cudaStream_t) -> Result<(), String> {
        let module = cache.module(name, constants, stream)?;
        let mut args = module.args();
        for &(key, address) in self.buffers { args = args.buffer(key, address) }
        for &(key, value) in self.u32s { args = args.u32(key, value) }
        for &(key, value) in self.u64s { args = args.u64(key, value) }
        for &(key, value) in self.f32s { args = args.f32(key, value) }
        unsafe { module.launch(&args, grid, stream) }
    }
}

fn aligned(addresses: &[u64], to: u64) -> bool {
    addresses.iter().all(|&a| a != 0 && a % to == 0)
}

/// 0 when the current device has tensor cores of sm_80 or newer, 801 when it
/// is older, else the CUDA status of the query.
pub fn mma_available() -> cudaError_t {
    let ordinal = match current_device_ordinal() {
        Ok(ordinal) => ordinal,
        Err(error) => return status(Err(error)),
    };
    let mut major = 0;
    let null = std::ptr::null_mut();
    match unsafe { device_info(ordinal, null as *mut u8, 0, &mut major, null as *mut i32, null as *mut usize, null as *mut i32) } {
        0 if major >= 8 => 0,
        0 => 801,
        error => error,
    }
}

// ---- E4M3 flash attention ---------------------------------------------------------

/// Opt in at startup to native FP8 prefill on the scaled E4M3 KV cache.
/// The explicit F16-to-FP8 API below is independent of this preference.
pub fn fp8_fa2_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("MAKEPAD_CUDA_FP8_FA2").as_deref() == Ok("1"))
}

const FP8_NAMES: [&str; 2] = ["fa2_fp8_d64", "fa2_fp8_d128"];
const FP8_PREFILL: Constants = &[("q_f32", 1)];

/// Preload the packer and both diffusion FA2 widths before graph capture.
pub fn preload_fp8_fa2(ordinal: i32) -> Result<(), String> {
    let cache = device(ordinal)?;
    if !cache.device.arch.supports_fp8_mma() {
        return Err("CUDA 801 (FP8 FA2 needs sm_89 or later)".into());
    }
    cache.module("fa2_fp8_pack", &[], std::ptr::null_mut())?;
    for name in FP8_NAMES {
        cache.module(name, &[], std::ptr::null_mut())?;
    }
    Ok(())
}

pub(crate) fn preload_fp8_prefill(ordinal: i32) -> Result<(), String> {
    let cache = device(ordinal)?;
    if cache.device.arch.supports_fp8_mma() {
        for name in FP8_NAMES {
            cache.module(name, FP8_PREFILL, std::ptr::null_mut())?;
        }
    }
    Ok(())
}

/// Two packed planes, each with a four-byte scale per token and KV head.
pub fn fa2_fp8_workspace_bytes(kv_len: u32, kv_heads: u32, d: u32) -> Option<usize> {
    if !(1..=i32::MAX as u32).contains(&kv_len) || !(1..=65535).contains(&kv_heads) || !matches!(d, 64 | 128) {
        return None;
    }
    (kv_len as usize).checked_mul(kv_heads as usize)?.checked_mul(2 * (d as usize + 4))
}

/// Strides in 32-bit words, except the mask stride in mask elements.
pub(crate) struct Fp8Fa2 {
    pub q: u64,
    pub k: u64,
    pub v: u64,
    pub mask: u64,
    pub out: u64,
    pub q_stride: [u64; 2],
    pub kv_stride: [u64; 2],
    pub mask_stride: u64,
    pub mask_bytes: u32,
    pub seq: u32,
    pub kc: u32,
    pub heads: u32,
    pub gqa: u32,
    pub d: u32,
    pub scale: f32,
    pub causal: bool,
}

impl Fp8Fa2 {
    fn run(&self, cache: &DeviceCache, constants: Constants, stream: cudaStream_t) -> Result<(), String> {
        let name = FP8_NAMES[usize::from(self.d == 128)];
        let mask = if self.mask == 0 { self.q } else { self.mask };
        Launch {
            buffers: &[("q16", self.q), ("q32", self.q), ("k", self.k), ("v", self.v),
                ("mask16", mask), ("mask32", mask), ("dst", self.out)],
            u32s: &[("seq", self.seq), ("kc", self.kc), ("heads", self.heads), ("gqa", self.gqa),
                ("causal", u32::from(self.causal)), ("mask_bytes", self.mask_bytes)],
            u64s: &[("q1", self.q_stride[0]), ("q2", self.q_stride[1]),
                ("k1", self.kv_stride[0]), ("v1", self.kv_stride[1]), ("m1", self.mask_stride)],
            f32s: &[("scale", self.scale)],
        }.run(cache, name, constants, [self.seq.div_ceil(self.d), self.heads, 1], stream)
    }

    /// None selects the existing cache reader on devices without FP8 MMA.
    ///
    /// # Safety
    /// Validated F32 query, packed K/V, mask and output must outlive the stream work.
    pub(crate) unsafe fn prefill(&self, stream: cudaStream_t) -> Option<cudaError_t> {
        let cache = match current() {
            Ok(cache) => cache,
            Err(error) => return Some(status(Err(error))),
        };
        cache.device.arch.supports_fp8_mma().then(|| status(self.run(&cache, FP8_PREFILL, stream)))
    }
}

/// Opt-in SM89+ FA2. Token-major F16 Q/K/V, F32 output, D=64/128. Head h
/// uses KV head h / (heads / kv_heads). The optional F32 [q_len, kv_len]
/// additive mask uses -inf to exclude keys. Causal also excludes key > query.
/// Each token/head of Q, K and V independently uses max(abs(x))/448 (one
/// for all zeros). Both E4M3 products accumulate in F32, as does softmax.
///
/// # Safety
/// All non-null pointers are 4-byte aligned device buffers for the specified
/// shapes, live until stream completion. Output and workspace are exclusive.
/// Workspace must cover [`fa2_fp8_workspace_bytes`]. Preload with
/// [`preload_fp8_fa2`] before capturing the two launches in a graph.
#[allow(clippy::too_many_arguments)]
pub unsafe fn flash_attention2_fp8_f32(q: *const u16, k: *const u16, v: *const u16, mask: *const f32,
    out: *mut f32, workspace: *mut u8, workspace_bytes: usize, q_len: u32, kv_len: u32, heads: u32,
    kv_heads: u32, d: u32, scale: f32, causal: bool, stream: cudaStream_t) -> cudaError_t {
    let Some(bytes) = fa2_fp8_workspace_bytes(kv_len, kv_heads, d) else { return 1 };
    if !(1..=65535).contains(&heads) || heads % kv_heads != 0 || q_len > i32::MAX as u32
        || !scale.is_finite() || workspace_bytes < bytes || mask as usize % 4 != 0
        || !aligned(&[q as u64, k as u64, v as u64, out as u64, workspace as u64], 4)
    {
        return 1;
    }
    if q_len == 0 { return 0; }
    status((|| {
        let cache = current()?;
        if !cache.device.arch.supports_fp8_mma() {
            return Err("CUDA 801 (FP8 FA2 needs sm_89 or later)".into());
        }
        let packed = workspace as u64;
        Launch {
            buffers: &[("k16", k as u64), ("v16", v as u64), ("packed", packed)],
            u32s: &[("words", d / 4), ("heads", kv_heads), ("rows", kv_len)],
            u64s: &[],
            f32s: &[],
        }.run(&cache, "fa2_fp8_pack", &[], [kv_len.div_ceil(8), kv_heads, 1], stream)?;
        Fp8Fa2 {
            q: q as u64, k: packed, v: packed + (bytes / 2) as u64, mask: mask as u64, out: out as u64,
            q_stride: [u64::from(heads * d / 2), u64::from(d / 2)],
            kv_stride: [u64::from(kv_heads * (1 + d / 4)); 2],
            mask_stride: u64::from(kv_len), mask_bytes: if mask.is_null() { 0 } else { 4 },
            seq: q_len, kc: kv_len, heads, gqa: heads / kv_heads, d, scale, causal,
        }.run(&cache, &[], stream)
    })())
}

// ---- flash attention, head_dim 128 -------------------------------------------------

const LOG2E: f32 = std::f32::consts::LOG2_E;

const FA2_D128_NAMES: [&str; 9] = [
    "fa2_d128_f16", "fa2_d128_f16_causal", "fa2_d128_bf16", "fa2_d128_bf16_causal", "fa2_d128_bf16_window",
    "fa2_d128_bf16_pv16", "fa2_d128_bf16_pv16_causal", "fa2_d128_bf16_qkpv16", "fa2_d128_bf16_qkpv16_causal",
];
const FA2_D64_NAMES: [&str; 4] = ["fa2_d64_f16", "fa2_d64_bf16", "sdpa_d64_f16", "sdpa_d64v128_f16"];

/// The FA2 d128 launch: q [q_len, heads * 128], k / v [kv_len, kv_heads * 128],
/// out f32 [q_len, heads * 128]. kv_heads 0 means heads.
#[allow(clippy::too_many_arguments)]
fn fa2_d128(
    name: &'static str, q: *const u16, k: *const u16, v: *const u16, out: *mut f32, q_len: u32, kv_len: u32,
    heads: u32, kv_heads: u32, hidden: u32, scale: f32, window: i32, stream: cudaStream_t,
) -> cudaError_t {
    status((|| {
        let cache = current()?;
        if q_len == 0 || heads == 0 {
            return Ok(());
        }
        let kv_heads = if kv_heads == 0 { heads } else { kv_heads };
        if kv_len == 0 || u64::from(hidden) != u64::from(heads) * 128 || heads % kv_heads != 0 {
            return Err("CUDA 1 (invalid flash attention shape)".into());
        }
        let (q, k, v, out) = (q as u64, k as u64, v as u64, out as u64);
        if !aligned(&[q, k, v], 16) || !aligned(&[out], 8) {
            return Err("CUDA 1 (flash attention tensors must be 16-byte aligned)".into());
        }
        Launch {
            buffers: &[("q4", q), ("k4", k), ("v4", v), ("out2", out)],
            u32s: &[("seq", q_len), ("kv_len", kv_len), ("hidden", hidden), ("kv_hidden", kv_heads * 128),
                ("group", heads / kv_heads), ("window", window as u32)],
            u64s: &[],
            f32s: &[("scale_log2", scale * LOG2E)],
        }.run(&cache, name, &[], [q_len.div_ceil(128), heads, 1], stream)
    })())
}

macro_rules! fa2_self {
    ($fn:ident, $kernel:literal) => {
        /// # Safety
        /// Device pointers valid for the shapes, as the CUDA export took them.
        pub unsafe fn $fn(q: *const u16, k: *const u16, v: *const u16, out: *mut f32, seq: u32, heads: u32, hidden: u32,
            scale: f32, stream: cudaStream_t) -> cudaError_t {
            fa2_d128($kernel, q, k, v, out, seq, seq, heads, 0, hidden, scale, 0, stream)
        }
    };
}
macro_rules! fa2_cross {
    ($fn:ident, $kernel:literal) => {
        /// # Safety
        /// Device pointers valid for the shapes, as the CUDA export took them.
        #[allow(clippy::too_many_arguments)]
        pub unsafe fn $fn(q: *const u16, k: *const u16, v: *const u16, out: *mut f32, q_len: u32, kv_len: u32, heads: u32,
            hidden: u32, scale: f32, stream: cudaStream_t) -> cudaError_t {
            fa2_d128($kernel, q, k, v, out, q_len, kv_len, heads, 0, hidden, scale, 0, stream)
        }
    };
}
fa2_self!(flash_attention2_f32, "fa2_d128_f16");
fa2_self!(flash_attention2_causal_f32, "fa2_d128_f16_causal");
fa2_self!(flash_attention2_causal_bf16, "fa2_d128_bf16_causal");
fa2_cross!(flash_attention2_cross_f32, "fa2_d128_f16");
fa2_cross!(flash_attention2_cross_bf16, "fa2_d128_bf16");

/// # Safety
/// Device pointers valid for the shapes, as the CUDA export took them.
#[allow(clippy::too_many_arguments)]
pub unsafe fn flash_attention2_sliding_bf16(q: *const u16, k: *const u16, v: *const u16, out: *mut f32, seq: u32,
    heads: u32, hidden: u32, scale: f32, window: i32, stream: cudaStream_t) -> cudaError_t {
    fa2_d128("fa2_d128_bf16_window", q, k, v, out, seq, seq, heads, 0, hidden, scale, window, stream)
}

/// Grouped-query bf16 FA2. precision 0: bf16 MMAs; 1: P V on the f16 MMA;
/// 2: Q K and P V on the f16 MMA.
///
/// # Safety
/// Device pointers valid for the shapes, as the CUDA export took them.
#[allow(clippy::too_many_arguments)]
pub unsafe fn flash_attention2_gqa_bf16(q: *const u16, k: *const u16, v: *const u16, out: *mut f32, q_len: u32,
    kv_len: u32, heads: u32, kv_heads: u32, scale: f32, causal: i32, precision: i32, stream: cudaStream_t) -> cudaError_t {
    let name = match (precision, causal != 0) {
        (0, false) => "fa2_d128_bf16",
        (0, true) => "fa2_d128_bf16_causal",
        (1, false) => "fa2_d128_bf16_pv16",
        (1, true) => "fa2_d128_bf16_pv16_causal",
        (2, false) => "fa2_d128_bf16_qkpv16",
        (2, true) => "fa2_d128_bf16_qkpv16_causal",
        _ => return 1,
    };
    fa2_d128(name, q, k, v, out, q_len, kv_len, heads, kv_heads, heads.wrapping_mul(128), scale, 0, stream)
}

// ---- flash attention, head_dim 64 --------------------------------------------------

/// Batch, head and row strides of q, k, v and the output, in elements.
struct Strides {
    q: [u32; 3],
    k: [u32; 3],
    v: [u32; 3],
    o: [u32; 3],
}

impl Strides {
    fn token_major(hidden: u32) -> Self {
        let s = [0, 64, hidden];
        Self { q: s, k: s, v: s, o: s }
    }
}

/// The FA2 d64 launch; `ob` is the second output (V columns 64..128) of the
/// split-V SDPA, else null.
#[allow(clippy::too_many_arguments)]
fn fa2_d64(
    name: &'static str, q: u64, k: u64, v: u64, oa: u64, ob: u64, batch: u32, q_len: u32, kv_len: u32,
    heads: u32, strides: &Strides, scale: f32, stream: cudaStream_t,
) -> Result<(), String> {
    let cache = current()?;
    let wide = ob != 0;
    let out_f16 = name.starts_with("sdpa");
    let words = |s: [u32; 3]| s.iter().all(|&x| x % 8 == 0);
    if !aligned(&[q, k, v], 16) || !words(strides.q) || !words(strides.k) || !words(strides.v) {
        return Err("CUDA 1 (flash attention q / k / v need 16-byte aligned rows)".into());
    }
    let even = strides.o.iter().all(|&x| x % 2 == 0);
    let packed = out_f16 && even && aligned(&[oa], 4) && (!wide || aligned(&[ob], 4));
    if oa == 0 || (!out_f16 && (!even || !aligned(&[oa], 8))) {
        return Err("CUDA 1 (flash attention output needs 8-byte aligned pairs)".into());
    }
    let w = |s: [u32; 3], i: usize| s[i] / 8;
    let ob = if wide { ob } else { oa };
    Launch {
        buffers: &[("q4", q), ("k4", k), ("v4", v), ("oa2", oa), ("oa32", oa), ("oa16", oa), ("ob32", ob), ("ob16", ob)],
        u32s: &[("q_len", q_len), ("kv_len", kv_len),
            ("q_bs", w(strides.q, 0)), ("q_hs", w(strides.q, 1)), ("q_rs", w(strides.q, 2)),
            ("k_bs", w(strides.k, 0)), ("k_hs", w(strides.k, 1)), ("k_rs", w(strides.k, 2)),
            ("v_bs", w(strides.v, 0)), ("v_hs", w(strides.v, 1)), ("v_rs", w(strides.v, 2)),
            ("o_bs", strides.o[0]), ("o_hs", strides.o[1]), ("o_rs", strides.o[2]), ("packed", u32::from(packed))],
        u64s: &[],
        f32s: &[("scale_log2", scale * LOG2E)],
    }.run(&cache, name, &[], [q_len.div_ceil(128), heads, batch], stream)
}

/// head_dim-64 f16 FA2: q, k, v [rows, hidden] f16, out f32.
///
/// # Safety
/// Device pointers valid for the shapes, as the CUDA export took them.
#[allow(clippy::too_many_arguments)]
pub unsafe fn flash_attention2_d64_f32(q: *const u16, k: *const u16, v: *const u16, out: *mut f32, seq: u32,
    kv_len: u32, heads: u32, hidden: u32, scale: f32, stream: cudaStream_t) -> cudaError_t {
    status((|| {
        current()?;
        if seq == 0 || heads == 0 {
            return Ok(());
        }
        if kv_len == 0 || u64::from(hidden) != u64::from(heads) * 64 {
            return Err("CUDA 1 (invalid flash attention shape)".into());
        }
        fa2_d64("fa2_d64_f16", q as u64, k as u64, v as u64, out as u64, 0, 1, seq, kv_len, heads,
            &Strides::token_major(hidden), scale, stream)
    })())
}

/// head_dim-64 bf16 FA2: q, k, v [rows, hidden] bf16, out f32.
///
/// # Safety
/// Device pointers valid for the shapes, as the CUDA export took them.
#[allow(clippy::too_many_arguments)]
pub unsafe fn flash_attention_bf16_d64_f32(q: *const u16, k: *const u16, v: *const u16, out: *mut f32, q_len: u32,
    kv_len: u32, heads: u32, hidden: u32, scale: f32, stream: cudaStream_t) -> cudaError_t {
    status((|| {
        current()?;
        if q_len == 0 || kv_len == 0 || heads == 0 || u64::from(hidden) != u64::from(heads) * 64 {
            return Err("CUDA 1 (invalid flash attention shape)".into());
        }
        fa2_d64("fa2_d64_bf16", q as u64, k as u64, v as u64, out as u64, 0, 1, q_len, kv_len, heads,
            &Strides::token_major(hidden), scale, stream)
    })())
}

/// f16 SDPA, head_dim 64, f16 output; strides in elements.
///
/// # Safety
/// Device pointers valid for the shapes and strides, as the CUDA export took them.
#[allow(clippy::too_many_arguments)]
pub unsafe fn sdpa_flash_f16_d64(q: *const u16, k: *const u16, v: *const u16, out: *mut u16, batch: u32, q_len: u32,
    kv_len: u32, heads: u32, q_bs: u32, k_bs: u32, v_bs: u32, o_bs: u32, q_hs: u32, k_hs: u32, v_hs: u32, o_hs: u32,
    q_rs: u32, k_rs: u32, v_rs: u32, o_rs: u32, scale: f32, stream: cudaStream_t) -> cudaError_t {
    if q_len == 0 || kv_len == 0 || heads == 0 || batch == 0 {
        return 1;
    }
    let strides = Strides { q: [q_bs, q_hs, q_rs], k: [k_bs, k_hs, k_rs], v: [v_bs, v_hs, v_rs], o: [o_bs, o_hs, o_rs] };
    status(fa2_d64("sdpa_d64_f16", q as u64, k as u64, v as u64, out as u64, 0, batch, q_len, kv_len, heads,
        &strides, scale, stream))
}

/// f16 SDPA with head_dim 64 for Q / K and 128 for V: V columns 0..64 go to
/// `o0`, 64..128 to `o1`, both at the output strides.
///
/// # Safety
/// Device pointers valid for the shapes and strides, as the CUDA export took them.
#[allow(clippy::too_many_arguments)]
pub unsafe fn sdpa_flash_f16_d64v128(q: *const u16, k: *const u16, v: *const u16, o0: *mut u16, o1: *mut u16,
    batch: u32, q_len: u32, kv_len: u32, heads: u32, q_bs: u32, k_bs: u32, v_bs: u32, o_bs: u32, q_hs: u32, k_hs: u32,
    v_hs: u32, o_hs: u32, q_rs: u32, k_rs: u32, v_rs: u32, o_rs: u32, scale: f32, stream: cudaStream_t) -> cudaError_t {
    if q_len == 0 || kv_len == 0 || heads == 0 || batch == 0 || o1.is_null() {
        return 1;
    }
    let strides = Strides { q: [q_bs, q_hs, q_rs], k: [k_bs, k_hs, k_rs], v: [v_bs, v_hs, v_rs], o: [o_bs, o_hs, o_rs] };
    status(fa2_d64("sdpa_d64v128_f16", q as u64, k as u64, v as u64, o0 as u64, o1 as u64, batch, q_len, kv_len,
        heads, &strides, scale, stream))
}


// ---- grouped-query decode ----------------------------------------------------------

/// Positions per split of the flash-decoding kernels; the workspace holds
/// query_heads * ceil(capacity / 32) records of 130 floats.
const SPLIT_CHUNK: u32 = 32;

macro_rules! split_keys {
    ($bf16:literal) => {[
        [&[("cache_bf16", $bf16), ("group", 1), ("has_dev_seq", 0)], &[("cache_bf16", $bf16), ("group", 1), ("has_dev_seq", 1)]],
        [&[("cache_bf16", $bf16), ("group", 2), ("has_dev_seq", 0)], &[("cache_bf16", $bf16), ("group", 2), ("has_dev_seq", 1)]],
        [&[("cache_bf16", $bf16), ("group", 3), ("has_dev_seq", 0)], &[("cache_bf16", $bf16), ("group", 3), ("has_dev_seq", 1)]],
        [&[("cache_bf16", $bf16), ("group", 4), ("has_dev_seq", 0)], &[("cache_bf16", $bf16), ("group", 4), ("has_dev_seq", 1)]],
    ]};
}
const SPLIT_KEYS: [[[Constants; 2]; 4]; 2] = [split_keys!(0), split_keys!(1)];
const MERGE_KEYS: [Constants; 2] = [&[("has_dev_seq", 0)], &[("has_dev_seq", 1)]];

/// The split and merge launches. `sequence_device` 0: the host length.
#[allow(clippy::too_many_arguments)]
fn gqa_split(
    bf16: bool, query: u64, key: u64, value: u64, workspace: u64, output: u64, sequence: u32, sequence_device: u64,
    query_heads: u32, kv_heads: u32, scale: f32, profile: Option<(&'static std::ffi::CStr, &'static std::ffi::CStr)>, stream: cudaStream_t,
) -> cudaError_t {
    if sequence == 0 || query_heads == 0 || kv_heads == 0 || query_heads % kv_heads != 0 || query_heads / kv_heads > 4 {
        return 1;
    }
    if !aligned(&[query, key, value], 16) || !aligned(&[workspace, output], 4) {
        return 1;
    }
    status((|| {
        let cache = current()?;
        let device = usize::from(sequence_device != 0);
        let group = query_heads / kv_heads;
        let splits = sequence.div_ceil(SPLIT_CHUNK);
        let dev = if sequence_device != 0 { sequence_device } else { query };
        {
            let _profile = profile.map(|(split, _)| crate::launch_profile::Guard::start(split, stream, query_heads, sequence));
            Launch {
                buffers: &[("query4", query), ("key4", key), ("value4", value), ("keyb", key), ("valueb", value),
                    ("sequence_device", dev), ("partial", workspace)],
                u32s: &[("sequence", sequence), ("kv_heads", kv_heads), ("splits", splits)],
                u64s: &[],
                f32s: &[("scale", scale)],
            }.run(&cache, "gqa_split", SPLIT_KEYS[usize::from(bf16)][group as usize - 1][device], [kv_heads, splits, 1], stream)?;
        }
        let _profile = profile.map(|(_, merge)| crate::launch_profile::Guard::start(merge, stream, query_heads, sequence));
        Launch {
            buffers: &[("partial", workspace), ("sequence_device", dev), ("output", output)],
            u32s: &[("splits", splits)],
            u64s: &[],
            f32s: &[],
        }.run(&cache, "gqa_merge", MERGE_KEYS[device], [query_heads, 1, 1], stream)
    })())
}

/// Flash-decoding GQA over f32 caches (one query row).
///
/// # Safety
/// Device pointers valid for the shapes, as the CUDA export took them.
#[allow(clippy::too_many_arguments)]
pub unsafe fn attention_gqa_decode_split_f32(query: *const f32, key: *const f32, value: *const f32, workspace: *mut f32,
    output: *mut f32, sequence: u32, query_heads: u32, kv_heads: u32, scale: f32, stream: cudaStream_t) -> cudaError_t {
    gqa_split(false, query as u64, key as u64, value as u64, workspace as u64, output as u64, sequence, 0, query_heads,
        kv_heads, scale, None, stream)
}

/// Flash-decoding GQA over bf16 caches.
///
/// # Safety
/// Device pointers valid for the shapes, as the CUDA export took them.
#[allow(clippy::too_many_arguments)]
pub unsafe fn attention_gqa_decode_split_bf16(query: *const f32, key: *const u16, value: *const u16, workspace: *mut f32,
    output: *mut f32, sequence: u32, query_heads: u32, kv_heads: u32, scale: f32, stream: cudaStream_t) -> cudaError_t {
    gqa_split(true, query as u64, key as u64, value as u64, workspace as u64, output as u64, sequence, 0, query_heads,
        kv_heads, scale, None, stream)
}

/// Flash-decoding GQA over f32 caches with the live length on the device:
/// the launch covers `capacity` (graph replay), only live rows are read.
///
/// # Safety
/// Device pointers valid for the shapes, as the CUDA export took them.
#[allow(clippy::too_many_arguments)]
pub unsafe fn attention_gqa_decode_split_device_f32(query: *const f32, key: *const f32, value: *const f32,
    workspace: *mut f32, output: *mut f32, sequence: *const u32, capacity: u32, query_heads: u32, kv_heads: u32,
    scale: f32, stream: cudaStream_t) -> cudaError_t {
    if sequence.is_null() {
        return 1;
    }
    gqa_split(false, query as u64, key as u64, value as u64, workspace as u64, output as u64, capacity, sequence as u64,
        query_heads, kv_heads, scale, Some((c"attention.split", c"attention.merge")), stream)
}

/// Flash-decoding GQA over bf16 caches with the live length on the device.
///
/// # Safety
/// Device pointers valid for the shapes, as the CUDA export took them.
#[allow(clippy::too_many_arguments)]
pub unsafe fn attention_gqa_decode_split_device_bf16(query: *const f32, key: *const u16, value: *const u16,
    workspace: *mut f32, output: *mut f32, sequence: *const u32, capacity: u32, query_heads: u32, kv_heads: u32,
    scale: f32, stream: cudaStream_t) -> cudaError_t {
    if sequence.is_null() {
        return 1;
    }
    gqa_split(true, query as u64, key as u64, value as u64, workspace as u64, output as u64, capacity, sequence as u64,
        query_heads, kv_heads, scale, Some((c"attention.split_bf16", c"attention.merge_bf16")), stream)
}

fn gqa_shape(query_heads: u32, kv_heads: u32, head_dim: u32) -> bool {
    query_heads != 0 && kv_heads != 0 && head_dim != 0 && query_heads % kv_heads == 0 && head_dim <= 1024
}

/// Beam-search GQA decode with bf16-rounded probabilities: q [beams,
/// query_heads * head_dim], k / v [beams * sequence, kv_heads * head_dim].
///
/// # Safety
/// Device pointers valid for the shapes, as the CUDA export took them.
#[allow(clippy::too_many_arguments)]
pub unsafe fn attention_gqa_decode_bf16_f32(query: *const f32, key: *const f32, value: *const f32, output: *mut f32,
    beams: u32, sequence: u32, query_heads: u32, kv_heads: u32, head_dim: u32, scale: f32, stream: cudaStream_t) -> cudaError_t {
    if beams == 0 || sequence == 0 {
        return 0;
    }
    if !gqa_shape(query_heads, kv_heads, head_dim) {
        return 1;
    }
    let (query, key, value, output) = (query as u64, key as u64, value as u64, output as u64);
    if !aligned(&[query, key, value, output], 4) {
        return 1;
    }
    status((|| {
        let cache = current()?;
        Launch {
            buffers: &[("query", query), ("key", key), ("value", value), ("value1", value), ("dots", query), ("output", output)],
            u32s: &[("sequence", sequence), ("query_heads", query_heads), ("kv_width", kv_heads * head_dim),
                ("head_dim", head_dim), ("group", query_heads / kv_heads)],
            u64s: &[],
            f32s: &[("scale", scale)],
        }.run(&cache, "gqa_decode_bf16", &[], [query_heads, beams, 1], stream)
    })())
}

/// The (cond, uncond) pair of [`attention_gqa_decode_bf16_f32`] over two
/// separate caches, each [sequence, kv_heads * head_dim]; `dots` holds
/// 2 * query_heads * sequence floats of scratch.
///
/// # Safety
/// Device pointers valid for the shapes, as the CUDA export took them.
#[allow(clippy::too_many_arguments)]
pub unsafe fn attention_gqa_decode_pair_bf16_f32(query: *const f32, key0: *const f32, value0: *const f32,
    key1: *const f32, value1: *const f32, dots: *mut f32, output: *mut f32, sequence: u32, query_heads: u32,
    kv_heads: u32, head_dim: u32, scale: f32, stream: cudaStream_t) -> cudaError_t {
    if sequence == 0 {
        return 0;
    }
    if !gqa_shape(query_heads, kv_heads, head_dim) {
        return 1;
    }
    let (query, key0, value0, key1, value1, dots, output) =
        (query as u64, key0 as u64, value0 as u64, key1 as u64, value1 as u64, dots as u64, output as u64);
    if !aligned(&[query, key0, value0, key1, value1, dots, output], 4) {
        return 1;
    }
    status((|| {
        let cache = current()?;
        let shape = [("sequence", sequence), ("query_heads", query_heads), ("kv_width", kv_heads * head_dim),
            ("head_dim", head_dim), ("group", query_heads / kv_heads)];
        Launch {
            buffers: &[("query", query), ("key", key0), ("key1", key1), ("dots", dots)],
            u32s: &shape, u64s: &[], f32s: &[],
        }.run(&cache, "gqa_pair_dots", &[], [sequence.div_ceil(4), kv_heads, 2], stream)?;
        Launch {
            buffers: &[("query", query), ("key", key0), ("dots", dots), ("value", value0), ("value1", value1), ("output", output)],
            u32s: &shape, u64s: &[], f32s: &[("scale", scale)],
        }.run(&cache, "gqa_pair_out", &[], [query_heads, 2, 1], stream)
    })())
}

// ---- 3x3 convolution ---------------------------------------------------------------

/// [wide_x][is_f16][has_bias]: wide_x addresses the input in u64, for
/// inputs of more than u32::MAX elements (never preloaded).
const CONV_KEYS: [[[Constants; 2]; 2]; 2] = [
    [
        [&[("is_f16", 0), ("has_bias", 0), ("wide_x", 0)], &[("is_f16", 0), ("has_bias", 1), ("wide_x", 0)]],
        [&[("is_f16", 1), ("has_bias", 0), ("wide_x", 0)], &[("is_f16", 1), ("has_bias", 1), ("wide_x", 0)]],
    ],
    [
        [&[("is_f16", 0), ("has_bias", 0), ("wide_x", 1)], &[("is_f16", 0), ("has_bias", 1), ("wide_x", 1)]],
        [&[("is_f16", 1), ("has_bias", 0), ("wide_x", 1)], &[("is_f16", 1), ("has_bias", 1), ("wide_x", 1)]],
    ],
];
/// (kernel, output channels per block, output rows per block).
const CONV_S1_B32: (&str, u32, u32) = ("conv3x3_mma_s1_b32", 32, 16);
const CONV_S1_B64: (&str, u32, u32) = ("conv3x3_mma_s1_b64", 64, 8);
const CONV_S2_B64: (&str, u32, u32) = ("conv3x3_mma_s2_b64", 64, 8);

#[allow(clippy::too_many_arguments)]
fn conv3x3(
    half: bool, x: u64, packed: u64, bias: u64, out: u64, in_width: u32, in_height: u32, out_width: u32,
    out_height: u32, in_channels: u32, out_channels: u32, stride: u32, stream: cudaStream_t,
) -> cudaError_t {
    status((|| {
        let cache = current()?;
        if in_channels == 0 || in_channels % 16 != 0 || out_channels == 0 || (stride != 1 && stride != 2) {
            return Err("CUDA 1 (invalid conv3x3 shape)".into());
        }
        if out_width == 0 || out_height == 0 {
            return Ok(());
        }
        if !aligned(&[x, out], if half { 2 } else { 4 }) || !aligned(&[packed], 16) {
            return Err("CUDA 1 (conv3x3 tensors misaligned)".into());
        }
        let (name, bm, rows) = match (stride, out_channels <= 32) {
            (2, _) => CONV_S2_B64,
            (_, true) => CONV_S1_B32,
            _ => CONV_S1_B64,
        };
        let tiles_x = out_width.div_ceil(16);
        let tiles = u64::from(tiles_x) * u64::from(out_height.div_ceil(rows));
        let tiles = u32::try_from(tiles).map_err(|_| "CUDA 1 (conv3x3 output too large)".to_string())?;
        let bias_or = if bias != 0 { bias } else { packed };
        let elements = u64::from(in_channels) * u64::from(in_width) * u64::from(in_height);
        let wide = elements > u64::from(u32::MAX);
        // Pixel-pair stores need an even row width and a pair-aligned output.
        let fast_pair = u32::from(out_width % 2 == 0 && out % if half { 4 } else { 8 } == 0);
        Launch {
            buffers: &[("x", x), ("xh", x), ("packed4", packed), ("bias", bias_or), ("out", out), ("out16", out),
                ("out2", out), ("out16_2", out)],
            u32s: &[("in_c", in_channels), ("in_w", in_width), ("in_h", in_height), ("out_w", out_width),
                ("out_h", out_height), ("out_c", out_channels), ("co_pad", out_channels.div_ceil(64) * 64),
                ("tiles_x", tiles_x), ("fast_pair", fast_pair)],
            u64s: &[],
            f32s: &[],
        }.run(&cache, name, CONV_KEYS[usize::from(wide)][usize::from(half)][usize::from(bias != 0)], [tiles, out_channels.div_ceil(bm), 1], stream)
    })())
}

/// 3x3 convolution on f16 tensor cores over planar f32 maps; `packed` is
/// [ci / 16][co rounded up to 64][9][16] f16, `bias` may be null.
///
/// # Safety
/// Device pointers valid for the shapes, as the CUDA export took them.
#[allow(clippy::too_many_arguments)]
pub unsafe fn conv3x3_planar_f16_mma(x: *const f32, packed: *const u16, bias: *const f32, out: *mut f32, in_width: u32,
    in_height: u32, out_width: u32, out_height: u32, in_channels: u32, out_channels: u32, stride: u32,
    stream: cudaStream_t) -> cudaError_t {
    conv3x3(false, x as u64, packed as u64, bias as u64, out as u64, in_width, in_height, out_width, out_height,
        in_channels, out_channels, stride, stream)
}

/// [`conv3x3_planar_f16_mma`] on f16 maps: read as they are, written
/// rounded to nearest.
///
/// # Safety
/// Device pointers valid for the shapes, as the CUDA export took them.
#[allow(clippy::too_many_arguments)]
pub unsafe fn conv3x3_planar_f16_mma_half(x: *const u16, packed: *const u16, bias: *const f32, out: *mut u16,
    in_width: u32, in_height: u32, out_width: u32, out_height: u32, in_channels: u32, out_channels: u32, stride: u32,
    stream: cudaStream_t) -> cudaError_t {
    conv3x3(true, x as u64, packed as u64, bias as u64, out as u64, in_width, in_height, out_width, out_height,
        in_channels, out_channels, stride, stream)
}

// ---- preload -----------------------------------------------------------------------

/// Compiles and loads every kernel of this module on `ordinal`, so launches
/// inside a CUDA graph capture find them.
pub fn preload_diff_mma(ordinal: i32) -> Result<(), String> {
    let cache = device(ordinal)?;
    for name in FA2_D128_NAMES.iter().chain(&FA2_D64_NAMES) {
        cache.module(name, &[], std::ptr::null_mut())?;
    }
    for name in ["gqa_decode_bf16", "gqa_pair_dots", "gqa_pair_out"] {
        cache.module(name, &[], std::ptr::null_mut())?;
    }
    for keys in SPLIT_KEYS.iter().flatten().flatten().chain(&MERGE_KEYS) {
        let name = if keys.len() == 1 { "gqa_merge" } else { "gqa_split" };
        cache.module(name, keys, std::ptr::null_mut())?;
    }
    for (name, _, _) in [CONV_S1_B32, CONV_S1_B64, CONV_S2_B64] {
        for keys in CONV_KEYS[0].iter().flatten() {
            cache.module(name, keys, std::ptr::null_mut())?;
        }
    }
    Ok(())
}
