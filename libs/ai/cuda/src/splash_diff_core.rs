//! Diffusion core kernels compiled from Splash into the CUDA primary context:
//! f32/f16/bf16 conversions, precise elementwise ops, row and plane
//! broadcasts, gated residuals, AdaLN, DyT, Snake, strided copies, the GLU
//! splits, LayerNorm and RMS norm variants, RoPE and the 1-D audio kernels.
//!
//! Every entry point keeps the signature, the arithmetic and the status
//! codes of the CUDA C++ function it replaced: 0 for empty work, 1
//! (`cudaErrorInvalidValue`) for the arguments that one rejected.
#![allow(clippy::too_many_arguments)]
use crate::ptx_driver::{current_device_ordinal, stream_is_capturing, PtxDevice, PtxModule};
use crate::ptx_library::Library;
use crate::{cudaError_t, cudaStream_t};
use std::cell::RefCell;
use std::collections::{hash_map::Entry, HashMap};
use std::sync::{Arc, Mutex, OnceLock};

pub const DIFF_CORE_SOURCES: &[(&str, &str)] = &[
    ("kernels/splash/diff_elem.splash", include_str!("../kernels/splash/diff_elem.splash")),
    ("kernels/splash/diff_norm_rope.splash", include_str!("../kernels/splash/diff_norm_rope.splash")),
];

thread_local! {
    static COMPILER: RefCell<Option<Library>> = const { RefCell::new(None) };
}

pub type Constants = &'static [(&'static str, u32)];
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
                *compiler = Some(Library::new(DIFF_CORE_SOURCES)?);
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
            eprintln!("Splash CUDA diffusion: {error}");
            error.split_once("CUDA ").and_then(|(_, s)| s.split_whitespace().next()?.parse().ok()).unwrap_or(999)
        }
    }
}

const OPS: [Constants; 14] = [
    &[("op", 0)], &[("op", 1)], &[("op", 2)], &[("op", 3)], &[("op", 4)], &[("op", 5)], &[("op", 6)],
    &[("op", 7)], &[("op", 8)], &[("op", 9)], &[("op", 10)], &[("op", 11)], &[("op", 12)], &[("op", 13)],
];
const OUT_KIND: [Constants; 3] = [&[("out_kind", 0)], &[("out_kind", 1)], &[("out_kind", 2)]];

/// The RMS norm kind with the workgroup size its CUDA kernel was launched with.
fn rms_key(kind: u32, wg: u32) -> Constants {
    match (kind, wg) {
        (0, 32) => &[("kind", 0), ("workgroup_size", 32)],
        (0, _) => &[("kind", 0), ("workgroup_size", 256)],
        (1, 256) => &[("kind", 1), ("workgroup_size", 256)],
        (1, _) => &[("kind", 1), ("workgroup_size", 1024)],
        (2, 32) => &[("kind", 2), ("workgroup_size", 32)],
        (2, _) => &[("kind", 2), ("workgroup_size", 128)],
        (3, _) => &[("kind", 3), ("workgroup_size", 256)],
        _ => &[("kind", 4), ("workgroup_size", 256)],
    }
}

fn rope_key(mode: u32, wide: bool) -> Constants {
    const KEYS: [[Constants; 2]; 6] = [
        [&[("mode", 0), ("workgroup_size", 32)], &[("mode", 0), ("workgroup_size", 128)]],
        [&[("mode", 1), ("workgroup_size", 32)], &[("mode", 1), ("workgroup_size", 128)]],
        [&[("mode", 2), ("workgroup_size", 64)], &[("mode", 2), ("workgroup_size", 128)]],
        [&[("mode", 3), ("workgroup_size", 64)], &[("mode", 3), ("workgroup_size", 128)]],
        [&[("mode", 4), ("workgroup_size", 64)], &[("mode", 4), ("workgroup_size", 128)]],
        [&[("mode", 5), ("workgroup_size", 64)], &[("mode", 5), ("workgroup_size", 128)]],
    ];
    KEYS[mode as usize][usize::from(wide)]
}

/// The widest row a `_cached` norm keeps in shared memory.
const CACHED_COLS: u32 = 3072;

/// Every specialization the entry points launch.
/// dwconv1d's baked tap counts; the last runs the uniform k.
const DW_TAPS: [Constants; 4] = [&[("taps", 3)], &[("taps", 5)], &[("taps", 7)], &[("taps", 0)]];

pub fn diff_core_variants() -> Vec<(&'static str, Constants)> {
    let mut v: Vec<(&'static str, Constants)> = Vec::new();
    v.extend(OPS[..8].iter().map(|&c| ("diff_unary", c)));
    v.extend(OPS[..4].iter().map(|&c| ("diff_binary", c)));
    v.push(("diff_f16_to_f32", &[]));
    v.extend(OPS.iter().map(|&c| ("diff_bcast", c)));
    v.extend(OPS[..3].iter().map(|&c| ("diff_copy", c)));
    v.extend(OPS[..6].iter().map(|&c| ("diff_glu", c)));
    for name in ["diff_layer_norm", "diff_layer_norm_cached"] {
        v.extend(OUT_KIND.iter().map(|&c| (name, c)));
    }
    v.push(("diff_layer_norm_pytorch", &[]));
    for (kind, wg) in [(0, 32), (0, 256), (1, 256), (1, 1024), (2, 32), (2, 128), (3, 256), (4, 256)] {
        v.push(("diff_rms_norm", rms_key(kind, wg)));
    }
    for (kind, wg) in [(3, 256), (4, 256)] {
        v.push(("diff_rms_norm_cached", rms_key(kind, wg)));
    }
    for mode in 0..6 {
        v.extend([false, true].map(|wide| ("diff_rope", rope_key(mode, wide))));
    }
    v.extend(DW_TAPS.iter().map(|&c| ("diff_dwconv1d", c)));
    v.extend([("diff_tconv_stitch", &[] as Constants), ("diff_alias_snake", &[])]);
    v
}

/// Compiles and loads every kernel these entry points launch, so a CUDA
/// graph capture on `ordinal` never compiles.
pub fn preload_diff_core(ordinal: i32) -> Result<(), String> {
    let cache = device(ordinal)?;
    for (name, constants) in diff_core_variants() {
        cache.module(name, constants, std::ptr::null_mut())?;
    }
    Ok(())
}

type Bufs<'a> = &'a [(&'a str, u64)];

fn launch(name: &'static str, constants: Constants, stream: cudaStream_t, grid: [u32; 3], buffers: Bufs,
          ints: &[(&str, u32)], floats: &[(&str, f32)]) -> cudaError_t {
    if buffers.iter().any(|b| b.1 == 0) {
        return 1;
    }
    status((|| {
        let cache = device(current_device_ordinal()?)?;
        let module = cache.module(name, constants, stream)?;
        let mut args = module.args();
        for &(key, address) in buffers {
            args = args.buffer(key, address);
        }
        for &(key, value) in ints {
            args = args.u32(key, value);
        }
        for &(key, value) in floats {
            args = args.f32(key, value);
        }
        unsafe { module.launch(&args, grid, stream) }
    })())
}

fn a16<T>(p: *const T) -> bool {
    p as usize & 15 == 0
}
fn a8<T>(p: *const T) -> bool {
    p as usize & 7 == 0
}

/// `n` elements, one per thread, or quads (plus the tail) when `vec4`.
fn flat(name: &'static str, op: Constants, n: u32, vec4: bool, buffers: Bufs, stream: cudaStream_t) -> cudaError_t {
    if n == 0 {
        return 0;
    }
    let units = if vec4 { n / 4 + n % 4 } else { n };
    launch(name, op, stream, [units.div_ceil(256), 1, 1], buffers, &[("n", n), ("vec4", u32::from(vec4))], &[])
}

/// Columns on x with rows looped on y, or flat over rows * cols for short rows.
fn rows_grid(rows: u32, cols: u32) -> ([u32; 3], u32) {
    let total = u64::from(rows) * u64::from(cols);
    if cols < 256 && total <= u64::from(u32::MAX - 255) {
        ([(total as u32).div_ceil(256), 1, 1], 1)
    } else {
        ([cols.div_ceil(256), rows.min(65535), 1], 0)
    }
}

/// A `Rows` kernel over (rows, cols elements); `cols` in quads when `vec4`.
fn rows(name: &'static str, constants: Constants, rows: u32, cols: u32, vec4: bool, buffers: Bufs,
        ints: &[(&str, u32)], floats: &[(&str, f32)], stream: cudaStream_t) -> cudaError_t {
    if rows == 0 || cols == 0 {
        return 0;
    }
    let units = if vec4 { cols / 4 } else { cols };
    let (grid, flat) = rows_grid(rows, units);
    let mut all = vec![("rows", rows), ("cols", units), ("flat", flat), ("vec4", u32::from(vec4))];
    all.extend_from_slice(ints);
    launch(name, constants, stream, grid, buffers, &all, floats)
}

// ---- unary and binary --------------------------------------------------------

unsafe fn unary_f32(op: usize, input: *const f32, output: *mut f32, n: u32, stream: cudaStream_t) -> cudaError_t {
    let (x, y) = (input as u64, output as u64);
    flat("diff_unary", OPS[op], n, a16(input) && a16(output),
         &[("x", x), ("x4", x), ("y", y), ("y4", y)], stream)
}

unsafe fn unary_16(op: usize, input: *const f32, output: *mut u16, n: u32, stream: cudaStream_t) -> cudaError_t {
    let (x, h) = (input as u64, output as u64);
    flat("diff_unary", OPS[op], n, a16(input) && a8(output),
         &[("x", x), ("x4", x), ("h", h), ("h4", h)], stream)
}

unsafe fn binary(op: usize, left: *const f32, right: *const f32, output: *mut f32, n: u32, stream: cudaStream_t) -> cudaError_t {
    let (a, b, y) = (left as u64, right as u64, output as u64);
    flat("diff_binary", OPS[op], n, a16(left) && a16(right) && a16(output),
         &[("a", a), ("a4", a), ("b", b), ("b4", b), ("y", y), ("y4", y)], stream)
}

pub unsafe fn bf16_round_f32(input: *const f32, output: *mut f32, n: u32, stream: cudaStream_t) -> cudaError_t {
    unsafe { unary_f32(0, input, output, n, stream) }
}
pub unsafe fn gelu_f32_precise(input: *const f32, output: *mut f32, n: u32, stream: cudaStream_t) -> cudaError_t {
    unsafe { unary_f32(1, input, output, n, stream) }
}
pub unsafe fn gelu_erf_f32(input: *const f32, output: *mut f32, total: u32, stream: cudaStream_t) -> cudaError_t {
    unsafe { unary_f32(2, input, output, total, stream) }
}
pub unsafe fn silu_f32_precise(input: *const f32, output: *mut f32, n: u32, stream: cudaStream_t) -> cudaError_t {
    unsafe { unary_f32(3, input, output, n, stream) }
}
pub unsafe fn f32_to_f16(input: *const f32, output: *mut u16, n: u32, stream: cudaStream_t) -> cudaError_t {
    unsafe { unary_16(4, input, output, n, stream) }
}
pub unsafe fn f32_to_bf16_rn(input: *const f32, output: *mut u16, n: u32, stream: cudaStream_t) -> cudaError_t {
    unsafe { unary_16(5, input, output, n, stream) }
}
pub unsafe fn f32_to_bf16_rn_f16(input: *const f32, output: *mut u16, n: u32, stream: cudaStream_t) -> cudaError_t {
    unsafe { unary_16(6, input, output, n, stream) }
}
pub unsafe fn f32_to_bf16_trunc_f16(src: *const f32, dst: *mut u16, count: u32, stream: cudaStream_t) -> cudaError_t {
    unsafe { unary_16(7, src, dst, count, stream) }
}

pub unsafe fn add_f32_precise(left: *const f32, right: *const f32, output: *mut f32, n: u32, stream: cudaStream_t) -> cudaError_t {
    unsafe { binary(0, left, right, output, n, stream) }
}
pub unsafe fn add_bf16_f32(left: *const f32, right: *const f32, output: *mut f32, n: u32, stream: cudaStream_t) -> cudaError_t {
    unsafe { binary(1, left, right, output, n, stream) }
}
pub unsafe fn mul_f32_precise(left: *const f32, right: *const f32, output: *mut f32, n: u32, stream: cudaStream_t) -> cudaError_t {
    unsafe { binary(2, left, right, output, n, stream) }
}
pub unsafe fn silu_round_mul_round_bf16_f32(gate: *const f32, up: *const f32, output: *mut f32, n: u32, stream: cudaStream_t) -> cudaError_t {
    unsafe { binary(3, gate, up, output, n, stream) }
}

pub unsafe fn f16_to_f32_precise(input: *const u16, output: *mut f32, n: u32, stream: cudaStream_t) -> cudaError_t {
    let (h, y) = (input as u64, output as u64);
    flat("diff_f16_to_f32", &[], n, a8(input) && a16(output), &[("h", h), ("h4", h), ("y", y), ("y4", y)], stream)
}

// ---- row broadcasts -------------------------------------------------------------

/// A `diff_bcast` op: `a`/`b` row tensors, `v`/`w` column vectors, `y` out.
unsafe fn bcast(op: usize, rows_: u32, cols: u32, a: u64, b: u64, v: u64, w: u64, y: u64, stream: cudaStream_t) -> cudaError_t {
    let vec4 = cols % 4 == 0 && [a, b, v, w, y].iter().all(|&p| p & 15 == 0);
    rows("diff_bcast", OPS[op], rows_, cols, vec4,
         &[("a", a), ("a4", a), ("b", b), ("b4", b), ("v", v), ("v4", v), ("w", w), ("w4", w), ("y", y), ("y4", y)],
         &[], &[], stream)
}

pub unsafe fn add_rows_vec_f32(input: *const f32, vec: *const f32, output: *mut f32, row_count: u32, cols: u32, stream: cudaStream_t) -> cudaError_t {
    let (a, v) = (input as u64, vec as u64);
    unsafe { bcast(0, row_count, cols, a, a, v, v, output as u64, stream) }
}
pub unsafe fn add_cols_broadcast_f32(x: *const f32, bias: *const f32, out: *mut f32, rows: u32, cols: u32, stream: cudaStream_t) -> cudaError_t {
    unsafe { add_rows_vec_f32(x, bias, out, rows, cols, stream) }
}
pub unsafe fn mul_rows_vec_f32(input: *const f32, vec: *const f32, output: *mut f32, row_count: u32, cols: u32, stream: cudaStream_t) -> cudaError_t {
    let (a, v) = (input as u64, vec as u64);
    unsafe { bcast(1, row_count, cols, a, a, v, v, output as u64, stream) }
}
pub unsafe fn gated_residual_vec_f32(residual: *const f32, update: *const f32, gate: *const f32, output: *mut f32,
                                     row_count: u32, cols: u32, stream: cudaStream_t) -> cudaError_t {
    let g = gate as u64;
    unsafe { bcast(2, row_count, cols, residual as u64, update as u64, g, g, output as u64, stream) }
}
pub unsafe fn gated_residual_vec_round_bf16_f32(residual: *const f32, update: *const f32, gate: *const f32, output: *mut f32,
                                                row_count: u32, cols: u32, stream: cudaStream_t) -> cudaError_t {
    let g = gate as u64;
    unsafe { bcast(3, row_count, cols, residual as u64, update as u64, g, g, output as u64, stream) }
}
pub unsafe fn gated_residual_round_add_bf16_f32(h: *const f32, update: *const f32, gate: *const f32, output: *mut f32,
                                                row_count: u32, cols: u32, stream: cudaStream_t) -> cudaError_t {
    let g = gate as u64;
    unsafe { bcast(4, row_count, cols, h as u64, update as u64, g, g, output as u64, stream) }
}
pub unsafe fn adaln_mod_f32(normed: *const f32, mods_scale: *const f32, mods_shift: *const f32, output: *mut f32,
                            row_count: u32, cols: u32, stream: cudaStream_t) -> cudaError_t {
    let a = normed as u64;
    unsafe { bcast(5, row_count, cols, a, a, mods_scale as u64, mods_shift as u64, output as u64, stream) }
}
pub unsafe fn snake_rows_f32(input: *const f32, alpha: *const f32, inv_beta: *const f32, output: *mut f32,
                             rows: u32, cols: u32, stream: cudaStream_t) -> cudaError_t {
    let a = input as u64;
    unsafe { bcast(7, rows, cols, a, a, alpha as u64, inv_beta as u64, output as u64, stream) }
}
pub unsafe fn snake_cols_f32(input: *const f32, alpha: *const f32, output: *mut f32, row_count: u32, cols: u32, stream: cudaStream_t) -> cudaError_t {
    let (a, v) = (input as u64, alpha as u64);
    unsafe { bcast(8, row_count, cols, a, a, v, v, output as u64, stream) }
}

pub unsafe fn dyt_f32(input: *const f32, gamma: *const f32, beta: *const f32, output: *mut f32,
                      group_rows: u32, width: u32, alpha: f32, stream: cudaStream_t) -> cudaError_t {
    let (a, v, w, y) = (input as u64, gamma as u64, beta as u64, output as u64);
    let vec4 = width % 4 == 0 && [a, v, w, y].iter().all(|&p| p & 15 == 0);
    rows("diff_bcast", OPS[6], group_rows, width, vec4,
         &[("a", a), ("a4", a), ("v", v), ("v4", v), ("w", w), ("w4", w), ("y", y), ("y4", y)],
         &[], &[("alpha", alpha)], stream)
}

/// data[c][p] += vec[c] over `channels` planes of `plane` values.
pub unsafe fn add_planes_vec_f32(data: *mut f32, vec: *const f32, plane: u32, channels: u32, stream: cudaStream_t) -> cudaError_t {
    let (a, v) = (data as u64, vec as u64);
    let vec4 = plane % 4 == 0 && a16(data);
    rows("diff_bcast", OPS[9], channels, plane, vec4, &[("a", a), ("a4", a), ("v", v), ("y", a), ("y4", a)], &[], &[], stream)
}

pub unsafe fn gated_residual_indexed_f32(residual: *const f32, update: *const f32, table: *const f32, idx: *const u32,
                                         output: *mut f32, rows_: u32, cols: u32, table_stride: u32, gate_off: u32,
                                         stream: cudaStream_t) -> cudaError_t {
    let (a, b, v, y) = (residual as u64, update as u64, table as u64, output as u64);
    let vec4 = cols % 4 == 0 && table_stride % 4 == 0 && gate_off % 4 == 0 && [a, b, v, y].iter().all(|&p| p & 15 == 0);
    rows("diff_bcast", OPS[10], rows_, cols, vec4,
         &[("a", a), ("a4", a), ("b", b), ("b4", b), ("v", v), ("v4", v), ("idx", idx as u64), ("y", y), ("y4", y)],
         &[("table_stride", table_stride), ("table_off", gate_off)], &[], stream)
}

/// out = f32(input) + bias per column (f16 in, f32 out).
pub unsafe fn f16_bias_to_f32(input: *const u16, bias: *const f32, output: *mut f32, row_count: u32, cols: u32, stream: cudaStream_t) -> cudaError_t {
    let (h, v, y) = (input as u64, bias as u64, output as u64);
    let vec4 = cols % 4 == 0 && a8(input) && a16(bias) && a16(output);
    rows("diff_bcast", OPS[11], row_count, cols, vec4, &[("h", h), ("h4", h), ("v", v), ("v4", v), ("y", y), ("y4", y)],
         &[], &[], stream)
}

pub unsafe fn f16_bias_inplace(data: *mut u16, bias: *const f32, row_count: u32, cols: u32, stream: cudaStream_t) -> cudaError_t {
    let (h, v) = (data as u64, bias as u64);
    let vec4 = cols % 4 == 0 && a8(data) && a16(bias);
    rows("diff_bcast", OPS[12], row_count, cols, vec4,
         &[("h", h), ("h4", h), ("v", v), ("v4", v), ("y16", h), ("y16x4", h)], &[], &[], stream)
}

/// Tanh GELU on f16 storage with an optional f32 column bias.
pub unsafe fn gelu_f16(input: *const u16, bias: *const f32, output: *mut u16, row_count: u32, cols: u32, stream: cudaStream_t) -> cudaError_t {
    let (h, y) = (input as u64, output as u64);
    let has_bias = !bias.is_null();
    let v = if has_bias { bias as u64 } else { h };
    let vec4 = cols % 4 == 0 && a8(input) && a8(output) && (!has_bias || a16(bias));
    rows("diff_bcast", OPS[13], row_count, cols, vec4,
         &[("h", h), ("h4", h), ("v", v), ("v4", v), ("y16", y), ("y16x4", y)],
         &[("has_bias", u32::from(has_bias))], &[], stream)
}

// ---- strided copies -----------------------------------------------------------

pub unsafe fn copy_submatrix_f32(src: *const f32, dst: *mut f32, src_stride: u32, dst_stride: u32, row_count: u32, cols: u32,
                                 stream: cudaStream_t) -> cudaError_t {
    let (s, d) = (src as u64, dst as u64);
    let vec4 = cols % 4 == 0 && src_stride % 4 == 0 && dst_stride % 4 == 0 && a16(src) && a16(dst);
    let q = if vec4 { 4 } else { 1 };
    rows("diff_copy", OPS[0], row_count, cols, vec4, &[("src", s), ("src4", s), ("y", d), ("y4", d)],
         &[("src_stride", src_stride / q), ("dst_stride", dst_stride / q)], &[], stream)
}

pub unsafe fn bf16_slab_to_f32(input: *const u16, output: *mut f32, rows_: u32, in_stride: u32, col_off: u32, cols: u32,
                               stream: cudaStream_t) -> cudaError_t {
    if u64::from(col_off) + u64::from(cols) > u64::from(in_stride) && rows_ > 0 {
        return 1;
    }
    let total = u64::from(rows_) * u64::from(cols);
    if total == 0 || total > u64::from(u32::MAX) {
        return if total == 0 { 0 } else { 1 };
    }
    // A null slab would otherwise reach the kernel as the offset alone.
    if input.is_null() {
        return 1;
    }
    let s = input.wrapping_add(col_off as usize);
    let y = output as u64;
    let vec4 = cols % 4 == 0 && in_stride % 4 == 0 && a8(s) && a16(output);
    let q = if vec4 { 4 } else { 1 };
    rows("diff_copy", OPS[1], rows_, cols, vec4, &[("s16", s as u64), ("s16x4", s as u64), ("y", y), ("y4", y)],
         &[("src_stride", in_stride / q), ("dst_stride", cols / q)], &[], stream)
}

pub unsafe fn concat_f32rn_bf16(a: *const f32, b: *const u16, output: *mut u16, rows_: u32, a_cols: u32, b_cols: u32,
                                stream: cudaStream_t) -> cudaError_t {
    let out_cols = u64::from(a_cols) + u64::from(b_cols);
    let total = u64::from(rows_) * out_cols;
    if total == 0 || total > u64::from(u32::MAX) {
        return if total == 0 { 0 } else { 1 };
    }
    let out_cols = out_cols as u32;
    let (s, b16, y) = (a as u64, b as u64, output as u64);
    let vec4 = a_cols % 4 == 0 && b_cols % 4 == 0 && a16(a) && a8(b) && a8(output);
    let q = if vec4 { 4 } else { 1 };
    rows("diff_copy", OPS[2], rows_, out_cols, vec4,
         &[("src", s), ("src4", s), ("b16", b16), ("b16x4", b16), ("y16", y), ("y16x4", y)],
         &[("dst_stride", out_cols / q), ("a_cols", a_cols)], &[], stream)
}

// ---- GLU splits ----------------------------------------------------------------

/// out[r, c] = f(in[r, c], in[r, n + c]) over (rows, n), `in_stride` elements per input row.
unsafe fn glu(op: usize, input: u64, output: u64, rows_: u32, in_stride: u32, n: u32, wide: bool, stream: cudaStream_t) -> cudaError_t {
    let (in_align, out_align) = if wide { (15, 15) } else { (7, 7) };
    let vec4 = n % 4 == 0 && in_stride % 4 == 0 && input & in_align == 0 && output & out_align == 0;
    rows("diff_glu", OPS[op], rows_, n, vec4,
         &[("x", input), ("x4", input), ("x16", input), ("x16x4", input),
           ("y", output), ("y4", output), ("y16", output), ("y16x4", output)],
         &[("in_stride", in_stride), ("half_n", n)], &[], stream)
}

/// rows * n as u32, or the status for an empty (0) or oversized (1) product.
fn checked_total(rows: u32, n: u32) -> Result<u32, cudaError_t> {
    let total = u64::from(rows) * u64::from(n);
    if total == 0 {
        Err(0)
    } else if total > u64::from(u32::MAX) {
        Err(1)
    } else {
        Ok(total as u32)
    }
}

/// checked_total for a (rows, 2n) GLU input: also 1 when 2n overflows u32.
fn checked_glu(rows: u32, n: u32) -> Result<u32, cudaError_t> {
    let total = checked_total(rows, n)?;
    if n > u32::MAX / 2 {
        return Err(1);
    }
    Ok(total)
}

/// Value-first SwiGLU on (rows, 2n): out = x[r, c] * silu(x[r, n + c]).
pub unsafe fn swiglu_value_gate_f32(input: *const f32, output: *mut f32, rows_: u32, n: u32, stream: cudaStream_t) -> cudaError_t {
    if let Err(code) = checked_glu(rows_, n) {
        return code;
    }
    let _profile = crate::launch_profile::Guard::start(c"swiglu", stream, rows_, n);
    unsafe { glu(0, input as u64, output as u64, rows_, 2 * n, n, true, stream) }
}
pub unsafe fn swiglu_value_gate_f16(input: *const u16, output: *mut u16, rows_: u32, n: u32, stream: cudaStream_t) -> cudaError_t {
    if let Err(code) = checked_glu(rows_, n) {
        return code;
    }
    unsafe { glu(1, input as u64, output as u64, rows_, 2 * n, n, false, stream) }
}
/// Gate-first SwiGLU over the column slab [gate_offset, gate_offset + 2n) of each row.
pub unsafe fn swiglu_gate_first_strided_f32(input: *const f32, output: *mut f32, rows_: u32, in_stride: u32, gate_offset: u32,
                                            n: u32, stream: cudaStream_t) -> cudaError_t {
    if u64::from(gate_offset) + 2 * u64::from(n) > u64::from(in_stride) && rows_ > 0 {
        return 1;
    }
    if let Err(code) = checked_total(rows_, n) {
        return code;
    }
    if input.is_null() {
        return 1;
    }
    let x = input.wrapping_add(gate_offset as usize) as u64;
    unsafe { glu(2, x, output as u64, rows_, in_stride, n, true, stream) }
}
pub unsafe fn swiglu_gate_first_bf16slab(input: *const u16, output: *mut u16, rows_: u32, in_stride: u32, gate_offset: u32,
                                         n: u32, stream: cudaStream_t) -> cudaError_t {
    if u64::from(gate_offset) + 2 * u64::from(n) > u64::from(in_stride) && rows_ > 0 {
        return 1;
    }
    if let Err(code) = checked_total(rows_, n) {
        return code;
    }
    if input.is_null() {
        return 1;
    }
    let x = input.wrapping_add(gate_offset as usize) as u64;
    unsafe { glu(3, x, output as u64, rows_, in_stride, n, false, stream) }
}
pub unsafe fn geglu_tanh_value_gate_f32(input: *const f32, output: *mut f32, rows_: u32, n: u32, stream: cudaStream_t) -> cudaError_t {
    if let Err(code) = checked_glu(rows_, n) {
        return code;
    }
    unsafe { glu(4, input as u64, output as u64, rows_, 2 * n, n, true, stream) }
}
pub unsafe fn wavenet_gate_f32(input: *const f32, output: *mut f32, rows_: u32, n: u32, stream: cudaStream_t) -> cudaError_t {
    if let Err(code) = checked_glu(rows_, n) {
        return code;
    }
    unsafe { glu(5, input as u64, output as u64, rows_, 2 * n, n, true, stream) }
}

// ---- norms ------------------------------------------------------------------------

unsafe fn layer_norm(kind: usize, input: *const f32, gamma: *const f32, beta: *const f32, output: u64, row_count: u32,
                     cols: u32, eps: f32, gamma_add: f32, stream: cudaStream_t) -> cudaError_t {
    if row_count == 0 || cols == 0 {
        return 0;
    }
    let name = if cols <= CACHED_COLS { "diff_layer_norm_cached" } else { "diff_layer_norm" };
    launch(name, OUT_KIND[kind], stream, [row_count, 1, 1],
           &[("x", input as u64), ("gamma", gamma as u64), ("beta", beta as u64), ("y", output), ("y16", output)],
           &[("cols", cols)], &[("eps", eps), ("gamma_add", gamma_add)])
}

pub unsafe fn layer_norm_mul_add_f32(input: *const f32, gamma: *const f32, beta: *const f32, output: *mut f32, row_count: u32,
                                     cols: u32, eps: f32, gamma_add: f32, stream: cudaStream_t) -> cudaError_t {
    unsafe { layer_norm(0, input, gamma, beta, output as u64, row_count, cols, eps, gamma_add, stream) }
}
pub unsafe fn layer_norm_mul_add_f32_out16(input: *const f32, gamma: *const f32, beta: *const f32, output: *mut u16, row_count: u32,
                                           cols: u32, eps: f32, gamma_add: f32, stream: cudaStream_t) -> cudaError_t {
    unsafe { layer_norm(1, input, gamma, beta, output as u64, row_count, cols, eps, gamma_add, stream) }
}
pub unsafe fn layer_norm_mul_add_f32_out_bf16(input: *const f32, gamma: *const f32, beta: *const f32, output: *mut u16,
                                              row_count: u32, cols: u32, eps: f32, gamma_add: f32, stream: cudaStream_t) -> cudaError_t {
    unsafe { layer_norm(2, input, gamma, beta, output as u64, row_count, cols, eps, gamma_add, stream) }
}

/// PyTorch 2.7's LayerNorm (the SkinTokens numeric oracle); cols must be a multiple of 4.
pub unsafe fn layer_norm_pytorch_f32(input: *const f32, gamma: *const f32, beta: *const f32, output: *mut f32, row_count: u32,
                                     cols: u32, eps: f32, stream: cudaStream_t) -> cudaError_t {
    if row_count == 0 || cols == 0 {
        return 0;
    }
    if cols & 3 != 0 {
        return 1;
    }
    let (x, g, b, y) = (input as u64, gamma as u64, beta as u64, output as u64);
    let vec4 = [x, g, b, y].iter().all(|&p| p & 15 == 0);
    launch("diff_layer_norm_pytorch", &[], stream, [row_count, 1, 1],
           &[("x", x), ("x4", x), ("gamma", g), ("gamma4", g), ("beta", b), ("beta4", b), ("y", y), ("y4", y)],
           &[("cols", cols), ("vec4", u32::from(vec4))], &[("eps", eps)])
}

unsafe fn rms(kind: u32, wg: u32, cached: bool, rows_: u32, buffers: Bufs, ints: &[(&str, u32)], eps: f32,
              stream: cudaStream_t) -> cudaError_t {
    let name = if cached { "diff_rms_norm_cached" } else { "diff_rms_norm" };
    launch(name, rms_key(kind, wg), stream, [rows_, 1, 1], buffers, ints, &[("eps", eps)])
}

pub unsafe fn rms_norm_rows_weighted_f16(input: *const u16, weights_f32: *const f32, output: *mut u16, row_count: u32,
                                         row_stride: u32, n: u32, eps: f32, stream: cudaStream_t) -> cudaError_t {
    if row_count == 0 || n == 0 {
        return 0;
    }
    let wg = if n < 256 { 32 } else { 256 };
    unsafe {
        rms(0, wg, false, row_count, &[("x16", input as u64), ("w", weights_f32 as u64), ("y16", output as u64)],
            &[("n", n), ("row_stride", row_stride)], eps, stream)
    }
}

pub unsafe fn rms_norm_weighted_precise_round_bf16(input: *const f32, weights_f32: *const f32, output: *mut f32, row_count: u32,
                                                   row_stride: u32, n: u32, eps: f32, stream: cudaStream_t) -> cudaError_t {
    if row_count == 0 || n == 0 || row_stride < n {
        return 1;
    }
    let wg = if n < 1024 { 256 } else { 1024 };
    unsafe {
        rms(1, wg, false, row_count, &[("x", input as u64), ("w", weights_f32 as u64), ("y", output as u64)],
            &[("n", n), ("row_stride", row_stride)], eps, stream)
    }
}

pub unsafe fn rms_norm_perhead_f32(input: *const f32, weights: *const f32, output: *mut f32, row_count: u32, n: u32, heads: u32,
                                   eps: f32, stream: cudaStream_t) -> cudaError_t {
    if row_count == 0 || n == 0 || heads == 0 {
        return 0;
    }
    let wg = if n < 128 { 32 } else { 128 };
    unsafe {
        rms(2, wg, false, row_count, &[("x", input as u64), ("w", weights as u64), ("y", output as u64)],
            &[("n", n), ("row_stride", n), ("heads", heads)], eps, stream)
    }
}

unsafe fn rms_mod(kind: u32, input: *const f32, weight: *const f32, table: *const f32, idx: *const u32, output: u64, rows_: u32,
                  cols: u32, table_stride: u32, scale_off: u32, shift_off: u32, eps: f32, stream: cudaStream_t) -> cudaError_t {
    if rows_ == 0 || cols == 0 {
        return 0;
    }
    unsafe {
        rms(kind, 256, cols <= CACHED_COLS, rows_,
            &[("x", input as u64), ("w", weight as u64), ("table", table as u64), ("idx", idx as u64), ("y", output), ("y16", output)],
            &[("n", cols), ("row_stride", cols), ("table_stride", table_stride), ("scale_off", scale_off), ("shift_off", shift_off)],
            eps, stream)
    }
}

pub unsafe fn rms_norm_mod_indexed_f32(input: *const f32, weight: *const f32, table: *const f32, idx: *const u32, output: *mut f32,
                                       rows: u32, cols: u32, table_stride: u32, scale_off: u32, shift_off: u32, eps: f32,
                                       stream: cudaStream_t) -> cudaError_t {
    unsafe { rms_mod(3, input, weight, table, idx, output as u64, rows, cols, table_stride, scale_off, shift_off, eps, stream) }
}
pub unsafe fn rms_norm_mod_indexed_out16(input: *const f32, weight: *const f32, table: *const f32, idx: *const u32, output: *mut u16,
                                         rows: u32, cols: u32, table_stride: u32, scale_off: u32, shift_off: u32, eps: f32,
                                         stream: cudaStream_t) -> cudaError_t {
    unsafe { rms_mod(4, input, weight, table, idx, output as u64, rows, cols, table_stride, scale_off, shift_off, eps, stream) }
}

// ---- RoPE ------------------------------------------------------------------------

unsafe fn rope(mode: u32, input: u64, cos: *const f32, sin: *const f32, output: u64, tokens: u32, heads: u32, head_dim: u32,
               rot: u32, stream: cudaStream_t) -> cudaError_t {
    if tokens == 0 || heads == 0 || rot == 0 {
        return 0;
    }
    let (wide, pairs) = if mode <= 1 {
        let align = if mode == 0 { 7 } else { 3 };
        (rot >= 128, (input | output) & align == 0)
    } else {
        (rot >= 128, false)
    };
    launch("diff_rope", rope_key(mode, wide), stream, [tokens, heads, 1],
           &[("x", input), ("x2", input), ("xh", input), ("xw", input), ("cos", cos as u64), ("sin", sin as u64),
             ("y", output), ("y2", output), ("yh", output), ("yw", output)],
           &[("heads", heads), ("rot", rot), ("head_dim", head_dim), ("pairs", u32::from(pairs))], &[])
}

pub unsafe fn rope_interleaved_f32(input: *const f32, cos_table: *const f32, sin_table: *const f32, output: *mut f32,
                                   token_count: u32, head_count: u32, half_dim: u32, stream: cudaStream_t) -> cudaError_t {
    unsafe { rope(0, input as u64, cos_table, sin_table, output as u64, token_count, head_count, half_dim.saturating_mul(2), half_dim, stream) }
}
pub unsafe fn rope_interleaved_f16(input: *const u16, cos_table: *const f32, sin_table: *const f32, output: *mut u16,
                                   token_count: u32, head_count: u32, half_dim: u32, stream: cudaStream_t) -> cudaError_t {
    unsafe { rope(1, input as u64, cos_table, sin_table, output as u64, token_count, head_count, half_dim.saturating_mul(2), half_dim, stream) }
}
pub unsafe fn rope_half_f32(input: *const f32, cos_table: *const f32, sin_table: *const f32, output: *mut f32, token_count: u32,
                            head_count: u32, head_dim: u32, rot_half: u32, stream: cudaStream_t) -> cudaError_t {
    unsafe { rope(2, input as u64, cos_table, sin_table, output as u64, token_count, head_count, head_dim, rot_half, stream) }
}
/// Qwen's BF16 RoPE: each product and each sum rounded to bf16.
pub unsafe fn rope_half_bf16_f32(input: *const f32, cos_table: *const f32, sin_table: *const f32, output: *mut f32, token_count: u32,
                                 head_count: u32, head_dim: u32, rot_half: u32, stream: cudaStream_t) -> cudaError_t {
    unsafe { rope(3, input as u64, cos_table, sin_table, output as u64, token_count, head_count, head_dim, rot_half, stream) }
}
pub unsafe fn rope_half_f16(input: *const u16, cos_table: *const f32, sin_table: *const f32, output: *mut u16, token_count: u32,
                            head_count: u32, head_dim: u32, rot_half: u32, stream: cudaStream_t) -> cudaError_t {
    unsafe { rope(4, input as u64, cos_table, sin_table, output as u64, token_count, head_count, head_dim, rot_half, stream) }
}
pub unsafe fn rope_half_round_bf16_f32(input: *const f32, cos_table: *const f32, sin_table: *const f32, output: *mut f32,
                                       token_count: u32, head_count: u32, head_dim: u32, rot_half: u32,
                                       stream: cudaStream_t) -> cudaError_t {
    unsafe { rope(5, input as u64, cos_table, sin_table, output as u64, token_count, head_count, head_dim, rot_half, stream) }
}

// ---- 1-D audio ------------------------------------------------------------------

pub unsafe fn tconv_stitch_f32(y_hi: *const f32, y_lo: *const f32, output: *mut f32, in_len: u32, out_len: u32, out_ch: u32,
                               stride: u32, padding: u32, stream: cudaStream_t) -> cudaError_t {
    let (h, l, y) = (y_hi as u64, y_lo as u64, output as u64);
    let vec4 = out_ch % 4 == 0 && [h, l, y].iter().all(|&p| p & 15 == 0);
    rows("diff_tconv_stitch", &[], out_len, out_ch, vec4, &[("hi", h), ("hi4", h), ("lo", l), ("lo4", l), ("y", y), ("y4", y)],
         &[("in_len", in_len), ("stride", stride), ("padding", padding)], &[], stream)
}

/// Depthwise conv1d (ConvNeXt `dwconv`), zero padded by (k - 1) / 2; bias may be null.
pub unsafe fn dwconv1d_f32(input: *const f32, weight: *const f32, bias: *const f32, output: *mut f32, rows_: u32, ch: u32, k: u32,
                           stream: cudaStream_t) -> cudaError_t {
    if rows_ == 0 || ch == 0 {
        return 0;
    }
    if k == 0 || k & 1 == 0 || rows_ > 65535 {
        return 1;
    }
    let has_bias = !bias.is_null();
    let b = if has_bias { bias as u64 } else { weight as u64 };
    let taps = DW_TAPS[match k { 3 => 0, 5 => 1, 7 => 2, _ => 3 }];
    rows("diff_dwconv1d", taps, rows_, ch, false,
         &[("x", input as u64), ("w", weight as u64), ("bias", b), ("y", output as u64)],
         &[("k", k), ("has_bias", u32::from(has_bias))], &[], stream)
}

/// BigVGAN anti-aliased SnakeBeta, ratio 2: (t_in, ch) in and out.
pub unsafe fn alias_snake_updown2x_f32(input: *const f32, params: *const f32, output: *mut f32, t_in: u32, ch: u32, input_scale: f32,
                                       stream: cudaStream_t) -> cudaError_t {
    let total = u64::from(t_in) * u64::from(ch);
    if total == 0 || total > u64::from(u32::MAX) || t_in > 0x3fff_ffff {
        return if total == 0 { 0 } else { 1 };
    }
    rows("diff_alias_snake", &[], t_in, ch, false, &[("x", input as u64), ("params", params as u64), ("y", output as u64)],
         &[], &[("input_scale", input_scale)], stream)
}
