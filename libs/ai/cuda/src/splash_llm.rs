//! Production LLM kernels compiled from the shared Splash library into the device's primary context.
use crate::llm_ops::{CudaError, Stream};
use crate::ptx_driver::{current_device_ordinal, stream_is_capturing, PtxDevice, PtxModule};
use crate::ptx_library::Library;
use std::cell::RefCell;
use std::collections::{hash_map::Entry, HashMap};
use std::ffi::c_void;
use std::sync::{Arc, Mutex, OnceLock};

#[path = "splash_llm_decode.rs"]
pub mod decode;

const LLM_SPLASH_SOURCE: &[(&str, &str)] = &[
    ("kernels/llm.splash", include_str!("../../vulkan/kernels/llm.splash")),
    crate::splash_llm_csa2::CSA2_SPLASH_SOURCES[0],
];

pub const PRELOAD_KERNELS: &[&str] = &[
    "norm",
    "layer_norm",
    "rms_norm_mul_4d",
    "softmax_mask",
    "rope_multi",
    "unary",
    "unary_mul_strided",
    "glu",
    "binary_4d",
    "ssm_conv",
    "gated_delta_net",
    "gated_delta_net_checkpoints",
    "gated_delta_net_v4",
    "gated_delta_net_v4_checkpoints",
    "gdn_legacy",
];

/// The op mode, kept for its callers. On CUDA every op runs Splash PTX and there is no
/// other path, so `splash_mode` is always `Splash` and the startup preload always runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SplashOpMode {
    Auto = 0,
    Splash = 1,
}

/// Has no effect on CUDA: there is no other path to pick.
pub fn set_splash_mode_override(_mode: Option<SplashOpMode>) {}

pub fn splash_mode() -> SplashOpMode {
    SplashOpMode::Splash
}

/// A kernel and its pipeline constants: built on the stack, the module cache's key.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct KernelKey {
    pub name: &'static str,
    consts: [(&'static str, u32); 4],
    len: u8,
}

impl KernelKey {
    pub const fn base(name: &'static str) -> Self {
        Self { name, consts: [("", 0); 4], len: 0 }
    }

    pub fn new(name: &'static str, constants: &[(&'static str, u32)]) -> Self {
        assert!(constants.len() <= 4, "{name}: more than 4 pipeline constants");
        let mut consts = [("", 0); 4];
        consts[..constants.len()].copy_from_slice(constants);
        Self { name, consts, len: constants.len() as u8 }
    }

    pub fn constants(&self) -> &[(&'static str, u32)] {
        &self.consts[..self.len as usize]
    }
}

// The specializations the hosts launch, by their exact Splash field names (the key order
// is part of the key: build keys only through these).
fn norm_v4_key(wg: u32, l2: u32) -> KernelKey {
    KernelKey::new("norm_v4", &[("workgroup_size", wg), ("l2_const", l2), ("simd32", 1)])
}
fn layer_norm_v4_key(wg: u32) -> KernelKey {
    KernelKey::new("layer_norm_v4", &[("workgroup_size", wg), ("simd32", 1)])
}
fn rms_norm_mul_v4_key(wg: u32, has_add: u32) -> KernelKey {
    KernelKey::new("rms_norm_mul_4d_v4", &[("workgroup_size", wg), ("has_add_const", has_add), ("simd32", 1)])
}
fn softmax_v4_key(wg: u32, has_mask: u32) -> KernelKey {
    KernelKey::new("softmax_mask_v4", &[("workgroup_size", wg), ("has_mask_const", has_mask), ("simd32", 1)])
}
fn glu_v4_key(op: u32) -> KernelKey {
    KernelKey::new("glu_v4", &[("op", op)])
}
fn unary_v4_key(op: u32) -> KernelKey {
    KernelKey::new("unary_v4", &[("op", op)])
}
fn binary_v4_key(op: u32, wg: u32) -> KernelKey {
    KernelKey::new("binary_v4", &[("op", op), ("workgroup_size", wg), ("b_col_bc", 0)])
}
fn ssm_conv_batched_key(silu: u32) -> KernelKey {
    KernelKey::new("ssm_conv_batched", &[("conv4", 1), ("silu", silu)])
}
fn gdn_key(name: &'static str, gate_mode: Option<u32>) -> KernelKey {
    match gate_mode {
        Some(mode) => KernelKey::new(name, &[("simd32", 1), ("gate_mode", mode)]),
        None => KernelKey::new(name, &[("simd32", 1)]),
    }
}

/// Workgroup size of a vec4 row kernel (norms): one vec4 per invocation up to 1024.
fn row_wg(n4: u32) -> u32 {
    if n4 <= 32 {
        32
    } else if n4 <= 256 {
        256
    } else {
        1024
    }
}

/// Every module a CUDA graph capture may launch: the base kernels and the Slice 4b
/// specializations. Routing only picks keys from this list, so a capture never compiles.
pub fn preload_specs() -> &'static [KernelKey] {
    static SPECS: OnceLock<Vec<KernelKey>> = OnceLock::new();
    SPECS.get_or_init(|| {
        let mut specs: Vec<_> = PRELOAD_KERNELS.iter().map(|&n| KernelKey::base(n)).collect();
        specs.extend(crate::splash_llm_csa2::CSA2_KERNELS.map(KernelKey::base));
        for wg in [32, 256, 1024] {
            specs.extend([norm_v4_key(wg, 0), norm_v4_key(wg, 1), layer_norm_v4_key(wg)]);
            specs.extend([rms_norm_mul_v4_key(wg, 0), rms_norm_mul_v4_key(wg, 1)]);
        }
        for wg in [32, 256] {
            specs.extend([softmax_v4_key(wg, 0), softmax_v4_key(wg, 1)]);
            specs.extend((0..=3).map(|op| binary_v4_key(op, wg)));
        }
        specs.extend([0, 1, 2, 4, 5].map(glu_v4_key));
        specs.extend((0..=16).chain(64..=68).map(unary_v4_key));
        specs.extend([ssm_conv_batched_key(0), ssm_conv_batched_key(1)]);
        for name in ["gated_delta_net", "gated_delta_net_checkpoints", "gated_delta_net_v4_vecg",
            "gated_delta_net_v4_vecg_checkpoints"] {
            specs.push(gdn_key(name, None));
        }
        for name in ["gated_delta_net_v4", "gated_delta_net_v4_checkpoints"] {
            specs.extend([gdn_key(name, Some(1)), gdn_key(name, Some(2))]);
        }
        specs
    })
}

fn preloaded(key: KernelKey) -> bool {
    static SET: OnceLock<std::collections::HashSet<KernelKey>> = OnceLock::new();
    SET.get_or_init(|| preload_specs().iter().copied().collect()).contains(&key)
}

struct DeviceCache {
    device: Arc<PtxDevice>,
    modules: HashMap<KernelKey, Arc<PtxModule>>,
}

static CACHE: OnceLock<Mutex<HashMap<i32, DeviceCache>>> = OnceLock::new();
thread_local! {
    static LLM_COMPILER: RefCell<Option<Library>> = const { RefCell::new(None) };
}

fn cache() -> std::sync::MutexGuard<'static, HashMap<i32, DeviceCache>> {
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

pub fn preload_llm_kernels(ordinal: i32) -> Result<(), String> {
    decode::preload_decode_kernels(ordinal)?;
    crate::splash_llm_fattn::preload_llm_fattn_kernels(ordinal)?;
    crate::splash_llm_mmq::preload_llm_mmq_kernels(ordinal)?;
    crate::splash_llm_moe::preload_llm_moe_kernels(ordinal)?;
    crate::splash_llm_qwen4::preload_llm_qwen4_kernels(ordinal)?;
    crate::splash_llm_msa::preload_llm_msa_kernels(ordinal)?;
    preload_keys(ordinal, preload_specs())
}

pub(crate) fn preload_keys(ordinal: i32, keys: &[KernelKey]) -> Result<(), String> {
    let (device, missing) = {
        let mut caches = cache();
        let entry = ensure_device(&mut caches, ordinal)?;
        let missing: Vec<_> =
            keys.iter().copied().filter(|k| !entry.modules.contains_key(k)).collect();
        (entry.device.clone(), missing)
    };
    if missing.is_empty() {
        return Ok(());
    }
    let mut lib = Library::new(LLM_SPLASH_SOURCE)?;
    let mut modules = Vec::with_capacity(missing.len());
    for key in missing {
        let compiled = lib.compile_constants(key.name, device.arch, key.constants())?;
        modules.push((key, Arc::new(device.load_ptx(key.name, &compiled)?)));
    }
    let mut caches = cache();
    let entry = caches.get_mut(&ordinal).unwrap();
    for (key, module) in modules {
        entry.modules.entry(key).or_insert(module);
    }
    Ok(())
}

/// Why a launch failed: a module missing while the stream captures a graph (CUDA's
/// `CUDA_ERROR_STREAM_CAPTURE_UNSUPPORTED`, 900) or anything else (999).
enum LaunchErr {
    CaptureUnsupported(String),
    Other(String),
}

impl From<String> for LaunchErr {
    fn from(e: String) -> Self {
        LaunchErr::Other(e)
    }
}

fn get_module(ordinal: i32, key: KernelKey, stream: Stream) -> Result<Arc<PtxModule>, LaunchErr> {
    if let Some(module) = cache().get(&ordinal).and_then(|d| d.modules.get(&key)).cloned() {
        return Ok(module);
    }
    if stream_is_capturing(stream)? {
        return Err(LaunchErr::CaptureUnsupported(format!(
            "{key:?}: missing PTX module during graph capture on device {ordinal}"
        )));
    }
    let device = ensure_device(&mut cache(), ordinal)?.device.clone();
    let compiled = LLM_COMPILER.with(|compiler| {
        let mut slot = compiler.borrow_mut();
        if slot.is_none() {
            *slot = Some(Library::new(LLM_SPLASH_SOURCE)?);
        }
        slot.as_mut().unwrap().compile_constants(key.name, device.arch, key.constants())
    })?;
    let module = Arc::new(device.load_ptx(key.name, &compiled)?);
    Ok(cache().get_mut(&ordinal).unwrap().modules.entry(key).or_insert(module).clone())
}

pub(crate) fn launch(
    name: &'static str,
    stream: Stream,
    grid: [u32; 3],
    buffers: &[(&str, *const c_void)],
    integers: &[(&str, u32)],
    floats: &[(&str, f32)],
) -> CudaError {
    launch_key(KernelKey::base(name), stream, grid, buffers, integers, floats)
}

fn launch_key(
    key: KernelKey,
    stream: Stream,
    grid: [u32; 3],
    buffers: &[(&str, *const c_void)],
    integers: &[(&str, u32)],
    floats: &[(&str, f32)],
) -> CudaError {
    // A graph capture never compiles: every specialization a route picks is preloaded.
    debug_assert!(preloaded(key), "{key:?} is not in preload_specs");
    if grid.contains(&0) {
        return 0;
    }
    if grid[0] > i32::MAX as u32
        || grid[1] > 65535
        || grid[2] > 65535
        || buffers.iter().any(|b| b.1.is_null())
    {
        return 1;
    }
    let run = || -> Result<(), LaunchErr> {
        let module = get_module(current_device_ordinal()?, key, stream)?;
        let mut args = module.args();
        for &(name, ptr) in buffers {
            args = args.buffer(name, ptr as usize as u64);
        }
        for &(name, v) in integers {
            args = args.u32(name, v);
        }
        for &(name, v) in floats {
            args = args.f32(name, v);
        }
        unsafe { module.launch(&args, grid, stream) }.map_err(LaunchErr::Other)
    };
    match run() {
        Ok(()) => 0,
        Err(LaunchErr::CaptureUnsupported(e)) => {
            eprintln!("Splash CUDA {}: {e}", key.name);
            900
        }
        Err(LaunchErr::Other(e)) => {
            eprintln!("Splash CUDA {}: {e}", key.name);
            999
        }
    }
}

/// A grid the launch takes (y and z at most 65535): otherwise the op is not served.
fn fits(grid: [u32; 3]) -> Option<[u32; 3]> {
    (grid[1] <= 65535 && grid[2] <= 65535).then_some(grid)
}

/// Byte strides in vec4 units where `ptr` is 16-byte aligned and every stride a whole vec4.
fn v4_strides<const N: usize>(ptr: *const c_void, nb: [usize; N]) -> Option<[u32; N]> {
    if ptr as usize % 16 != 0 {
        return None;
    }
    let mut out = [0; N];
    for (o, b) in out.iter_mut().zip(nb) {
        if b % 16 != 0 {
            return None;
        }
        *o = u32::try_from(b / 16).ok()?;
    }
    Some(out)
}

/// vec4 grid-stride kernels: about four vec4 per invocation.
fn stride_grid(n4: u32) -> [u32; 3] {
    [n4.div_ceil(256 * 4).clamp(1, 4096), 1, 1]
}

/// Every mode runs Splash: there is no other path. `None` is an
/// argument set the Splash kernels do not serve.
fn route(f: impl FnOnce() -> Option<CudaError>) -> Option<CudaError> {
    f()
}

fn strides<const N: usize>(bytes: [usize; N]) -> Option<[u32; N]> {
    let mut elements = [0; N];
    for (out, nb) in elements.iter_mut().zip(bytes) {
        if nb % 4 != 0 {
            return None;
        }
        *out = u32::try_from(nb / 4).ok()?;
    }
    Some(elements)
}

fn dims<const N: usize>(values: [i32; N]) -> Option<[u32; N]> {
    let mut dims = [0; N];
    for (out, n) in dims.iter_mut().zip(values) {
        *out = u32::try_from(n).ok()?;
    }
    Some(dims)
}

fn groups_1d(n: u32) -> [u32; 3] {
    let count = n.div_ceil(256);
    let x = count.min(65535);
    [x, count.div_ceil(x.max(1)), 1]
}

#[allow(clippy::too_many_arguments)]
pub fn try_norm(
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
) -> Option<CudaError> {
    route(|| {
        let [ne0, ne1, ne2, ne3] = dims([ne0, ne1, ne2, ne3])?;
        if ne0 % 4 == 0 && ne0 > 0 {
            if let (Some([x1, x2, x3]), Some([d1, d2, d3]), Some(grid)) = (
                v4_strides(x, [x_nb1, x_nb2, x_nb3]),
                v4_strides(dst, [d_nb1, d_nb2, d_nb3]),
                fits([ne1, ne2, ne3]),
            ) {
                return Some(launch_key(
                    norm_v4_key(row_wg(ne0 / 4), u32::from(l2 != 0)),
                    stream,
                    grid,
                    &[("x", x), ("dst", dst)],
                    &[
                        ("ne0", ne0),
                        ("x_s1", x1),
                        ("x_s2", x2),
                        ("x_s3", x3),
                        ("d_s1", d1),
                        ("d_s2", d2),
                        ("d_s3", d3),
                    ],
                    &[("eps", eps)],
                ));
            }
        }
        let [x1, x2, x3, d1, d2, d3] = strides([x_nb1, x_nb2, x_nb3, d_nb1, d_nb2, d_nb3])?;
        let rows = ne1.checked_mul(ne2)?.checked_mul(ne3)?;
        Some(launch(
            "norm",
            stream,
            [rows, 1, 1],
            &[("x", x), ("dst", dst), ("w", x)],
            &[
                ("w_mode", 0),
                ("ne0", ne0),
                ("ne1", ne1),
                ("ne2", ne2),
                ("x_nb1", x1),
                ("x_nb2", x2),
                ("x_nb3", x3),
                ("d_nb1", d1),
                ("d_nb2", d2),
                ("d_nb3", d3),
                ("l2", u32::from(l2 != 0)),
            ],
            &[("eps", eps)],
        ))
    })
}

#[allow(clippy::too_many_arguments)]
pub fn try_layer_norm(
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
) -> Option<CudaError> {
    route(|| {
        let [ne0, ne1, ne2, ne3] = dims([ne0, ne1, ne2, ne3])?;
        let grid = fits([ne1, ne2, ne3])?;
        if ne0 % 4 == 0 && ne0 > 0 {
            if let (Some([x1, x2, x3]), Some([d1, d2, d3])) =
                (v4_strides(x, [x_nb1, x_nb2, x_nb3]), v4_strides(dst, [d_nb1, d_nb2, d_nb3]))
            {
                return Some(launch_key(
                    layer_norm_v4_key(row_wg(ne0 / 4)),
                    stream,
                    grid,
                    &[("x", x), ("dst", dst)],
                    &[
                        ("ne0", ne0),
                        ("x_s1", x1),
                        ("x_s2", x2),
                        ("x_s3", x3),
                        ("d_s1", d1),
                        ("d_s2", d2),
                        ("d_s3", d3),
                    ],
                    &[("eps", eps)],
                ));
            }
        }
        let [x1, x2, x3, d1, d2, d3] = strides([x_nb1, x_nb2, x_nb3, d_nb1, d_nb2, d_nb3])?;
        Some(launch(
            "layer_norm",
            stream,
            grid,
            &[("x", x), ("dst", dst)],
            &[
                ("ne0", ne0),
                ("x_s1", x1),
                ("x_s2", x2),
                ("x_s3", x3),
                ("d_s1", d1),
                ("d_s2", d2),
                ("d_s3", d3),
            ],
            &[("eps", eps)],
        ))
    })
}

#[allow(clippy::too_many_arguments)]
pub fn try_rms_norm_mul(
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
) -> Option<CudaError> {
    route(|| {
        let [ncols, nrows, nchannels, nsamples] = dims([ncols, nrows, nchannels, nsamples])?;
        let [mn0, mn1, mn2, mn3] = dims([mul_ne0, mul_ne1, mul_ne2, mul_ne3])?;
        if [mn0, mn1, mn2, mn3].contains(&0) {
            return None;
        }
        let has_add = !add.is_null();
        let [an0, an1, an2, an3] = dims([add_ne0, add_ne1, add_ne2, add_ne3])?;
        if has_add && [an0, an1, an2, an3].contains(&0) {
            return None;
        }
        let add_buffer = if has_add { add } else { x };
        let grid = fits([nrows, nchannels, nsamples])?;
        // vec4: whole-vec4 rows and strides, 16-byte aligned, mul/add rows as long as the
        // row (the preloaded specializations; a shorter broadcast row takes the scalar kernel).
        let x4 = v4_strides(x, [x_nb1, x_nb2, x_nb3]);
        let d4 = v4_strides(dst, [d_nb1, d_nb2, d_nb3]);
        let m4 = v4_strides(mul, [mul_nb1, mul_nb2, mul_nb3]).filter(|_| mn0 == ncols);
        let a4 = if has_add {
            v4_strides(add, [add_nb1, add_nb2, add_nb3]).filter(|_| an0 == ncols)
        } else {
            Some([0; 3])
        };
        if let (true, Some(x4), Some(d4), Some(m4), Some(a4)) = (ncols % 4 == 0 && ncols > 0, x4, d4, m4, a4) {
            let (an1, an2, an3) = if has_add { (an1, an2, an3) } else { (1, 1, 1) };
            return Some(launch_key(
                rms_norm_mul_v4_key(row_wg(ncols / 4), u32::from(has_add)),
                stream,
                grid,
                &[("x", x), ("mul", mul), ("add", add_buffer), ("dst", dst)],
                &[
                    ("ncols", ncols),
                    ("x_s1", x4[0]),
                    ("x_s2", x4[1]),
                    ("x_s3", x4[2]),
                    ("d_s1", d4[0]),
                    ("d_s2", d4[1]),
                    ("d_s3", d4[2]),
                    ("mul_s1", m4[0]),
                    ("mul_s2", m4[1]),
                    ("mul_s3", m4[2]),
                    ("mul_ne0_4", mn0 / 4),
                    ("mul_ne1", mn1),
                    ("mul_ne2", mn2),
                    ("mul_ne3", mn3),
                    ("add_s1", a4[0]),
                    ("add_s2", a4[1]),
                    ("add_s3", a4[2]),
                    ("add_ne0_4", ncols / 4),
                    ("add_ne1", an1),
                    ("add_ne2", an2),
                    ("add_ne3", an3),
                ],
                &[("eps", eps)],
            ));
        }
        let [x1, x2, x3, d1, d2, d3] = strides([x_nb1, x_nb2, x_nb3, d_nb1, d_nb2, d_nb3])?;
        let [m1, m2, m3, a1, a2, a3] = strides([mul_nb1, mul_nb2, mul_nb3, add_nb1, add_nb2, add_nb3])?;
        Some(launch(
            "rms_norm_mul_4d",
            stream,
            grid,
            &[("x", x), ("mul", mul), ("add", add_buffer), ("dst", dst)],
            &[
                ("ncols", ncols),
                ("x_s1", x1),
                ("x_s2", x2),
                ("x_s3", x3),
                ("d_s1", d1),
                ("d_s2", d2),
                ("d_s3", d3),
                ("mul_s1", m1),
                ("mul_s2", m2),
                ("mul_s3", m3),
                ("mul_ne0", mn0),
                ("mul_ne1", mn1),
                ("mul_ne2", mn2),
                ("mul_ne3", mn3),
                ("has_add", u32::from(has_add)),
                ("add_s1", a1),
                ("add_s2", a2),
                ("add_s3", a3),
                ("add_ne0", an0),
                ("add_ne1", an1),
                ("add_ne2", an2),
                ("add_ne3", an3),
            ],
            &[("eps", eps)],
        ))
    })
}

#[allow(clippy::too_many_arguments)]
pub fn try_softmax_mask(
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
) -> Option<CudaError> {
    route(|| {
        let [ncols, ne1, ne2] = dims([ncols, ne1, ne2])?;
        let grid = fits([ne1, ne2, 1])?;
        let has_mask = !mask.is_null();
        let mask = if has_mask { mask } else { x };
        let m4 = if has_mask { v4_strides(mask, [mask_nb1]) } else { Some([0]) };
        if let (true, Some([x1, x2]), Some([d1, d2]), Some([m1])) =
            (ncols % 4 == 0, v4_strides(x, [x_nb1, x_nb2]), v4_strides(dst, [d_nb1, d_nb2]), m4)
        {
            let n4 = ncols / 4;
            let wg = if ne1.saturating_mul(ne2) >= 256 || n4 <= 32 { 32 } else { 256 };
            return Some(launch_key(
                softmax_v4_key(wg, u32::from(has_mask)),
                stream,
                grid,
                &[("x", x), ("mask", mask), ("dst", dst)],
                &[
                    ("ncols", ncols),
                    ("x_s1", x1),
                    ("x_s2", x2),
                    ("mask_s1", m1),
                    ("mask_s2", 0),
                    ("mask_ne1", ne1),
                    ("mask_ne2", 1),
                    ("d_s1", d1),
                    ("d_s2", d2),
                ],
                &[("scale", scale)],
            ));
        }
        let [x1, x2, m1, d1, d2] = strides([x_nb1, x_nb2, mask_nb1, d_nb1, d_nb2])?;
        Some(launch(
            "softmax_mask",
            stream,
            grid,
            &[("x", x), ("mask", mask), ("dst", dst)],
            &[
                ("ncols", ncols),
                ("has_mask", u32::from(has_mask)),
                ("x_s1", x1),
                ("x_s2", x2),
                ("mask_s1", m1),
                ("mask_s2", 0),
                ("mask_ne1", ne1),
                ("mask_ne2", 1),
                ("d_s1", d1),
                ("d_s2", d2),
            ],
            &[("scale", scale)],
        ))
    })
}

#[allow(clippy::too_many_arguments)]
pub fn try_rope_multi(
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
) -> Option<CudaError> {
    route(|| {
        let [ne0, ne1, ne2, ne3] = dims([ne0, ne1, ne2, ne3])?;
        let [n_dims, sect_0, sect_1, sect_2, sect_3] = dims([n_dims, sect_0, sect_1, sect_2, sect_3])?;
        if n_dims > ne0
            || ne0 % 2 != 0
            || n_dims % 2 != 0
            || sect_0.checked_add(sect_1)?.checked_add(sect_2)?.checked_add(sect_3)? == 0
        {
            return None;
        }
        let [s0, s1, s2, s3, d0, d1, d2, d3] =
            strides([s_nb0, s_nb1, s_nb2, s_nb3, d_nb0, d_nb1, d_nb2, d_nb3])?;
        Some(launch(
            "rope_multi",
            stream,
            fits([ne1, ne2, ne3])?,
            &[("src", src), ("pos", pos.cast()), ("dst", dst)],
            &[
                ("ne0", ne0),
                ("ne2", ne2),
                ("n_dims", n_dims),
                ("imrope", u32::from(is_imrope != 0)),
                ("sect_0", sect_0),
                ("sect_1", sect_1),
                ("sect_2", sect_2),
                ("sect_3", sect_3),
                ("s_nb0", s0),
                ("s_nb1", s1),
                ("s_nb2", s2),
                ("s_nb3", s3),
                ("d_nb0", d0),
                ("d_nb1", d1),
                ("d_nb2", d2),
                ("d_nb3", d3),
            ],
            &[
                ("freq_base", freq_base),
                ("freq_scale", freq_scale),
                ("ext_factor", ext_factor),
                ("attn_factor", attn_factor),
                ("corr0", corr_dim0),
                ("corr1", corr_dim1),
            ],
        ))
    })
}

#[allow(clippy::too_many_arguments)]
pub fn try_unary(x: *const c_void, dst: *mut c_void, n: usize, op: i32, stream: Stream) -> Option<CudaError> {
    route(|| {
        let n = u32::try_from(n).ok()?;
        if !matches!(op, 0..=16 | 64..=68) {
            return None;
        }
        if n % 4 == 0 && (x as usize | dst as usize) % 16 == 0 {
            let n4 = n / 4;
            return Some(launch_key(unary_v4_key(op as u32), stream, stride_grid(n4), &[("x", x), ("dst", dst)], &[("n4", n4)], &[]));
        }
        let grid = groups_1d(n);
        Some(launch(
            "unary",
            stream,
            grid,
            &[("x", x), ("dst", dst), ("g", x), ("bias", x)],
            &[
                ("n", n),
                ("groups_x", grid[0]),
                ("op", op as u32),
                ("gated", 0),
                ("g_width", 0),
                ("add_width", 0),
            ],
            &[],
        ))
    })
}

#[allow(clippy::too_many_arguments)]
pub fn try_unary_mul(
    x: *const c_void,
    g: *const c_void,
    dst: *mut c_void,
    k: usize,
    n: i32,
    op: i32,
    o0: usize,
    o1: usize,
    stream: Stream,
) -> Option<CudaError> {
    route(|| {
        let total = u32::try_from(k).ok()?;
        let ncols = u32::try_from(n).ok()?;
        if total == 0 || ncols == 0 || !matches!(op, 0..=16 | 64..=68) {
            return None;
        }
        let o0 = u32::try_from(o0).ok()?;
        let o1 = u32::try_from(o1).ok()?;
        Some(launch(
            "unary_mul_strided",
            stream,
            [total.div_ceil(256).min(65535), 1, 1],
            &[("x", x), ("g", g), ("dst", dst)],
            &[("total", total), ("ncols", ncols), ("op", op as u32), ("o0", o0), ("o1", o1)],
            &[],
        ))
    })
}

#[allow(clippy::too_many_arguments)]
pub fn try_glu(
    a: *const c_void,
    b: *const c_void,
    dst: *mut c_void,
    n: usize,
    op: i32,
    stream: Stream,
) -> Option<CudaError> {
    route(|| {
        let n = u32::try_from(n).ok()?;
        if !matches!(op, 0..=2 | 4 | 5) {
            return None;
        }
        if n % 4 == 0 && (a as usize | b as usize | dst as usize) % 16 == 0 {
            let n4 = n / 4;
            return Some(launch_key(
                glu_v4_key(op as u32),
                stream,
                stride_grid(n4),
                &[("a", a), ("b", b), ("dst", dst)],
                &[("n4", n4)],
                &[],
            ));
        }
        let grid = groups_1d(n);
        Some(launch(
            "glu",
            stream,
            grid,
            &[("a", a), ("b", b), ("dst", dst)],
            &[("n", n), ("groups_x", grid[0]), ("op", op as u32)],
            &[],
        ))
    })
}

#[allow(clippy::too_many_arguments)]
pub fn try_binary(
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
) -> Option<CudaError> {
    route(|| {
        let [ne0, ne1, ne2, ne3] = dims([ne0, ne1, ne2, ne3])?;
        let total = ne0.checked_mul(ne1)?.checked_mul(ne2)?.checked_mul(ne3)?;
        if !matches!(op, 0..=3) {
            return None;
        }
        if total == 0 {
            return Some(0);
        }
        let [b_ne0, b_ne1, b_ne2, b_ne3] = dims([b_ne0, b_ne1, b_ne2, b_ne3])?;
        if total > 0 && [b_ne0, b_ne1, b_ne2, b_ne3].contains(&0) {
            return None;
        }
        let ne0_4 = ne0 / 4;
        let rows = ne1.saturating_mul(ne2).saturating_mul(ne3);
        if ne0 % 4 == 0
            && b_ne0 == ne0
            && a_nb0 == 4
            && b_nb0 == 4
            && d_nb0 == 4
            && ne2 <= 65535
            && ne3 <= 65535
            && (rows >= 16 || ne0_4 <= 4096)
        {
            if let (Some([a1, a2, a3]), Some([b1, b2, b3]), Some([d1, d2, d3])) = (
                v4_strides(a, [a_nb1, a_nb2, a_nb3]),
                v4_strides(b, [b_nb1, b_nb2, b_nb3]),
                v4_strides(dst, [d_nb1, d_nb2, d_nb3]),
            ) {
                return Some(launch_key(
                    binary_v4_key(op as u32, if ne0_4 <= 32 { 32 } else { 256 }),
                    stream,
                    [ne1, ne2, ne3],
                    &[("a", a), ("b", b), ("dst", dst)],
                    &[
                        ("ne0_4", ne0_4),
                        ("b_ne0_4", b_ne0 / 4),
                        ("b_ne1", b_ne1),
                        ("b_ne2", b_ne2),
                        ("b_ne3", b_ne3),
                        ("a_s1", a1),
                        ("a_s2", a2),
                        ("a_s3", a3),
                        ("b_s1", b1),
                        ("b_s2", b2),
                        ("b_s3", b3),
                        ("d_s1", d1),
                        ("d_s2", d2),
                        ("d_s3", d3),
                    ],
                    &[],
                ));
            }
        }
        let [a0, a1, a2, a3] = strides([a_nb0, a_nb1, a_nb2, a_nb3])?;
        let [b0, b1, b2, b3] = strides([b_nb0, b_nb1, b_nb2, b_nb3])?;
        let [d0, d1, d2, d3] = strides([d_nb0, d_nb1, d_nb2, d_nb3])?;
        Some(launch(
            "binary_4d",
            stream,
            [total.div_ceil(256).min(65535), 1, 1],
            &[("a", a), ("b", b), ("dst", dst)],
            &[
                ("op", op as u32),
                ("total", total),
                ("ne0", ne0),
                ("ne1", ne1),
                ("ne2", ne2),
                ("b_ne0", b_ne0),
                ("b_ne1", b_ne1),
                ("b_ne2", b_ne2),
                ("b_ne3", b_ne3),
                ("a_s0", a0),
                ("a_s1", a1),
                ("a_s2", a2),
                ("a_s3", a3),
                ("b_s0", b0),
                ("b_s1", b1),
                ("b_s2", b2),
                ("b_s3", b3),
                ("d_s0", d0),
                ("d_s1", d1),
                ("d_s2", d2),
                ("d_s3", d3),
            ],
            &[],
        ))
    })
}

#[allow(clippy::too_many_arguments)]
pub fn try_ssm_conv(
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
) -> Option<CudaError> {
    route(|| {
        let [d_conv, d_inner, n_tokens, n_seqs] = dims([d_conv, d_inner, n_tokens, n_seqs])?;
        let [s0, s1, s2, w1, d0, d1, d2] = strides([s_nb0, s_nb1, s_nb2, w_nb1, d_nb0, d_nb1, d_nb2])?;
        if d_conv == 4 && n_tokens >= 4 && s0 == 1 && d0 == 1 {
            return Some(launch_key(
                ssm_conv_batched_key(u32::from(apply_silu != 0)),
                stream,
                fits([d_inner.div_ceil(32), n_tokens.div_ceil(32), n_seqs])?,
                &[("src", src0), ("w", weight), ("dst", dst)],
                &[
                    ("d_conv", d_conv),
                    ("d_inner", d_inner),
                    ("n_tokens", n_tokens),
                    ("s_nb0", s0),
                    ("s_nb1", s1),
                    ("s_nb2", s2),
                    ("w_nb1", w1),
                    ("d_nb0", d0),
                    ("d_nb1", d1),
                    ("d_nb2", d2),
                ],
                &[],
            ));
        }
        Some(launch(
            "ssm_conv",
            stream,
            fits([d_inner.div_ceil(128), n_tokens, n_seqs])?,
            &[("src", src0), ("w", weight), ("dst", dst)],
            &[
                ("d_conv", d_conv),
                ("d_inner", d_inner),
                ("silu", u32::from(apply_silu != 0)),
                ("s_nb0", s0),
                ("s_nb1", s1),
                ("s_nb2", s2),
                ("w_nb1", w1),
                ("d_nb0", d0),
                ("d_nb1", d1),
                ("d_nb2", d2),
            ],
            &[],
        ))
    })
}

#[allow(clippy::too_many_arguments)]
pub fn try_gated_delta_net(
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
) -> Option<CudaError> {
    if !state_cache.is_null() {
        // SAFETY: the caller's pointers, as for the legacy kernel.
        return unsafe {
            decode::try_gated_delta_net_state_cache(
                q,
                k,
                v,
                g,
                b,
                dst,
                sv,
                h,
                n_tokens,
                n_seqs,
                gate_g,
                q_heads,
                k_heads,
                q_h_elems,
                q_t_elems,
                q_s_elems,
                k_h_elems,
                k_t_elems,
                k_s_elems,
                v_h_elems,
                v_t_elems,
                v_s_elems,
                state_checkpoints,
                state_cache,
                state_read_rows,
                state_write_rows,
                state_row_stride,
                stream,
            )
        };
    }
    route(|| {
        let [sv, h, n_tokens, n_seqs, gate_g, q_heads, k_heads] =
            dims([sv, h, n_tokens, n_seqs, gate_g, q_heads, k_heads])?;
        if sv == 0
            || sv % 32 != 0
            || sv > 256
            || q_heads == 0
            || k_heads == 0
            || (gate_g != 1 && gate_g != sv)
        {
            return None;
        }
        let q_h = u32::try_from(q_h_elems).ok()?;
        let q_t = u32::try_from(q_t_elems).ok()?;
        let q_s = u32::try_from(q_s_elems).ok()?;
        let k_h = u32::try_from(k_h_elems).ok()?;
        let k_t = u32::try_from(k_t_elems).ok()?;
        let k_s = u32::try_from(k_s_elems).ok()?;
        let v_h = u32::try_from(v_h_elems).ok()?;
        let v_t = u32::try_from(v_t_elems).ok()?;
        let v_s = u32::try_from(v_s_elems).ok()?;
        let v4 = sv == 128
            && (q_h | q_t | q_s | k_h | k_t | k_s) % 4 == 0
            && (q as usize | k as usize | s as usize | dst as usize) % 16 == 0;
        let ck = state_checkpoints != 0;
        let key = match (v4, gate_g == 1, g as usize % 16 == 0) {
            (true, true, _) => {
                gdn_key(if ck { "gated_delta_net_v4_checkpoints" } else { "gated_delta_net_v4" }, Some(1))
            }
            (true, false, true) => gdn_key(
                if ck { "gated_delta_net_v4_vecg_checkpoints" } else { "gated_delta_net_v4_vecg" },
                None,
            ),
            (true, false, false) => {
                gdn_key(if ck { "gated_delta_net_v4_checkpoints" } else { "gated_delta_net_v4" }, Some(2))
            }
            (false, _, _) => gdn_key(if ck { "gated_delta_net_checkpoints" } else { "gated_delta_net" }, None),
        };
        Some(launch_key(
            key,
            stream,
            fits([sv.div_ceil(4), h, n_seqs])?,
            &[
                ("q", q),
                ("k", k),
                ("v", v),
                ("g", g),
                ("g4", g),
                ("beta", b),
                ("state", s),
                ("dst", dst),
                ("q4", q),
                ("k4", k),
                ("state4", s),
                ("dst4", dst),
            ],
            &[
                ("sv", sv),
                ("h", h),
                ("n_tokens", n_tokens),
                ("n_seqs", n_seqs),
                ("gate_g", gate_g),
                ("q_heads", q_heads),
                ("k_heads", k_heads),
                ("q_h", q_h),
                ("q_t", q_t),
                ("q_s", q_s),
                ("k_h", k_h),
                ("k_t", k_t),
                ("k_s", k_s),
                ("v_h", v_h),
                ("v_t", v_t),
                ("v_s", v_s),
            ],
            &[],
        ))
    })
}

#[allow(clippy::too_many_arguments)]
pub fn ssm_conv_legacy(
    src0: *const f32,
    src1: *const f32,
    dst: *mut f32,
    d_conv: u32,
    d_inner: u32,
    n_tokens: u32,
    n_seqs: u32,
    src0_token_stride: u32,
    src0_seq_stride: u32,
    src1_inner_stride: u32,
    dst_token_stride: u32,
    dst_seq_stride: u32,
    apply_silu: u32,
    stream: Stream,
) -> CudaError {
    if d_conv == 0 || d_inner == 0 || n_seqs == 0 {
        return 0;
    }
    launch(
        "ssm_conv",
        stream,
        [d_inner.div_ceil(128), n_tokens, n_seqs],
        &[("src", src0.cast()), ("w", src1.cast()), ("dst", dst.cast())],
        &[
            ("d_conv", d_conv),
            ("d_inner", d_inner),
            ("silu", u32::from(apply_silu != 0)),
            ("s_nb0", src0_token_stride),
            ("s_nb1", 1),
            ("s_nb2", src0_seq_stride),
            ("w_nb1", src1_inner_stride),
            ("d_nb0", 1),
            ("d_nb1", dst_token_stride),
            ("d_nb2", dst_seq_stride),
        ],
        &[],
    )
}

#[allow(clippy::too_many_arguments)]
pub fn gated_delta_net_legacy(
    q: *const f32,
    k: *const f32,
    v: *const f32,
    g: *const f32,
    beta: *const f32,
    state: *const f32,
    dst: *mut f32,
    sv: u32,
    h: u32,
    n_tokens: u32,
    n_seqs: u32,
    sq1: u32,
    sq2: u32,
    sq3: u32,
    sv1: u32,
    sv2: u32,
    sv3: u32,
    sb1: u32,
    sb2: u32,
    sb3: u32,
    neqk1: u32,
    rq3: u32,
    kda: u32,
    stream: Stream,
) -> CudaError {
    if sv == 0 || h == 0 || n_seqs == 0 {
        return 0;
    }
    if neqk1 == 0 || h % neqk1 != 0 || rq3 == 0 {
        return 1;
    }
    launch(
        "gdn_legacy",
        stream,
        [sv.div_ceil(4), h, n_seqs],
        &[
            ("q", q.cast()),
            ("k", k.cast()),
            ("v", v.cast()),
            ("g", g.cast()),
            ("beta", beta.cast()),
            ("state", state.cast()),
            ("dst", dst.cast()),
        ],
        &[
            ("sv", sv),
            ("h", h),
            ("n_tokens", n_tokens),
            ("n_seqs", n_seqs),
            ("sq1", sq1),
            ("sq2", sq2),
            ("sq3", sq3),
            ("sv1", sv1),
            ("sv2", sv2),
            ("sv3", sv3),
            ("sb1", sb1),
            ("sb2", sb2),
            ("sb3", sb3),
            ("neqk1", neqk1),
            ("rq3", rq3),
            ("kda", kda),
        ],
        &[],
    )
}
