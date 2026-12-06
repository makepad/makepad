//! The training kernels (`kernels/splash/train.splash`) compiled from Splash into the
//! CUDA primary context: the `mkt_*` surface the singing model's GPU backend drives,
//! re-exported by `train.rs` with the signatures of the C++ launchers it replaced.
//!
//! The module compiles on every platform and needs only the driver (`libcuda`): with no
//! driver a launch returns its error code. Each entry point returns 0 for empty work,
//! 1 for an invalid argument (a null required pointer, an FFT size other than a power
//! of two in 2..=4096), 900 for a kernel not yet loaded while the stream captures a
//! graph (preload it with [`preload_train`]) and the CUDA error of anything else.
//!
//! Tensors larger than [`LAUNCH_ELEMENTS`] run in several launches split on row
//! boundaries, so the kernels index with u32 arithmetic.
//!
//! Like the C++ launchers, `mkt_loss`, `mkt_bce` and `mkt_sumsq` accumulate into
//! `out[0]` and never clear it: the caller zeroes it once (the gradient norm sums every
//! tensor's squares into one value).
#![allow(clippy::missing_safety_doc, clippy::too_many_arguments)]

use crate::ptx_driver::{current_device_ordinal, stream_is_capturing, PtxArgs, PtxDevice, PtxModule};
use crate::ptx_library::Library;
use crate::splash_llm::KernelKey;
use crate::{cudaError_t, cudaStream_t};
use std::cell::RefCell;
use std::collections::{hash_map::Entry, HashMap};
use std::ffi::c_int;
use std::sync::{Arc, Mutex, OnceLock};

pub const TRAIN_SPLASH_SOURCES: &[(&str, &str)] =
    &[("kernels/splash/train.splash", include_str!("../kernels/splash/train.splash"))];

type St = cudaStream_t;

// ---- the module cache, shared with splash_geom_paint ------------------------------

/// A set of Splash documents and, per device, the kernels compiled from them.
pub(crate) struct KernelSet {
    pub sources: &'static [(&'static str, &'static str)],
    pub what: &'static str,
    pub devices: OnceLock<Mutex<HashMap<i32, Arc<DeviceCache>>>>,
}

pub(crate) struct DeviceCache {
    device: Arc<PtxDevice>,
    modules: Mutex<HashMap<KernelKey, Arc<PtxModule>>>,
}

thread_local! {
    /// One compiler per document set (keyed by the set's address) per thread.
    static COMPILERS: RefCell<HashMap<usize, Library>> = RefCell::new(HashMap::new());
}

impl KernelSet {
    pub(crate) const fn new(sources: &'static [(&'static str, &'static str)], what: &'static str) -> Self {
        Self { sources, what, devices: OnceLock::new() }
    }

    fn device(&self, ordinal: i32) -> Result<Arc<DeviceCache>, String> {
        let mut devices = self.devices.get_or_init(Mutex::default).lock().unwrap_or_else(|e| e.into_inner());
        Ok(match devices.entry(ordinal) {
            Entry::Occupied(entry) => entry.get().clone(),
            Entry::Vacant(entry) => entry
                .insert(Arc::new(DeviceCache { device: PtxDevice::primary(ordinal)?, modules: Mutex::default() }))
                .clone(),
        })
    }

    /// `key` on the current device, compiled and loaded on first use; never inside a
    /// graph capture (a CUDA 900 error then).
    pub(crate) fn module(&self, key: KernelKey, stream: St) -> Result<Arc<PtxModule>, String> {
        let cache = self.device(current_device_ordinal()?)?;
        self.module_on(&cache, key, stream)
    }

    fn module_on(&self, cache: &DeviceCache, key: KernelKey, stream: St) -> Result<Arc<PtxModule>, String> {
        let modules = || cache.modules.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(module) = modules().get(&key).cloned() {
            return Ok(module);
        }
        let capturing = match stream_is_capturing(stream) {
            Err(error) if error.starts_with("cuStreamIsCapturing: CUDA 201 ") => {
                cache.device.make_current()?;
                stream_is_capturing(stream)?
            }
            other => other?,
        };
        if capturing {
            return Err(format!(
                "CUDA 900 {key:?}: missing PTX module during CUDA graph capture; preload the kernel before capture"
            ));
        }
        let compiled = COMPILERS.with_borrow_mut(|compilers| {
            let library = match compilers.entry(self.sources.as_ptr() as usize) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(entry) => entry.insert(Library::new(self.sources)?),
            };
            library.compile_constants(key.name, cache.device.arch, key.constants())
        })?;
        let module = Arc::new(cache.device.load_ptx(key.name, &compiled)?);
        Ok(modules().entry(key).or_insert(module).clone())
    }

    /// Compiles and loads `keys` on device `ordinal` (outside any capture).
    pub(crate) fn preload(&self, ordinal: i32, keys: impl IntoIterator<Item = KernelKey>) -> Result<(), String> {
        let cache = self.device(ordinal)?;
        cache.device.make_current()?;
        for key in keys {
            self.module_on(&cache, key, std::ptr::null_mut())?;
        }
        Ok(())
    }

    /// Runs `body` with `key`'s module: 0, or the error's CUDA code (999 without one).
    pub(crate) fn run(
        &self,
        key: KernelKey,
        stream: St,
        body: impl FnOnce(&PtxModule) -> Result<(), String>,
    ) -> cudaError_t {
        status(self.what, self.module(key, stream).and_then(|module| body(&module)))
    }
}

pub(crate) fn status(what: &str, result: Result<(), String>) -> cudaError_t {
    match result {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("Splash CUDA {what}: {error}");
            error.split_once("CUDA ").and_then(|(_, s)| s.split_whitespace().next()?.parse().ok()).unwrap_or(999)
        }
    }
}

/// Launches `module` on `grid` (nothing for an empty grid).
pub(crate) fn go(module: &PtxModule, args: &PtxArgs<'_>, grid: [u32; 3], stream: St) -> Result<(), String> {
    if grid.contains(&0) {
        return Ok(());
    }
    if grid[0] > i32::MAX as u32 || grid[1] > 65535 || grid[2] > 65535 {
        return Err(format!("CUDA 1 grid {grid:?} out of range"));
    }
    unsafe { module.launch(args, grid, stream) }
}

/// The magic numbers (m, s1 | s2 << 8) for an exact u32 division by `d` (>= 1), as
/// Splash `divu(n, m, sh)` takes them: q = (t + ((n - t) >> s1)) >> s2 with
/// t = mulhi(n, m) (Granlund and Montgomery, the round-up variant).
pub fn magic_divisor(d: u32) -> (u32, u32) {
    let d = d.max(1);
    let l = 32 - (d - 1).leading_zeros();
    let m = (((1u64 << 32) * ((1u64 << l) - u64::from(d))) / u64::from(d) + 1) as u32;
    (m, l.min(1) | (l.saturating_sub(1) << 8))
}

/// Argument helpers: buffers by pointer and divisors by their magic numbers.
pub(crate) trait Args: Sized {
    fn ptr<T>(self, name: &str, p: *const T) -> Self;
    /// `name` (the extent), `name_m` and `name_sh` (its magic numbers).
    fn div(self, name: &str, d: u32) -> Self;
}

impl Args for PtxArgs<'_> {
    fn ptr<T>(self, name: &str, p: *const T) -> Self {
        self.buffer(name, p as usize as u64)
    }
    fn div(self, name: &str, d: u32) -> Self {
        let (m, sh) = magic_divisor(d);
        self.u32(name, d).u32(&format!("{name}_m"), m).u32(&format!("{name}_sh"), sh)
    }
}

/// Elements one launch of a flat kernel covers at most.
pub const LAUNCH_ELEMENTS: usize = 1 << 30;

/// Row ranges (first, count) of at most [`LAUNCH_ELEMENTS`] elements (`per_row` each).
pub(crate) fn row_chunks(rows: usize, per_row: usize) -> Result<Vec<(usize, usize)>, String> {
    let per_launch = LAUNCH_ELEMENTS / per_row.max(1);
    if per_launch == 0 {
        return Err(format!("CUDA 1 rows of {per_row} elements exceed one launch"));
    }
    Ok((0..rows).step_by(per_launch).map(|first| (first, per_launch.min(rows - first))).collect())
}

pub(crate) fn blocks(n: usize, per_block: usize) -> u32 {
    n.div_ceil(per_block) as u32
}

pub(crate) fn aligned16(ptrs: &[*const f32]) -> bool {
    ptrs.iter().all(|p| (*p as usize) & 15 == 0)
}

fn non_null(ptrs: &[*const f32]) -> bool {
    ptrs.iter().all(|p| !p.is_null())
}

static TRAIN: KernelSet = KernelSet::new(TRAIN_SPLASH_SOURCES, "train");

fn key(name: &'static str, constants: &[(&'static str, u32)]) -> KernelKey {
    KernelKey::new(name, constants)
}

// ---- flat elementwise ---------------------------------------------------------------

/// A flat kernel over `n` elements, in launches of at most [`LAUNCH_ELEMENTS`]:
/// `set(args, first, count, v4)` fills the arguments of each launch (`count` in vec4
/// units when `v4`); vec4 runs when `n % 4 == 0` and `vec_ok`.
fn flat(
    name: &'static str,
    extra: &[(&'static str, u32)],
    n: usize,
    vec_ok: bool,
    st: St,
    set: impl Fn(PtxArgs<'_>, usize, u32, bool) -> PtxArgs<'_>,
) -> cudaError_t {
    if n == 0 {
        return 0;
    }
    let v4 = vec_ok && n % 4 == 0;
    let mut constants = extra.to_vec();
    constants.push(("v4", u32::from(v4)));
    TRAIN.run(key(name, &constants), st, |module| {
        for (first, count) in row_chunks(n, 1)? {
            let units = if v4 { count / 4 } else { count };
            let args = set(module.args(), first, units as u32, v4).u32("n", units as u32);
            go(module, &args, [blocks(units, 256), 1, 1], st)?;
        }
        Ok(())
    })
}

/// The two-input ops of `mkt_ew` (see train.splash): a, b in, y out.
fn ew(op: u32, a: *const f32, b: *const f32, y: *mut f32, s: f32, n: usize, st: St) -> cudaError_t {
    let reads_a = op != 5;
    let reads_b = matches!(op, 0 | 1 | 4 | 7 | 8 | 9);
    if y.is_null() || (reads_a && a.is_null()) || (reads_b && b.is_null()) {
        return if n == 0 { 0 } else { 1 };
    }
    let vec_ok = aligned16(&[y]) && (!reads_a || aligned16(&[a])) && (!reads_b || op == 8 || aligned16(&[b]));
    flat("mkt_ew", &[("op", op)], n, vec_ok, st, |args, first, _, v4| {
        let at = if v4 { first } else { first };
        let a = if reads_a { unsafe { a.add(at) } } else { a };
        let b = if reads_b && op != 8 { unsafe { b.add(at) } } else { b };
        args.ptr("a", a).ptr("a4", a).ptr("b", b).ptr("b4", b).ptr("y", unsafe { y.add(at) }).ptr("y4", unsafe { y.add(at) })
            .f32("s", s)
    })
}

/// The C++ op numbers of mkt_act_fwd / mkt_act_bwd, the default case being exp.
fn act_op(op: c_int) -> u32 {
    if (0..=5).contains(&op) { op as u32 } else { 6 }
}

pub unsafe fn mkt_act_fwd(x: *const f32, y: *mut f32, n: usize, op: c_int, st: St) -> cudaError_t {
    if !non_null(&[x, y]) {
        return if n == 0 { 0 } else { 1 };
    }
    flat("mkt_act", &[("op", act_op(op))], n, aligned16(&[x, y]), st, |args, first, _, _| unsafe {
        args.ptr("x", x.add(first)).ptr("x4", x.add(first)).ptr("y", y.add(first)).ptr("y4", y.add(first))
    })
}

pub unsafe fn mkt_act_bwd(x: *const f32, d: *const f32, dx: *mut f32, n: usize, op: c_int, st: St) -> cudaError_t {
    if !non_null(&[x, d, dx]) {
        return if n == 0 { 0 } else { 1 };
    }
    flat("mkt_act_bwd", &[("op", act_op(op))], n, aligned16(&[x, d, dx]), st, |args, first, _, _| unsafe {
        args.ptr("x", x.add(first)).ptr("x4", x.add(first)).ptr("d", d.add(first)).ptr("d4", d.add(first))
            .ptr("dx", dx.add(first)).ptr("dx4", dx.add(first))
    })
}

pub unsafe fn mkt_add(a: *const f32, b: *const f32, y: *mut f32, n: usize, st: St) -> cudaError_t {
    ew(0, a, b, y, 0.0, n, st)
}
pub unsafe fn mkt_mul(a: *const f32, b: *const f32, y: *mut f32, n: usize, st: St) -> cudaError_t {
    ew(1, a, b, y, 0.0, n, st)
}
pub unsafe fn mkt_scale(x: *const f32, y: *mut f32, s: f32, n: usize, st: St) -> cudaError_t {
    ew(2, x, std::ptr::null(), y, s, n, st)
}
pub unsafe fn mkt_axpy(x: *const f32, y: *mut f32, s: f32, n: usize, st: St) -> cudaError_t {
    ew(3, x, std::ptr::null(), y, s, n, st)
}
pub unsafe fn mkt_mul_acc(x: *const f32, o: *const f32, y: *mut f32, n: usize, st: St) -> cudaError_t {
    ew(4, x, o, y, 0.0, n, st)
}
pub unsafe fn mkt_fill(y: *mut f32, v: f32, n: usize, st: St) -> cudaError_t {
    ew(5, std::ptr::null(), std::ptr::null(), y, v, n, st)
}
pub unsafe fn mkt_log_eps(x: *const f32, y: *mut f32, eps: f32, n: usize, st: St) -> cudaError_t {
    ew(6, x, std::ptr::null(), y, eps, n, st)
}
pub unsafe fn mkt_log_eps_bwd(x: *const f32, d: *const f32, dx: *mut f32, eps: f32, n: usize, st: St) -> cudaError_t {
    ew(7, x, d, dx, eps, n, st)
}
/// dx += g * d[0].
pub unsafe fn mkt_scaled_acc(g: *const f32, d: *const f32, dx: *mut f32, n: usize, st: St) -> cudaError_t {
    ew(8, g, d, dx, 0.0, n, st)
}
pub unsafe fn mkt_mag(re: *const f32, im: *const f32, m: *mut f32, n: usize, st: St) -> cudaError_t {
    ew(9, re, im, m, 0.0, n, st)
}
pub unsafe fn mkt_ema(e: *mut f32, p: *const f32, decay: f32, n: usize, st: St) -> cudaError_t {
    ew(10, p, std::ptr::null(), e, decay, n, st)
}

pub unsafe fn mkt_mag_bwd(
    d: *const f32, re: *const f32, im: *const f32, m: *const f32, dre: *mut f32, dim: *mut f32, n: usize, st: St,
) -> cudaError_t {
    let all = [d, re, im, m, dre, dim];
    if !non_null(&all) {
        return if n == 0 { 0 } else { 1 };
    }
    flat("mkt_mag_bwd", &[], n, aligned16(&all), st, |args, f, _, _| unsafe {
        args.ptr("d", d.add(f)).ptr("d4", d.add(f)).ptr("re", re.add(f)).ptr("re4", re.add(f))
            .ptr("im", im.add(f)).ptr("im4", im.add(f)).ptr("m", m.add(f)).ptr("m4", m.add(f))
            .ptr("dre", dre.add(f)).ptr("dre4", dre.add(f)).ptr("dim", dim.add(f)).ptr("dim4", dim.add(f))
    })
}

/// AdamW with the gradient scaled by `gscale[0]` (clipping; null: 1), decoupled decay.
pub unsafe fn mkt_adamw(
    p: *mut f32, g: *const f32, m: *mut f32, v: *mut f32, n: usize, lr: f32, b1: f32, b2: f32, eps: f32, wd: f32,
    bc1: f32, bc2: f32, gscale: *const f32, st: St,
) -> cudaError_t {
    let all = [p as *const f32, g, m, v];
    if !non_null(&all) {
        return if n == 0 { 0 } else { 1 };
    }
    let has = u32::from(!gscale.is_null());
    // One element per thread: four IEEE divides and a square root each, which
    // hide their latency across threads better than four to a thread.
    flat("mkt_adamw", &[("has_gscale", has)], n, false, st, |args, f, _, _| unsafe {
        args.ptr("p", p.add(f)).ptr("p4", p.add(f)).ptr("g", g.add(f)).ptr("g4", g.add(f))
            .ptr("m", m.add(f)).ptr("m4", m.add(f)).ptr("v", v.add(f)).ptr("v4b", v.add(f))
            .ptr("gscale", if has == 1 { gscale } else { g })
            .f32("lr", lr).f32("b1", b1).f32("b2", b2).f32("eps", eps).f32("wd", wd).f32("bc1", bc1).f32("bc2", bc2)
    })
}

/// Counter-based normal noise (SplitMix64 + Box-Muller), element i from (seed, i).
pub unsafe fn mkt_randn(y: *mut f32, n: usize, seed: u64, st: St) -> cudaError_t {
    if y.is_null() {
        return if n == 0 { 0 } else { 1 };
    }
    flat("mkt_randn", &[], n, false, st, |args, f, _, _| unsafe {
        args.ptr("y", y.add(f)).u64("seed", seed).u64("first", f as u64)
    })
}

pub unsafe fn mkt_harmonic(
    ph: *const f32, hz: *const f32, amp: *const f32, y: *mut f32, n: usize, top: f32, level: f32, st: St,
) -> cudaError_t {
    if !non_null(&[ph, hz, amp, y]) {
        return if n == 0 { 0 } else { 1 };
    }
    flat("mkt_harmonic", &[], n, false, st, |args, f, _, _| unsafe {
        args.ptr("ph", ph.add(f)).ptr("hz", hz.add(f)).ptr("amp", amp.add(f)).ptr("y", y.add(f))
            .f32("top", top).f32("level", level)
    })
}

/// y[0] += s * x[0].
pub unsafe fn mkt_axpy_scalar(x: *const f32, y: *mut f32, s: f32, st: St) -> cudaError_t {
    if !non_null(&[x, y]) {
        return 1;
    }
    TRAIN.run(key("mkt_axpy_scalar", &[]), st, |module| {
        go(module, &module.args().ptr("x", x).ptr("y", y).f32("s", s), [1, 1, 1], st)
    })
}

/// scale[0] = min(1, max_norm / sqrt(sumsq[0])).
pub unsafe fn mkt_clip_scale(sumsq: *const f32, max_norm: f32, scale: *mut f32, st: St) -> cudaError_t {
    if !non_null(&[sumsq, scale]) {
        return 1;
    }
    TRAIN.run(key("mkt_clip_scale", &[]), st, |module| {
        go(module, &module.args().ptr("sumsq", sumsq).ptr("scale", scale).f32("max_norm", max_norm), [1, 1, 1], st)
    })
}

// ---- row / column broadcasts and layout ------------------------------------------------

/// op: 0 add_row, 1 mul_row, 2 mul_row_bwd_x, 3 mul_col, 4 mul_col_bwd_x.
fn bcast(op: u32, x: *const f32, v: *const f32, y: *mut f32, rows: usize, cols: usize, st: St) -> cudaError_t {
    if rows == 0 || cols == 0 {
        return 0;
    }
    if !non_null(&[x, v, y]) || cols > u32::MAX as usize / 4 {
        return 1;
    }
    let by_row = op >= 3;
    let v4 = cols % 4 == 0 && aligned16(&[x, y]) && (by_row || aligned16(&[v]));
    TRAIN.run(key("mkt_bcast", &[("op", op), ("v4", u32::from(v4))]), st, |module| {
        for (r0, nr) in row_chunks(rows, cols)? {
            let (units, ucols) = if v4 { (nr * cols / 4, cols / 4) } else { (nr * cols, cols) };
            let at = r0 * cols;
            let vv = if by_row { unsafe { v.add(r0) } } else { v };
            let args = unsafe {
                module.args().ptr("x", x.add(at)).ptr("x4", x.add(at)).ptr("y", y.add(at)).ptr("y4", y.add(at))
            }
            .ptr("v", vv).ptr("v4b", vv).div("cols", ucols as u32).u32("n", units as u32);
            go(module, &args, [blocks(units, 256), 1, 1], st)?;
        }
        Ok(())
    })
}

pub unsafe fn mkt_add_row(x: *const f32, v: *const f32, y: *mut f32, rows: usize, cols: usize, st: St) -> cudaError_t {
    bcast(0, x, v, y, rows, cols, st)
}
pub unsafe fn mkt_mul_row(x: *const f32, v: *const f32, y: *mut f32, rows: usize, cols: usize, st: St) -> cudaError_t {
    bcast(1, x, v, y, rows, cols, st)
}
pub unsafe fn mkt_mul_row_bwd_x(d: *const f32, v: *const f32, dx: *mut f32, rows: usize, cols: usize, st: St) -> cudaError_t {
    bcast(2, d, v, dx, rows, cols, st)
}
pub unsafe fn mkt_mul_col(x: *const f32, s: *const f32, y: *mut f32, rows: usize, cols: usize, st: St) -> cudaError_t {
    bcast(3, x, s, y, rows, cols, st)
}
pub unsafe fn mkt_mul_col_bwd_x(d: *const f32, s: *const f32, dx: *mut f32, rows: usize, cols: usize, st: St) -> cudaError_t {
    bcast(4, d, s, dx, rows, cols, st)
}

/// dv[c] += sum_r d[r,c] * (x ? x[r,c] : 1).
pub unsafe fn mkt_col_dot_acc(d: *const f32, x: *const f32, dv: *mut f32, rows: usize, cols: usize, st: St) -> cudaError_t {
    if rows == 0 || cols == 0 {
        return 0;
    }
    if !non_null(&[d, dv]) || cols > u32::MAX as usize - 32 {
        return 1;
    }
    let has_x = u32::from(!x.is_null());
    TRAIN.run(key("mkt_col_dot_acc", &[("has_x", has_x)]), st, |module| {
        for (r0, nr) in row_chunks(rows, cols)? {
            let gy = blocks(nr, 256).clamp(1, 128);
            let at = r0 * cols;
            let args = unsafe { module.args().ptr("d", d.add(at)).ptr("x", if has_x == 1 { x.add(at) } else { d }) }
                .ptr("dv", dv).u32("rows", nr as u32).u32("cols", cols as u32).u32("gy", gy);
            go(module, &args, [blocks(cols, 32), gy, 1], st)?;
        }
        Ok(())
    })
}

/// ds[r] += sum_c d[r,c] * x[r,c].
pub unsafe fn mkt_row_dot_acc(d: *const f32, x: *const f32, ds: *mut f32, rows: usize, cols: usize, st: St) -> cudaError_t {
    if rows == 0 {
        return 0;
    }
    if !non_null(&[d, x, ds]) || cols > u32::MAX as usize {
        return 1;
    }
    TRAIN.run(key("mkt_row_dot_acc", &[]), st, |module| {
        for (r0, nr) in row_chunks(rows, 1)? {
            let at = r0 * cols;
            let args = unsafe { module.args().ptr("d", d.add(at)).ptr("x", x.add(at)).ptr("ds", ds.add(r0)) }
                .u32("rows", nr as u32).u32("cols", cols as u32);
            go(module, &args, [blocks(nr, 8), 1, 1], st)?;
        }
        Ok(())
    })
}

/// dst[r, dst_off + c] (=|+=) src[r, src_off + c] for c < width.
pub unsafe fn mkt_copy_cols(
    src: *const f32, src_cols: usize, src_off: usize, dst: *mut f32, dst_cols: usize, dst_off: usize, rows: usize,
    width: usize, acc: c_int, st: St,
) -> cudaError_t {
    if rows == 0 || width == 0 {
        return 0;
    }
    if !non_null(&[src, dst]) || width > LAUNCH_ELEMENTS {
        return 1;
    }
    TRAIN.run(key("mkt_copy_cols", &[("acc", u32::from(acc != 0))]), st, |module| {
        for (r0, nr) in row_chunks(rows, width)? {
            let n = nr * width;
            let args = unsafe { module.args().ptr("src", src.add(r0 * src_cols)).ptr("dst", dst.add(r0 * dst_cols)) }
                .div("width", width as u32).u64("src_cols", src_cols as u64).u64("src_off", src_off as u64)
                .u64("dst_cols", dst_cols as u64).u64("dst_off", dst_off as u64).u32("n", n as u32);
            go(module, &args, [blocks(n, 256), 1, 1], st)?;
        }
        Ok(())
    })
}

pub unsafe fn mkt_gather_rows(x: *const f32, idx: *const u32, y: *mut f32, rows_out: usize, cols: usize, st: St) -> cudaError_t {
    if rows_out == 0 || cols == 0 {
        return 0;
    }
    if !non_null(&[x, idx.cast(), y]) || cols > LAUNCH_ELEMENTS {
        return 1;
    }
    let v4 = cols % 4 == 0 && aligned16(&[x, y]);
    TRAIN.run(key("mkt_gather_rows", &[("v4", u32::from(v4))]), st, |module| {
        for (r0, nr) in row_chunks(rows_out, cols)? {
            let (units, ucols) = if v4 { (nr * cols / 4, cols / 4) } else { (nr * cols, cols) };
            let args = unsafe { module.args().ptr("idx", idx.add(r0)).ptr("y", y.add(r0 * cols)).ptr("y4", y.add(r0 * cols)) }
                .ptr("x", x).ptr("x4", x).div("cols", ucols as u32).u32("n", units as u32);
            go(module, &args, [blocks(units, 256), 1, 1], st)?;
        }
        Ok(())
    })
}

pub unsafe fn mkt_scatter_rows_acc(d: *const f32, idx: *const u32, dx: *mut f32, rows_out: usize, cols: usize, st: St) -> cudaError_t {
    if rows_out == 0 || cols == 0 {
        return 0;
    }
    if !non_null(&[d, idx.cast(), dx]) || cols > LAUNCH_ELEMENTS {
        return 1;
    }
    TRAIN.run(key("mkt_scatter_rows_acc", &[]), st, |module| {
        for (r0, nr) in row_chunks(rows_out, cols)? {
            let n = nr * cols;
            let args = unsafe { module.args().ptr("d", d.add(r0 * cols)).ptr("idx", idx.add(r0)) }
                .ptr("dx", dx).div("cols", cols as u32).u32("n", n as u32);
            go(module, &args, [blocks(n, 256), 1, 1], st)?;
        }
        Ok(())
    })
}

// ---- convolutions over time within segments of `seg` rows ---------------------------

/// The shared arguments of the segment kernels for rows first.. of a launch.
fn seg_args<'a>(args: PtxArgs<'a>, rows: usize, c: usize, k: c_int, dil: c_int, pad: c_int, seg: usize, first: usize) -> PtxArgs<'a> {
    args.div("c", c as u32).u32("channels", c as u32).div("seg", seg as u32).u32("rows", rows as u32).i32("k", k).i32("dil", dil)
        .i32("pad", pad).u32("first", first as u32)
}

/// The segment kernels read their inputs by global row with u32 indexes.
fn seg_ok(rows: usize, c: usize, k: c_int, seg: usize) -> bool {
    seg > 0 && k > 0 && seg <= u32::MAX as usize && c <= LAUNCH_ELEMENTS
        && (k as usize).saturating_mul(c) <= LAUNCH_ELEMENTS
        && rows.saturating_mul(c).saturating_mul(k as usize) <= u32::MAX as usize
}

pub unsafe fn mkt_im2col(x: *const f32, col: *mut f32, rows: usize, c: usize, k: c_int, dil: c_int, seg: usize, st: St) -> cudaError_t {
    if rows == 0 || c == 0 || k <= 0 {
        return 0;
    }
    if !non_null(&[x, col]) || !seg_ok(rows, c, k, seg) {
        return 1;
    }
    let kc = k as usize * c;
    TRAIN.run(key("mkt_im2col", &[]), st, |module| {
        for (r0, nr) in row_chunks(rows, kc)? {
            let n = nr * kc;
            let args = seg_args(module.args(), rows, c, k, dil, (k - 1) * dil / 2, seg, r0);
            let args = unsafe { args.ptr("x", x).ptr("col", col.add(r0 * kc)) }.div("kc", kc as u32).u32("n", n as u32);
            go(module, &args, [blocks(n, 256), 1, 1], st)?;
        }
        Ok(())
    })
}

pub unsafe fn mkt_col2im_acc(dcol: *const f32, dx: *mut f32, rows: usize, c: usize, k: c_int, dil: c_int, seg: usize, st: St) -> cudaError_t {
    if rows == 0 || c == 0 {
        return 0;
    }
    if !non_null(&[dcol, dx]) || !seg_ok(rows, c, k.max(1), seg) {
        return 1;
    }
    TRAIN.run(key("mkt_col2im_acc", &[]), st, |module| {
        for (r0, nr) in row_chunks(rows, c)? {
            let n = nr * c;
            let args = seg_args(module.args(), rows, c, k, dil, (k - 1) * dil / 2, seg, r0);
            let args = unsafe { args.ptr("dcol", dcol).ptr("dx", dx.add(r0 * c)) }.u32("n", n as u32);
            go(module, &args, [blocks(n, 256), 1, 1], st)?;
        }
        Ok(())
    })
}

fn dwconv(bwd: u32, x: *const f32, w: *const f32, y: *mut f32, rows: usize, c: usize, k: c_int, seg: usize, st: St) -> cudaError_t {
    if rows == 0 || c == 0 {
        return 0;
    }
    if !non_null(&[x, w, y]) || !seg_ok(rows, c, k.max(1), seg) {
        return 1;
    }
    TRAIN.run(key("mkt_dwconv", &[("bwd", bwd)]), st, |module| {
        for (r0, nr) in row_chunks(rows, c)? {
            let n = nr * c;
            let args = seg_args(module.args(), rows, c, k, 1, (k - 1) / 2, seg, r0);
            let args = unsafe { args.ptr("x", x).ptr("w", w).ptr("y", y.add(r0 * c)) }.u32("n", n as u32);
            go(module, &args, [blocks(n, 256), 1, 1], st)?;
        }
        Ok(())
    })
}

pub unsafe fn mkt_dwconv(x: *const f32, w: *const f32, y: *mut f32, rows: usize, c: usize, k: c_int, seg: usize, st: St) -> cudaError_t {
    dwconv(0, x, w, y, rows, c, k, seg, st)
}
pub unsafe fn mkt_dwconv_bwd_x(d: *const f32, w: *const f32, dx: *mut f32, rows: usize, c: usize, k: c_int, seg: usize, st: St) -> cudaError_t {
    dwconv(1, d, w, dx, rows, c, k, seg, st)
}

/// dw[j, c] += sum_r d[r, c] * x[r + j - pad, c].
pub unsafe fn mkt_dwconv_bwd_w(d: *const f32, x: *const f32, dw: *mut f32, rows: usize, c: usize, k: c_int, seg: usize, st: St) -> cudaError_t {
    if rows == 0 || c == 0 || k <= 0 {
        return 0;
    }
    if !non_null(&[d, x, dw]) || !seg_ok(rows, c, k, seg) || k > 65535 {
        return 1;
    }
    let gz = blocks(rows, 256).clamp(1, 64);
    TRAIN.run(key("mkt_dwconv_bwd_w", &[]), st, |module| {
        let args = seg_args(module.args(), rows, c, k, 1, (k - 1) / 2, seg, 0).ptr("d", d).ptr("x", x).ptr("dw", dw).u32("gz", gz);
        go(module, &args, [blocks(c, 32), k as u32, gz], st)
    })
}

// ---- row reductions -------------------------------------------------------------------

/// The (workgroup, cached) variant of a one-row-per-workgroup kernel.
fn rows_key(name: &'static str, wg: u32, cols: usize) -> KernelKey {
    key(name, &[("workgroup_size", wg), ("warps", wg / 32), ("cached", u32::from(cols <= 4 * wg as usize))])
}

fn layer_norm_wg(cols: usize) -> u32 {
    if cols >= 512 { 256 } else { 128 }
}

pub unsafe fn mkt_layer_norm(x: *const f32, xhat: *mut f32, rstd: *mut f32, rows: usize, cols: usize, st: St) -> cudaError_t {
    if rows == 0 || cols == 0 {
        return 0;
    }
    if !non_null(&[x, xhat, rstd]) || rows > i32::MAX as usize || cols > u32::MAX as usize {
        return 1;
    }
    let wg = layer_norm_wg(cols);
    TRAIN.run(rows_key("mkt_layer_norm", wg, cols), st, |module| {
        let args = module.args().ptr("x", x).ptr("xhat", xhat).ptr("rstd", rstd).u32("cols", cols as u32);
        go(module, &args, [rows as u32, 1, 1], st)
    })
}

pub unsafe fn mkt_layer_norm_bwd(
    d: *const f32, xhat: *const f32, rstd: *const f32, dx: *mut f32, rows: usize, cols: usize, st: St,
) -> cudaError_t {
    if rows == 0 || cols == 0 {
        return 0;
    }
    if !non_null(&[d, xhat, rstd, dx]) || rows > i32::MAX as usize || cols > u32::MAX as usize {
        return 1;
    }
    let wg = layer_norm_wg(cols);
    TRAIN.run(rows_key("mkt_layer_norm_bwd", wg, cols), st, |module| {
        let args = module.args().ptr("d", d).ptr("xhat", xhat).ptr("rstd", rstd).ptr("dx", dx).u32("cols", cols as u32);
        go(module, &args, [rows as u32, 1, 1], st)
    })
}

/// In place: rows of s [B*H*T, S] scaled, keys >= key_len[b] masked, softmax.
pub unsafe fn mkt_softmax_rows(
    s: *mut f32, rows: usize, t: usize, s_len: usize, h: c_int, key_len: *const u32, scale: f32, st: St,
) -> cudaError_t {
    if rows == 0 || s_len == 0 {
        return 0;
    }
    let ht = (h.max(0) as usize).saturating_mul(t);
    if s.is_null() || rows > i32::MAX as usize || s_len > u32::MAX as usize || (!key_len.is_null() && (ht == 0 || ht > u32::MAX as usize)) {
        return 1;
    }
    let has = u32::from(!key_len.is_null());
    let cached = u32::from(s_len <= 512);
    TRAIN.run(key("mkt_softmax_rows", &[("cached", cached), ("has_key_len", has)]), st, |module| {
        let args = module.args().ptr("s", s).ptr("key_len", if has == 1 { key_len.cast() } else { s as *const f32 })
            .u32("cols", s_len as u32).u32("ht", ht.max(1) as u32).f32("scale", scale);
        go(module, &args, [rows as u32, 1, 1], st)
    })
}

/// dp -> ds in place: ds = p * (dp - sum(dp * p)) * scale.
pub unsafe fn mkt_softmax_bwd_rows(p: *const f32, dp: *mut f32, rows: usize, s_len: usize, scale: f32, st: St) -> cudaError_t {
    if rows == 0 || s_len == 0 {
        return 0;
    }
    if !non_null(&[p, dp]) || rows > i32::MAX as usize || s_len > u32::MAX as usize {
        return 1;
    }
    TRAIN.run(key("mkt_softmax_bwd_rows", &[("cached", u32::from(s_len <= 512))]), st, |module| {
        let args = module.args().ptr("p", p).ptr("dp", dp).u32("cols", s_len as u32).f32("scale", scale);
        go(module, &args, [rows as u32, 1, 1], st)
    })
}

// ---- losses and sums ----------------------------------------------------------------

/// A grid-strided reduction launch over `n` units: at most 1024 workgroups.
fn reduce_grid(n: usize) -> (u32, u32) {
    let b = blocks(n, 256).clamp(1, 1024);
    (b, b * 256)
}

/// Row weights w[r] (null: 1), columns >= col_lim[r / seg] ignored (null: none): the
/// gradient coefficient into g and the loss sum accumulated into out[0].
pub unsafe fn mkt_loss(
    x: *const f32, t: *const f32, w: *const f32, col_lim: *const u32, seg: usize, g: *mut f32, out: *mut f32,
    rows: usize, cols: usize, inv_denom: f32, sq: c_int, st: St,
) -> cudaError_t {
    if rows == 0 || cols == 0 {
        return 0;
    }
    let has_w = u32::from(!w.is_null());
    let has_lim = u32::from(!col_lim.is_null());
    if !non_null(&[x, t, g, out]) || cols > LAUNCH_ELEMENTS || (has_lim == 1 && (seg == 0 || seg > u32::MAX as usize)) {
        return 1;
    }
    let constants = [("sq", u32::from(sq != 0)), ("has_w", has_w), ("has_col_lim", has_lim)];
    TRAIN.run(key("mkt_loss", &constants), st, |module| {
        for (r0, nr) in row_chunks(rows, cols)? {
            let n = nr * cols;
            let (grid, stride) = reduce_grid(n);
            let at = r0 * cols;
            let args = unsafe {
                module.args().ptr("x", x.add(at)).ptr("t", t.add(at)).ptr("g", g.add(at))
                    .ptr("w", if has_w == 1 { w.add(r0) } else { x })
            }
            .ptr("col_lim", if has_lim == 1 { col_lim.cast() } else { x }).ptr("out", out)
            .div("cols", cols as u32).div("seg", seg.max(1) as u32).u32("first", r0 as u32)
            .f32("inv_denom", inv_denom).u32("n", n as u32).u32("stride", stride);
            go(module, &args, [grid, 1, 1], st)?;
        }
        Ok(())
    })
}

pub unsafe fn mkt_bce(x: *const f32, t: *const f32, g: *mut f32, out: *mut f32, n: usize, st: St) -> cudaError_t {
    if n == 0 {
        return 0;
    }
    if !non_null(&[x, t, g, out]) {
        return 1;
    }
    let inv = 1.0 / n as f32;
    TRAIN.run(key("mkt_bce", &[]), st, |module| {
        for (f, count) in row_chunks(n, 1)? {
            let (grid, stride) = reduce_grid(count);
            let args = unsafe { module.args().ptr("x", x.add(f)).ptr("t", t.add(f)).ptr("g", g.add(f)) }
                .ptr("out", out).f32("inv", inv).u32("n", count as u32).u32("stride", stride);
            go(module, &args, [grid, 1, 1], st)?;
        }
        Ok(())
    })
}

/// out[0] += sum g^2.
pub unsafe fn mkt_sumsq(g: *const f32, n: usize, out: *mut f32, st: St) -> cudaError_t {
    if n == 0 {
        return 0;
    }
    if !non_null(&[g, out]) {
        return 1;
    }
    let v4 = n % 4 == 0 && aligned16(&[g]);
    TRAIN.run(key("mkt_sumsq", &[("v4", u32::from(v4))]), st, |module| {
        for (f, count) in row_chunks(n, 1)? {
            let units = if v4 { count / 4 } else { count };
            let (grid, stride) = reduce_grid(units);
            let args = unsafe { module.args().ptr("g", g.add(f)).ptr("g4", g.add(f)) }
                .ptr("out", out).u32("n", units as u32).u32("stride", stride);
            go(module, &args, [grid, 1, 1], st)?;
        }
        Ok(())
    })
}

// ---- RoPE and attention layout -----------------------------------------------------

/// Per head, pairs (q, q + dh/2); position = row index in its segment; sign +1
/// forward, -1 the inverse rotation; y (=|+=).
pub unsafe fn mkt_rope(
    x: *const f32, y: *mut f32, rows: usize, c: usize, heads: c_int, seg: usize, sign: f32, acc: c_int, st: St,
) -> cudaError_t {
    let heads = heads.max(0) as usize;
    if rows == 0 || heads == 0 {
        return 0;
    }
    let dh = c / heads;
    let half = dh / 2;
    if half == 0 {
        return 0;
    }
    if !non_null(&[x, y]) || seg == 0 || seg > u32::MAX as usize || rows > u32::MAX as usize || c > LAUNCH_ELEMENTS {
        return 1;
    }
    TRAIN.run(key("mkt_rope", &[("acc", u32::from(acc != 0))]), st, |module| {
        for (r0, nr) in row_chunks(rows, c)? {
            let n = nr * heads * half;
            let args = unsafe { module.args().ptr("x", x.add(r0 * c)).ptr("y", y.add(r0 * c)) }
                .div("hh", (heads * half) as u32).div("half", half as u32).div("seg", seg as u32)
                .u32("first", r0 as u32).u32("channels", c as u32).u32("dh", dh as u32).f32("sign", sign)
                .u32("n", n as u32);
            go(module, &args, [blocks(n, 256), 1, 1], st)?;
        }
        Ok(())
    })
}

fn heads(merge: u32, acc: u32, x: *const f32, y: *mut f32, b: usize, t: usize, h: c_int, dh: c_int, st: St) -> cudaError_t {
    let (h, dh) = (h.max(0) as usize, dh.max(0) as usize);
    let per_item = t * h * dh;
    if b == 0 || per_item == 0 {
        return 0;
    }
    if !non_null(&[x, y]) || per_item > LAUNCH_ELEMENTS {
        return 1;
    }
    TRAIN.run(key("mkt_heads", &[("merge", merge), ("acc", acc)]), st, |module| {
        for (b0, nb) in row_chunks(b, per_item)? {
            let n = nb * per_item;
            let at = b0 * per_item;
            let args = unsafe { module.args().ptr("x", x.add(at)).ptr("y", y.add(at)) }
                .div("dh", dh as u32).div("t", t as u32).div("h", h as u32).u32("tt", t as u32)
                .u32("heads", h as u32).u32("n", n as u32);
            go(module, &args, [blocks(n, 256), 1, 1], st)?;
        }
        Ok(())
    })
}

/// [B*T, H*dh] -> [B, H, T, dh].
pub unsafe fn mkt_split_heads(x: *const f32, y: *mut f32, b: usize, t: usize, h: c_int, dh: c_int, st: St) -> cudaError_t {
    heads(0, 0, x, y, b, t, h, dh, st)
}
/// [B, H, T, dh] -> [B*T, H*dh] (=|+=).
pub unsafe fn mkt_merge_heads(x: *const f32, y: *mut f32, b: usize, t: usize, h: c_int, dh: c_int, acc: c_int, st: St) -> cudaError_t {
    heads(1, u32::from(acc != 0), x, y, b, t, h, dh, st)
}

// ---- the vocoder's source filter -----------------------------------------------------

pub unsafe fn mkt_hn_filter(
    gh: *const f32, gn: *const f32, pa: *const f32, pb: *const f32, hr: *const f32, hi: *const f32, nr: *const f32,
    ni: *const f32, y: *mut f32, rows: usize, f: usize, st: St,
) -> cudaError_t {
    if rows == 0 || f == 0 {
        return 0;
    }
    let inputs = [gh, gn, pa, pb, hr, hi, nr, ni];
    if !non_null(&inputs) || y.is_null() || f > LAUNCH_ELEMENTS / 2 {
        return 1;
    }
    TRAIN.run(key("mkt_hn_filter", &[]), st, |module| {
        for (r0, cnt) in row_chunks(rows, 2 * f)? {
            let n = cnt * f;
            let mut args = module.args();
            for (name, p) in ["gh", "gn", "pa", "pb", "hr", "hi", "nr", "ni"].into_iter().zip(inputs) {
                args = args.ptr(name, unsafe { p.add(r0 * f) });
            }
            let args = args.ptr("y", unsafe { y.add(r0 * 2 * f) }).div("f", f as u32).u32("bins", f as u32).u32("n", n as u32);
            go(module, &args, [blocks(n, 256), 1, 1], st)?;
        }
        Ok(())
    })
}

/// The gradients of hn_filter into each non-null dgh, dgn, dpa, dpb (+=).
pub unsafe fn mkt_hn_filter_bwd(
    d: *const f32, gh: *const f32, gn: *const f32, pa: *const f32, pb: *const f32, hr: *const f32, hi: *const f32,
    nr: *const f32, ni: *const f32, dgh: *mut f32, dgn: *mut f32, dpa: *mut f32, dpb: *mut f32, rows: usize, f: usize,
    st: St,
) -> cudaError_t {
    let outputs = [dgh, dgn, dpa, dpb];
    let mask = outputs.iter().enumerate().fold(0, |m, (i, p)| if p.is_null() { m } else { m | 1 << i });
    if rows == 0 || f == 0 || mask == 0 {
        return 0;
    }
    let inputs = [gh, gn, pa, pb, hr, hi, nr, ni];
    if !non_null(&inputs) || d.is_null() || f > LAUNCH_ELEMENTS / 2 {
        return 1;
    }
    TRAIN.run(key("mkt_hn_filter_bwd", &[("mask", mask)]), st, |module| {
        for (r0, cnt) in row_chunks(rows, 2 * f)? {
            let n = cnt * f;
            let mut args = module.args().ptr("d", unsafe { d.add(r0 * 2 * f) });
            for (name, p) in ["gh", "gn", "pa", "pb", "hr", "hi", "nr", "ni"].into_iter().zip(inputs) {
                args = args.ptr(name, unsafe { p.add(r0 * f) });
            }
            for (name, p) in ["dgh", "dgn", "dpa", "dpb"].into_iter().zip(outputs) {
                args = args.ptr(name, if p.is_null() { d } else { unsafe { p.add(r0 * f) } });
            }
            let args = args.div("f", f as u32).u32("bins", f as u32).u32("n", n as u32);
            go(module, &args, [blocks(n, 256), 1, 1], st)?;
        }
        Ok(())
    })
}

// ---- FFT and the STFT family ----------------------------------------------------------

const FFT_NAMES: [&str; 12] = [
    "mkt_fft_2", "mkt_fft_4", "mkt_fft_8", "mkt_fft_16", "mkt_fft_32", "mkt_fft_64", "mkt_fft_128", "mkt_fft_256",
    "mkt_fft_512", "mkt_fft_1024", "mkt_fft_2048", "mkt_fft_4096",
];

/// In place, `batch` transforms of n (a power of two, 2..=4096) values: forward
/// e^{-i}, inverse e^{+i}, unscaled.
pub unsafe fn mkt_fft(re: *mut f32, im: *mut f32, batch: usize, n: c_int, inverse: c_int, st: St) -> cudaError_t {
    if !(2..=4096).contains(&n) || n & (n - 1) != 0 {
        return 1;
    }
    if batch == 0 {
        return 0;
    }
    if !non_null(&[re, im]) {
        return 1;
    }
    let n = n as usize;
    let name = FFT_NAMES[n.trailing_zeros() as usize - 1];
    TRAIN.run(key(name, &[("inverse", u32::from(inverse != 0))]), st, |module| {
        for (b0, nb) in row_chunks(batch, 1)? {
            let args = unsafe { module.args().ptr("re", re.add(b0 * n)).ptr("im", im.add(b0 * n)) };
            go(module, &args, [nb as u32, 1, 1], st)?;
        }
        Ok(())
    })
}

/// Frames of B waveforms (`len` samples each) into [B*frames, n] with the window and
/// an optional per-sample gain (null: 1), im = 0.
pub unsafe fn mkt_frame(
    x: *const f32, gain: *const f32, win: *const f32, re: *mut f32, im: *mut f32, b: usize, len: usize, frames: usize,
    n: c_int, hop: c_int, st: St,
) -> cudaError_t {
    let nn = n.max(0) as usize;
    let per_item = frames * nn;
    if b == 0 || per_item == 0 {
        return 0;
    }
    if !non_null(&[x, win, re, im]) || hop < 0 || per_item > LAUNCH_ELEMENTS || len > u32::MAX as usize {
        return 1;
    }
    let has_gain = u32::from(!gain.is_null());
    TRAIN.run(key("mkt_frame", &[("has_gain", has_gain)]), st, |module| {
        for (b0, nb) in row_chunks(b, per_item)? {
            let count = nb * per_item;
            let at = b0 * per_item;
            let args = unsafe { module.args().ptr("x", x.add(b0 * len)).ptr("re", re.add(at)).ptr("im", im.add(at)) }
                .ptr("win", win).ptr("gain", if has_gain == 1 { gain } else { win })
                .div("nn", nn as u32).div("fr", frames as u32).u32("frames", frames as u32).u32("len", len as u32).u32("hop", hop as u32)
                .u32("n", count as u32);
            go(module, &args, [blocks(count, 256), 1, 1], st)?;
        }
        Ok(())
    })
}

/// op 0 half, 1 half_c (full -> half), 2 hermitian (half -> full).
fn spectrum(
    op: u32, sre: *const f32, sim: *const f32, dre: *mut f32, dim: *mut f32, rows: usize, n: c_int, scale: f32,
    c_edge: f32, c_mid: f32, st: St,
) -> cudaError_t {
    let nn = n.max(0) as usize;
    let bins = nn / 2 + 1;
    if rows == 0 || nn == 0 {
        return 0;
    }
    if !non_null(&[sre, sim, dre, dim]) || nn > LAUNCH_ELEMENTS {
        return 1;
    }
    let (src_row, dst_row) = if op == 2 { (bins, nn) } else { (nn, bins) };
    TRAIN.run(key("mkt_spectrum", &[("op", op)]), st, |module| {
        for (r0, nr) in row_chunks(rows, nn)? {
            let count = nr * dst_row;
            let args = unsafe {
                module.args().ptr("sre", sre.add(r0 * src_row)).ptr("sim", sim.add(r0 * src_row))
                    .ptr("dre", dre.add(r0 * dst_row)).ptr("dim", dim.add(r0 * dst_row))
            }
            .div("w", dst_row as u32).u32("width", dst_row as u32).u32("nn", nn as u32).u32("bins", bins as u32)
            .f32("scale", scale).f32("c_edge", c_edge).f32("c_mid", c_mid).u32("n", count as u32);
            go(module, &args, [blocks(count, 256), 1, 1], st)?;
        }
        Ok(())
    })
}

/// Full-spectrum [rows, n] -> half [rows, n/2 + 1], scaled.
pub unsafe fn mkt_half(fr: *const f32, fi: *const f32, hr: *mut f32, hi: *mut f32, rows: usize, n: c_int, scale: f32, st: St) -> cudaError_t {
    spectrum(0, fr, fi, hr, hi, rows, n, scale, 0.0, 0.0, st)
}
/// Full -> half with c_edge at DC/Nyquist (imaginary zeroed) and c_mid elsewhere.
pub unsafe fn mkt_half_c(
    fr: *const f32, fi: *const f32, hr: *mut f32, hi: *mut f32, rows: usize, n: c_int, c_edge: f32, c_mid: f32, st: St,
) -> cudaError_t {
    spectrum(1, fr, fi, hr, hi, rows, n, 0.0, c_edge, c_mid, st)
}
/// Weighted half spectrum -> Hermitian full spectrum.
pub unsafe fn mkt_hermitian(
    hr: *const f32, hi: *const f32, fr: *mut f32, fi: *mut f32, rows: usize, n: c_int, c_edge: f32, c_mid: f32, st: St,
) -> cudaError_t {
    spectrum(2, hr, hi, fr, fi, rows, n, 0.0, c_edge, c_mid, st)
}

/// y[b, s] (=|+=) norm[s] * sum_f win[k] * fr[(b, f), k] * scale (norm null: 1).
pub unsafe fn mkt_overlap_add(
    fr: *const f32, win: *const f32, norm: *const f32, y: *mut f32, b: usize, len: usize, frames: usize, n: c_int,
    hop: c_int, scale: f32, acc: c_int, st: St,
) -> cudaError_t {
    if b == 0 || len == 0 {
        return 0;
    }
    if !non_null(&[fr, win, y]) || hop <= 0 || n < 0 || len > LAUNCH_ELEMENTS || frames > u32::MAX as usize
        || len + (n as usize) + (hop as usize) > u32::MAX as usize
    {
        return 1;
    }
    let has_norm = u32::from(!norm.is_null());
    let per_item = frames * n as usize;
    TRAIN.run(key("mkt_overlap_add", &[("has_norm", has_norm), ("acc", u32::from(acc != 0))]), st, |module| {
        for (b0, nb) in row_chunks(b, len)? {
            let count = nb * len;
            let args = unsafe { module.args().ptr("fr", fr.add(b0 * per_item)).ptr("y", y.add(b0 * len)) }
                .ptr("win", win).ptr("norm", if has_norm == 1 { norm } else { win })
                .div("len", len as u32).div("hop", hop as u32).u32("frames", frames as u32).u32("nn", n as u32)
                .f32("scale", scale).u32("n", count as u32);
            go(module, &args, [blocks(count, 256), 1, 1], st)?;
        }
        Ok(())
    })
}

fn split_ri(join: u32, y: *mut f32, re: *mut f32, im: *mut f32, rows: usize, f: usize, st: St) -> cudaError_t {
    if rows == 0 || f == 0 {
        return 0;
    }
    if !non_null(&[y, re, im]) || f > LAUNCH_ELEMENTS / 2 {
        return 1;
    }
    TRAIN.run(key("mkt_split_ri", &[("join", join)]), st, |module| {
        for (r0, nr) in row_chunks(rows, 2 * f)? {
            let n = nr * f;
            let args = unsafe { module.args().ptr("y", y.add(r0 * 2 * f)).ptr("re", re.add(r0 * f)).ptr("im", im.add(r0 * f)) }
                .div("f", f as u32).u32("bins", f as u32).u32("n", n as u32);
            go(module, &args, [blocks(n, 256), 1, 1], st)?;
        }
        Ok(())
    })
}

/// Deinterleave [rows, 2F] (re | im) into separate [rows, F] planes.
pub unsafe fn mkt_split_ri(y: *const f32, re: *mut f32, im: *mut f32, rows: usize, f: usize, st: St) -> cudaError_t {
    split_ri(0, y as *mut f32, re, im, rows, f, st)
}
/// y[r, q] += re[r, q], y[r, F + q] += im[r, q].
pub unsafe fn mkt_join_ri_acc(re: *const f32, im: *const f32, y: *mut f32, rows: usize, f: usize, st: St) -> cudaError_t {
    split_ri(1, y, re as *mut f32, im as *mut f32, rows, f, st)
}

// ---- monotonic alignment search ------------------------------------------------------

/// logp[b, i, j] = dot[b, i, j] - 0.5 |mu_bi|^2 - 0.5 |mel_bj|^2 (in place over dot).
pub unsafe fn mkt_mas_logp(dot: *mut f32, mu: *const f32, mel: *const f32, b: usize, n: c_int, t: c_int, d: c_int, st: St) -> cudaError_t {
    let (n, t, d) = (n.max(0) as usize, t.max(0) as usize, d.max(0) as usize);
    if b == 0 || n == 0 || t == 0 {
        return 0;
    }
    if !non_null(&[dot, mu, mel]) || n > u32::MAX as usize - 16 || t > u32::MAX as usize - 16 || n.div_ceil(16) > 65535 {
        return 1;
    }
    TRAIN.run(key("mkt_mas_logp", &[]), st, |module| {
        for (b0, nb) in row_chunks(b, 1)?.into_iter().flat_map(|(f, c)| (f..f + c).step_by(65535).map(move |s| (s, 65535.min(f + c - s)))) {
            let args = unsafe {
                module.args().ptr("dot", dot.add(b0 * n * t)).ptr("mu", mu.add(b0 * n * d)).ptr("mel", mel.add(b0 * t * d))
            }
            .u32("nn", n as u32).u32("tt", t as u32).u32("dd", d as u32);
            go(module, &args, [blocks(t, 16), blocks(n, 16), nb as u32], st)?;
        }
        Ok(())
    })
}

/// Durations -> the encoder row of every frame (padded frames: the item's last row)
/// and ln(1 + frames) per token.
pub unsafe fn mkt_dur_to_idx(dur: *const u32, idx: *mut u32, logdur: *mut f32, b: usize, n: c_int, t: c_int, st: St) -> cudaError_t {
    if b == 0 {
        return 0;
    }
    if dur.is_null() || idx.is_null() || logdur.is_null() || n < 0 || t < 0
        || (b as u64) * (n.max(t) as u64) > u64::from(u32::MAX)
    {
        return 1;
    }
    TRAIN.run(key("mkt_dur_to_idx", &[]), st, |module| {
        let args = module.args().ptr("dur", dur).ptr("idx", idx).ptr("logdur", logdur).u32("batch", b as u32)
            .u32("nn", n as u32).u32("tt", t as u32);
        go(module, &args, [blocks(b, 64), 1, 1], st)
    })
}

/// Monotonic alignment over logp [B, N, T]: each token's frame count into dur [B, N].
pub unsafe fn mkt_mas(
    logp: *mut f32, n_tok: *const u32, n_frame: *const u32, dur: *mut u32, b: usize, n: c_int, t: c_int, st: St,
) -> cudaError_t {
    if b == 0 {
        return 0;
    }
    if logp.is_null() || n_tok.is_null() || n_frame.is_null() || dur.is_null() || n < 0 || t < 0 || b > i32::MAX as usize {
        return 1;
    }
    TRAIN.run(key("mkt_mas", &[]), st, |module| {
        let args = module.args().ptr("logp", logp).ptr("n_tok", n_tok).ptr("n_frame", n_frame).ptr("dur", dur)
            .u32("nn", n as u32).u32("tt", t as u32);
        go(module, &args, [b as u32, 1, 1], st)
    })
}

// ---- preloading ----------------------------------------------------------------------

/// Every specialization the entry points launch for ordinary shapes (all ops, both
/// vector widths, all FFT sizes), so a later CUDA graph capture compiles nothing.
pub fn train_kernel_variants() -> Vec<KernelKey> {
    let mut keys = Vec::new();
    for v4 in 0..2 {
        for op in 0..7 {
            keys.push(key("mkt_act", &[("op", op), ("v4", v4)]));
            keys.push(key("mkt_act_bwd", &[("op", op), ("v4", v4)]));
        }
        for op in 0..11 {
            keys.push(key("mkt_ew", &[("op", op), ("v4", v4)]));
        }
        for op in 0..5 {
            keys.push(key("mkt_bcast", &[("op", op), ("v4", v4)]));
        }
        for has in 0..2 {
            keys.push(key("mkt_adamw", &[("has_gscale", has), ("v4", v4)]));
        }
        keys.push(key("mkt_mag_bwd", &[("v4", v4)]));
        keys.push(key("mkt_gather_rows", &[("v4", v4)]));
        keys.push(key("mkt_sumsq", &[("v4", v4)]));
        keys.push(key("mkt_randn", &[("v4", 0)]));
        keys.push(key("mkt_harmonic", &[("v4", 0)]));
    }
    keys.extend([
        key("mkt_axpy_scalar", &[]), key("mkt_clip_scale", &[]), key("mkt_row_dot_acc", &[]),
        key("mkt_scatter_rows_acc", &[]), key("mkt_im2col", &[]), key("mkt_col2im_acc", &[]),
        key("mkt_dwconv_bwd_w", &[]), key("mkt_bce", &[]), key("mkt_mas_logp", &[]), key("mkt_dur_to_idx", &[]),
        key("mkt_mas", &[]),
    ]);
    for b in 0..2 {
        keys.push(key("mkt_col_dot_acc", &[("has_x", b)]));
        keys.push(key("mkt_copy_cols", &[("acc", b)]));
        keys.push(key("mkt_dwconv", &[("bwd", b)]));
        keys.push(key("mkt_rope", &[("acc", b)]));
        keys.push(key("mkt_softmax_bwd_rows", &[("cached", b)]));
        keys.push(key("mkt_split_ri", &[("join", b)]));
        keys.push(key("mkt_frame", &[("has_gain", b)]));
        for c in 0..2 {
            keys.push(key("mkt_softmax_rows", &[("cached", b), ("has_key_len", c)]));
            keys.push(key("mkt_overlap_add", &[("has_norm", b), ("acc", c)]));
        }
        for wg in [128, 256] {
            for name in ["mkt_layer_norm", "mkt_layer_norm_bwd"] {
                keys.push(key(name, &[("workgroup_size", wg), ("warps", wg / 32), ("cached", b)]));
            }
        }
        for name in FFT_NAMES {
            keys.push(key(name, &[("inverse", b)]));
        }
    }
    keys.extend([key("mkt_heads", &[("merge", 0), ("acc", 0)]), key("mkt_heads", &[("merge", 1), ("acc", 0)]),
        key("mkt_heads", &[("merge", 1), ("acc", 1)])]);
    for op in 0..3 {
        keys.push(key("mkt_spectrum", &[("op", op)]));
    }
    for sq in 0..2 {
        for w in 0..2 {
            for lim in 0..2 {
                keys.push(key("mkt_loss", &[("sq", sq), ("has_w", w), ("has_col_lim", lim)]));
            }
        }
    }
    for mask in 1..16 {
        keys.push(key("mkt_hn_filter_bwd", &[("mask", mask)]));
    }
    keys.push(key("mkt_hn_filter", &[]));
    keys
}

/// Compiles and loads every training kernel variant on device `ordinal`.
pub fn preload_train(ordinal: i32) -> Result<(), String> {
    TRAIN.preload(ordinal, train_kernel_variants())
}
