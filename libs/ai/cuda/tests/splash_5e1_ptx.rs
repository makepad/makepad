//! Slice 5e1 kernels (`kernels/splash/geometry.splash`, `paint_extras.splash`,
//! `train.splash`): offline PTX emission checks for every launched specialization.
use makepad_ai_cuda::geometry_ops::GeometryCamera;
use makepad_ai_cuda::ptx_library::Library;
use makepad_ai_cuda::splash_geom_paint::{geom_paint_kernel_variants, GEOM_PAINT_SPLASH_SOURCES};
use makepad_ai_cuda::splash_llm::KernelKey;
use makepad_ai_cuda::splash_train::{train_kernel_variants, TRAIN_SPLASH_SOURCES};
use makepad_script::shader_ir_compute::PtxArch;

#[allow(dead_code)]
#[path = "splash_5e1/cpu.rs"]
mod cpu;

fn ptx_of(lib: &mut Library, key: &KernelKey, arch: PtxArch) -> String {
    let compiled = lib
        .compile_constants(key.name, arch, key.constants())
        .unwrap_or_else(|e| panic!("{} {:?} {arch:?}: {e}", key.name, key.constants()));
    compiled.code.as_text().unwrap().to_string()
}

/// Bytes of static shared memory the PTX declares.
fn shared_bytes(ptx: &str) -> usize {
    ptx.lines()
        .filter_map(|l| {
            let l = l.trim_start();
            let rest = l.strip_prefix(".shared ")?;
            let width: usize = rest.split(".b").nth(1).or(rest.split(".f").nth(1)).or(rest.split(".u").nth(1))?
                .split_whitespace().next()?.parse().ok()?;
            let count: usize = rest.split('[').nth(1)?.split(']').next()?.parse().ok()?;
            Some(width / 8 * count)
        })
        .sum()
}

const ATOMIC: [&str; 6] =
    ["mkt_col_dot_acc", "mkt_scatter_rows_acc", "mkt_dwconv_bwd_w", "mkt_loss", "mkt_bce", "mkt_sumsq"];
const NO_U64_DIV: [&str; 9] = [
    "paint_transpose_f32", "paint_heads_f32", "paint_gn_apply_f32", "mkt_bcast", "mkt_rope", "mkt_heads",
    "mkt_mas_logp", "paint_gn_stats_f32", "paint_scale_f32",
];

#[test]
fn emit_all_5e1_kernels_clean_ptx() {
    let sets: [(&[(&str, &str)], Vec<KernelKey>); 2] = [
        (GEOM_PAINT_SPLASH_SOURCES, geom_paint_kernel_variants()),
        (TRAIN_SPLASH_SOURCES, train_kernel_variants()),
    ];
    let expected = 2 * sets.iter().map(|(_, keys)| keys.len()).sum::<usize>();
    let mut checked = 0;
    for (sources, keys) in sets {
        let mut lib = Library::new(sources).unwrap();
        for arch in [PtxArch::Sm89, PtxArch::Sm120] {
            for key in &keys {
                let ptx = ptx_of(&mut lib, key, arch);
                checked += 1;
                let what = format!("{} {:?} {arch:?}", key.name, key.constants());
                assert!(!ptx.contains(".local "), "{what}: .local memory");
                assert!(!ptx.contains(".f64"), "{what}: f64 arithmetic");
                assert!(shared_bytes(&ptx) <= 49152, "{what}: {} B of shared memory", shared_bytes(&ptx));
                if ATOMIC.contains(&key.name) {
                    assert!(ptx.contains("red.global.add.f32"), "{what}: no red.global.add.f32");
                    assert!(!ptx.contains("atom.global.add.f32"), "{what}: returning atomic");
                }
                if NO_U64_DIV.contains(&key.name) {
                    assert!(!ptx.contains("div.u64") && !ptx.contains("rem.u64"), "{what}: 64-bit division");
                }
                if key.name.starts_with("mkt_fft_") {
                    assert!(ptx.contains("brev.b32"), "{what}: no bit reversal");
                    for op in ["div.u32", "rem.u32", "div.s32", "rem.s32"] {
                        assert!(!ptx.contains(op), "{what}: {op}");
                    }
                }
                if matches!(key.name, "paint_transpose_f32" | "mkt_softmax_rows") || key.name.starts_with("mkt_fft_") {
                    assert!(!ptx.contains("cvta.to.shared.u64"), "{what}: 64-bit shared addressing");
                }
            }
        }
    }
    assert_eq!(checked, expected);
    // Every FFT size, every loss and filter-gradient variant.
    assert!(expected > 2 * 150, "only {expected} variants listed");
}

#[test]
fn geometry_camera_layout() {
    assert_eq!(size_of::<GeometryCamera>(), 80);
    assert_eq!(std::mem::offset_of!(GeometryCamera, k), 0);
    assert_eq!(std::mem::offset_of!(GeometryCamera, rotation), 16);
    assert_eq!(std::mem::offset_of!(GeometryCamera, translation), 52);
    assert_eq!(std::mem::offset_of!(GeometryCamera, width), 64);
    assert_eq!(std::mem::offset_of!(GeometryCamera, height), 68);
    assert_eq!(std::mem::offset_of!(GeometryCamera, offset), 72);
}

// ---------------------------------------------------------------------------------
// GPU parity against the CPU reference (Linux/Windows with a driver).

mod gpu {
    #![allow(clippy::too_many_arguments)]
    use super::cpu;
    use makepad_ai_cuda::cudaStream_t;
    use makepad_ai_cuda::geometry_ops::{GeometryCamera, GeometryParams, GeometrySweep};
    use makepad_ai_cuda::ptx_driver::PtxDevice;
    use std::ptr::{null, null_mut};
    use std::sync::Arc;

    /// The Splash entry points, under the names of the C launchers they replaced.
    mod splash {
        pub use makepad_ai_cuda::splash_geom_paint::*;
        pub use makepad_ai_cuda::splash_train::*;
    }

    macro_rules! call {
        ($f:ident($($a:expr),* $(,)?)) => {
            unsafe { splash::$f($($a),*) }
        };
    }

    // -----------------------------------------------------------------------------
    // Device buffers and data.

    fn device() -> Option<Arc<PtxDevice>> {
        match PtxDevice::primary(0) {
            Ok(device) => {
                device.make_current().unwrap();
                Some(device)
            }
            Err(e) => {
                eprintln!("no CUDA device, GPU parity skipped: {e}");
                None
            }
        }
    }

    fn raw<T: Copy>(values: &[T]) -> Vec<u8> {
        let bytes = std::mem::size_of_val(values);
        unsafe { std::slice::from_raw_parts(values.as_ptr().cast::<u8>(), bytes) }.to_vec()
    }

    struct Buf {
        device: Arc<PtxDevice>,
        at: u64,
        bytes: usize,
    }

    impl Buf {
        fn new(device: &Arc<PtxDevice>, bytes: usize) -> Self {
            let at = device.alloc(bytes.max(16)).unwrap();
            device.memset_u8(at, 0, bytes.max(16), null_mut()).unwrap();
            Self { device: device.clone(), at, bytes }
        }
        fn of<T: Copy>(device: &Arc<PtxDevice>, values: &[T]) -> Self {
            let b = Self::new(device, std::mem::size_of_val(values));
            b.device.upload(b.at, &raw(values), null_mut()).unwrap();
            b
        }
        fn p<T>(&self) -> *mut T {
            self.at as usize as *mut T
        }
        fn words(&self) -> Vec<u32> {
            self.device.sync_stream(null_mut()).unwrap();
            let mut out = vec![0; self.bytes];
            self.device.download(&mut out, self.at, null_mut()).unwrap();
            out.chunks_exact(4).map(|b| u32::from_le_bytes(b.try_into().unwrap())).collect()
        }
    }

    impl Drop for Buf {
        fn drop(&mut self) {
            let _ = self.device.free(self.at);
        }
    }

    struct Rng(u64);

    impl Rng {
        fn u32(&mut self) -> u32 {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (self.0 >> 33) as u32
        }
        /// Uniform in [-1, 1).
        fn f(&mut self) -> f32 {
            (self.u32() >> 8) as f32 / 8388608.0 - 1.0
        }
        fn fs(&mut self, n: usize, scale: f32) -> Vec<f32> {
            (0..n).map(|_| self.f() * scale).collect()
        }
        fn below(&mut self, n: u32) -> u32 {
            self.u32() % n.max(1)
        }
    }

    fn f32s(words: &[u32]) -> Vec<f32> {
        words.iter().map(|w| f32::from_bits(*w)).collect()
    }
    fn words(values: &[f32]) -> Vec<u32> {
        values.iter().map(|v| v.to_bits()).collect()
    }
    fn as_f32(v: &mut [u32]) -> &mut [f32] {
        unsafe { std::slice::from_raw_parts_mut(v.as_mut_ptr().cast::<f32>(), v.len()) }
    }

    /// An output buffer's initial words and how its results compare.
    struct Out {
        init: Vec<u32>,
        exact: bool,
        /// A PatchMatch map: [depth, nx, ny, nz, cost] per pixel.
        map: bool,
    }
    fn out_f(values: Vec<f32>) -> Out {
        Out { init: words(&values), exact: false, map: false }
    }
    fn out_u(values: Vec<u32>) -> Out {
        Out { init: values, exact: true, map: false }
    }
    fn out_map(values: Vec<f32>) -> Out {
        Out { init: words(&values), exact: false, map: true }
    }

    /// PatchMatch keeps the cheapest hypothesis per pixel. Rounding apart by an
    /// ulp can flip a choice between two hypotheses of (nearly) equal cost; that
    /// pixel then differs in depth and normal. A tie in the propagation step also
    /// sends the refinement that follows to other random candidates, so that
    /// pixel's cost may differ too (seen: two neighbours 4e-7 apart in cost,
    /// ordered one way on the device and the other on the host). Every other
    /// pixel agrees within `tol`, and such pixels stay rare: at most one in 500.
    fn map_err(a: &[f32], b: &[f32], tol: f64) -> Option<String> {
        let close = |x: f32, y: f32| (x as f64 - y as f64).abs() / (y as f64).abs().max(1.0) <= tol;
        let pixels = a.len() / 5;
        let mut ties = 0;
        for p in 0..pixels {
            let (x, y) = (&a[p * 5..p * 5 + 5], &b[p * 5..p * 5 + 5]);
            if !(0..5).all(|i| close(x[i], y[i])) {
                ties += 1;
            }
        }
        (ties * 500 > pixels).then(|| format!("{ties} of {pixels} pixels flip between near-equal hypotheses"))
    }

    /// Largest |a - b| / max(1, |b|) over two f32 outputs (NaNs must match), the
    /// count of values over `tol` and the first of them.
    fn rel_err(label: &str, a: &[f32], b: &[f32], tol: f64) -> (f64, usize, usize) {
        assert_eq!(a.len(), b.len(), "{label}: lengths");
        let (mut worst, mut over, mut first) = (0.0f64, 0, usize::MAX);
        for (i, (x, y)) in a.iter().zip(b).enumerate() {
            if x.is_nan() || y.is_nan() || x.is_infinite() || y.is_infinite() {
                assert!(x.to_bits() == y.to_bits() || (x.is_nan() && y.is_nan()), "{label}[{i}]: {x} vs {y}");
                continue;
            }
            let e = (*x as f64 - *y as f64).abs() / (*y as f64).abs().max(1.0);
            worst = worst.max(e);
            if e > tol {
                over += 1;
                first = first.min(i);
            }
        }
        (worst, over, first)
    }

    struct Parity {
        device: Arc<PtxDevice>,
        failures: Vec<String>,
        checked: usize,
    }

    impl Parity {
        /// Runs `launch` on fresh device copies of `outs` and compares the result
        /// with `cpu` applied to the initial words, within `tol`.
        fn check(
            &mut self, label: &str, tol: f64, outs: Vec<Out>,
            launch: &dyn Fn(&[*mut f32]) -> i32, cpu: &dyn Fn(&mut [Vec<u32>]),
        ) {
            self.checked += 1;
            let bufs: Vec<Buf> = outs.iter().map(|o| Buf::of(&self.device, &o.init)).collect();
            let ptrs: Vec<*mut f32> = bufs.iter().map(|b| b.p()).collect();
            let rc = launch(&ptrs);
            if rc != 0 {
                self.failures.push(format!("{label}: status {rc}"));
                return;
            }
            let a: Vec<Vec<u32>> = bufs.iter().map(|b| b.words()).collect();
            let mut b: Vec<Vec<u32>> = outs.iter().map(|o| o.init.clone()).collect();
            cpu(&mut b);
            for (k, out) in outs.iter().enumerate() {
                if out.map {
                    if let Some(e) = map_err(&f32s(&a[k]), &f32s(&b[k]), tol) {
                        self.failures.push(format!("{label} out {k} vs cpu: {e}"));
                    }
                } else if out.exact {
                    if a[k] != b[k] {
                        let i = a[k].iter().zip(&b[k]).position(|(x, y)| x != y).unwrap_or(0);
                        self.failures.push(format!("{label} out {k} vs cpu: word {i} differs"));
                    }
                } else {
                    let (fa, fb) = (f32s(&a[k]), f32s(&b[k]));
                    let (e, over, i) = rel_err(label, &fa, &fb, tol);
                    if e > tol {
                        self.failures.push(format!(
                            "{label} out {k} vs cpu: error {e:.3e} > {tol:.0e} in {over} of {} values, first [{i}] {} vs {}",
                            fa.len(), fa[i], fb[i]));
                    }
                }
            }
        }
    }

    #[test]
    fn parity_train_all_57() {
        let Some(device) = device() else { return };
        let mut t = Parity { device: device.clone(), failures: Vec::new(), checked: 0 };
        let mut r = Rng(5);
        let st: cudaStream_t = null_mut();
        let up = |v: &[f32]| Buf::of(&device, v);
        let upu = |v: &[u32]| Buf::of(&device, v);
        const T: f64 = 1e-5;

        // Flat elementwise, odd (scalar path) and vec4 lengths.
        for n in [4099usize, 4096] {
            let xv = r.fs(n, 3.0);
            let dv = r.fs(n, 1.0);
            let pos: Vec<f32> = r.fs(n, 1.0).iter().map(|v| v.abs() * 4.0).collect();
            let (x, d, p) = (up(&xv), up(&dv), up(&pos));
            let y0 = r.fs(n, 1.0);
            for op in 0..8 {
                t.check(&format!("act_fwd op{op} n{n}"), 1e-5, vec![out_f(y0.clone())],
                    &|o| call!(mkt_act_fwd(x.p(), o[0], n, op, st)),
                    &|o| cpu::act_fwd(&xv, as_f32(&mut o[0]), n, op));
                t.check(&format!("act_bwd op{op} n{n}"), 1e-5, vec![out_f(y0.clone())],
                    &|o| call!(mkt_act_bwd(x.p(), d.p(), o[0], n, op, st)),
                    &|o| cpu::act_bwd(&xv, &dv, as_f32(&mut o[0]), n, op));
            }
            t.check(&format!("add n{n}"), T, vec![out_f(y0.clone())],
                &|o| call!(mkt_add(x.p(), d.p(), o[0], n, st)), &|o| cpu::add(&xv, &dv, as_f32(&mut o[0]), n));
            t.check(&format!("mul n{n}"), T, vec![out_f(y0.clone())],
                &|o| call!(mkt_mul(x.p(), d.p(), o[0], n, st)), &|o| cpu::mul(&xv, &dv, as_f32(&mut o[0]), n));
            t.check(&format!("scale n{n}"), T, vec![out_f(y0.clone())],
                &|o| call!(mkt_scale(x.p(), o[0], 0.37, n, st)), &|o| cpu::scale(&xv, as_f32(&mut o[0]), 0.37, n));
            t.check(&format!("axpy n{n}"), T, vec![out_f(y0.clone())],
                &|o| call!(mkt_axpy(x.p(), o[0], -1.25, n, st)), &|o| cpu::axpy(&xv, as_f32(&mut o[0]), -1.25, n));
            t.check(&format!("mul_acc n{n}"), T, vec![out_f(y0.clone())],
                &|o| call!(mkt_mul_acc(x.p(), d.p(), o[0], n, st)), &|o| cpu::mul_acc(&xv, &dv, as_f32(&mut o[0]), n));
            t.check(&format!("fill n{n}"), 0.0, vec![out_f(y0.clone())],
                &|o| call!(mkt_fill(o[0], 2.5, n, st)), &|o| cpu::fill(as_f32(&mut o[0]), 2.5, n));
            t.check(&format!("log_eps n{n}"), 1e-5, vec![out_f(y0.clone())],
                &|o| call!(mkt_log_eps(p.p(), o[0], 1e-5, n, st)), &|o| cpu::log_eps(&pos, as_f32(&mut o[0]), 1e-5, n));
            t.check(&format!("log_eps_bwd n{n}"), T, vec![out_f(y0.clone())],
                &|o| call!(mkt_log_eps_bwd(p.p(), d.p(), o[0], 1e-5, n, st)),
                &|o| cpu::log_eps_bwd(&pos, &dv, as_f32(&mut o[0]), 1e-5, n));
            t.check(&format!("scaled_acc n{n}"), T, vec![out_f(y0.clone())],
                &|o| call!(mkt_scaled_acc(x.p(), d.p(), o[0], n, st)),
                &|o| cpu::scaled_acc(&xv, &dv, as_f32(&mut o[0]), n));
            t.check(&format!("mag n{n}"), T, vec![out_f(y0.clone())],
                &|o| call!(mkt_mag(x.p(), d.p(), o[0], n, st)), &|o| cpu::mag(&xv, &dv, as_f32(&mut o[0]), n));
            t.check(&format!("ema n{n}"), T, vec![out_f(y0.clone())],
                &|o| call!(mkt_ema(o[0], x.p(), 0.999, n, st)), &|o| cpu::ema(as_f32(&mut o[0]), &xv, 0.999, n));
            let mv: Vec<f32> = xv.iter().zip(&dv).map(|(a, b)| (a * a + b * b).sqrt()).collect();
            let m = up(&mv);
            t.check(&format!("mag_bwd n{n}"), T, vec![out_f(y0.clone()), out_f(dv.clone())],
                &|o| call!(mkt_mag_bwd(p.p(), x.p(), d.p(), m.p(), o[0], o[1], n, st)),
                &|o| { let (a, b) = o.split_at_mut(1); cpu::mag_bwd(&pos, &xv, &dv, &mv, as_f32(&mut a[0]), as_f32(&mut b[0]), n) });
            let gs = up(&[0.5]);
            for has in [false, true] {
                let gsp = if has { gs.p::<f32>().cast_const() } else { null() };
                let mo: Vec<f32> = r.fs(n, 0.1);
                let vo: Vec<f32> = r.fs(n, 0.1).iter().map(|v| v.abs()).collect();
                t.check(&format!("adamw gscale{has} n{n}"), T, vec![out_f(y0.clone()), out_f(mo.clone()), out_f(vo.clone())],
                    &|o| call!(mkt_adamw(o[0], x.p(), o[1], o[2], n, 1e-3, 0.9, 0.999, 1e-8, 0.01, 0.1, 0.001, gsp, st)),
                    &|o| {
                        let (a, rest) = o.split_at_mut(1);
                        let (b, c) = rest.split_at_mut(1);
                        cpu::adamw(as_f32(&mut a[0]), &xv, as_f32(&mut b[0]), as_f32(&mut c[0]), n, 1e-3, 0.9, 0.999, 1e-8, 0.01, 0.1, 0.001, if has { Some(&[0.5][..]) } else { None })
                    });
            }
            t.check(&format!("randn n{n}"), 1e-5, vec![out_f(y0.clone())],
                &|o| call!(mkt_randn(o[0], n, 0x1234_5678_9abc, st)), &|o| cpu::randn(as_f32(&mut o[0]), n, 0x1234_5678_9abc));
            let hz: Vec<f32> = r.fs(n, 1.0).iter().map(|v| 100.0 + v.abs() * 900.0).collect();
            let hzb = up(&hz);
            // Host sinf of the summed phases rounds apart from the device's.
            t.check(&format!("harmonic n{n}"), 1e-4, vec![out_f(y0.clone())],
                &|o| call!(mkt_harmonic(x.p(), hzb.p(), p.p(), o[0], n, 8000.0, 0.3, st)),
                &|o| cpu::harmonic(&xv, &hz, &pos, as_f32(&mut o[0]), n, 8000.0, 0.3));
            if n == 4096 {
                // The randn statistics: mean 0, variance 1.
                let b = Buf::new(&device, n * 4);
                assert_eq!(unsafe { splash::mkt_randn(b.p(), n, 99, st) }, 0);
                let v = f32s(&b.words());
                let mean = v.iter().map(|x| *x as f64).sum::<f64>() / n as f64;
                let var = v.iter().map(|x| (*x as f64 - mean).powi(2)).sum::<f64>() / n as f64;
                assert!(mean.abs() < 0.06 && (var - 1.0).abs() < 0.08, "randn mean {mean} var {var}");
            }
        }
        let one = r.fs(1, 2.0);
        let ob = up(&one);
        t.check("axpy_scalar", T, vec![out_f(vec![0.75])],
            &|o| call!(mkt_axpy_scalar(ob.p(), o[0], 1.5, st)), &|o| cpu::axpy_scalar(&one, as_f32(&mut o[0]), 1.5));
        for ss in [4.0f32, 400.0] {
            let sb = up(&[ss]);
            t.check(&format!("clip_scale {ss}"), T, vec![out_f(vec![0.0])],
                &|o| call!(mkt_clip_scale(sb.p(), 5.0, o[0], st)), &|o| cpu::clip_scale(&[ss], 5.0, as_f32(&mut o[0])));
        }

        // Broadcasts, dots and row layout.
        for (rows, cols) in [(37usize, 53usize), (64, 128)] {
            let n = rows * cols;
            let (xv, rv, cv, y0) = (r.fs(n, 2.0), r.fs(cols, 1.0), r.fs(rows, 1.0), r.fs(n, 1.0));
            let (x, rb, cb) = (up(&xv), up(&rv), up(&cv));
            let s = format!("{rows}x{cols}");
            t.check(&format!("add_row {s}"), T, vec![out_f(y0.clone())],
                &|o| call!(mkt_add_row(x.p(), rb.p(), o[0], rows, cols, st)), &|o| cpu::add_row(&xv, &rv, as_f32(&mut o[0]), rows, cols));
            t.check(&format!("mul_row {s}"), T, vec![out_f(y0.clone())],
                &|o| call!(mkt_mul_row(x.p(), rb.p(), o[0], rows, cols, st)), &|o| cpu::mul_row(&xv, &rv, as_f32(&mut o[0]), rows, cols));
            t.check(&format!("mul_row_bwd_x {s}"), T, vec![out_f(y0.clone())],
                &|o| call!(mkt_mul_row_bwd_x(x.p(), rb.p(), o[0], rows, cols, st)), &|o| cpu::mul_row_bwd_x(&xv, &rv, as_f32(&mut o[0]), rows, cols));
            t.check(&format!("mul_col {s}"), T, vec![out_f(y0.clone())],
                &|o| call!(mkt_mul_col(x.p(), cb.p(), o[0], rows, cols, st)), &|o| cpu::mul_col(&xv, &cv, as_f32(&mut o[0]), rows, cols));
            t.check(&format!("mul_col_bwd_x {s}"), T, vec![out_f(y0.clone())],
                &|o| call!(mkt_mul_col_bwd_x(x.p(), cb.p(), o[0], rows, cols, st)), &|o| cpu::mul_col_bwd_x(&xv, &cv, as_f32(&mut o[0]), rows, cols));
            let dv = r.fs(n, 1.0);
            let d = up(&dv);
            for has_x in [false, true] {
                let xp = if has_x { x.p::<f32>().cast_const() } else { null() };
                t.check(&format!("col_dot_acc x{has_x} {s}"), 1e-4, vec![out_f(rv.clone())],
                    &|o| call!(mkt_col_dot_acc(d.p(), xp, o[0], rows, cols, st)),
                    &|o| cpu::col_dot_acc(&dv, if has_x { Some(&xv[..]) } else { None }, as_f32(&mut o[0]), rows, cols));
            }
            t.check(&format!("row_dot_acc {s}"), 1e-4, vec![out_f(cv.clone())],
                &|o| call!(mkt_row_dot_acc(d.p(), x.p(), o[0], rows, cols, st)), &|o| cpu::row_dot_acc(&dv, &xv, as_f32(&mut o[0]), rows, cols));
            for acc in [0, 1] {
                let (src_cols, src_off, dst_cols, dst_off, width) = (cols, 3, cols + 7, 5, cols - 4);
                let dst0 = r.fs(rows * dst_cols, 1.0);
                t.check(&format!("copy_cols acc{acc} {s}"), T, vec![out_f(dst0)],
                    &|o| call!(mkt_copy_cols(x.p(), src_cols, src_off, o[0], dst_cols, dst_off, rows, width, acc, st)),
                    &|o| cpu::copy_cols(&xv, src_cols, src_off, as_f32(&mut o[0]), dst_cols, dst_off, rows, width, acc));
            }
            let rows_out = rows + 11;
            let idx: Vec<u32> = (0..rows_out).map(|_| r.below(rows as u32)).collect();
            let ib = upu(&idx);
            let g0 = r.fs(rows_out * cols, 1.0);
            t.check(&format!("gather_rows {s}"), 0.0, vec![out_f(g0.clone())],
                &|o| call!(mkt_gather_rows(x.p(), ib.p(), o[0], rows_out, cols, st)),
                &|o| cpu::gather_rows(&xv, &idx, as_f32(&mut o[0]), rows_out, cols));
            let gb = up(&g0);
            t.check(&format!("scatter_rows_acc {s}"), 1e-5, vec![out_f(xv.clone())],
                &|o| call!(mkt_scatter_rows_acc(gb.p(), ib.p(), o[0], rows_out, cols, st)),
                &|o| cpu::scatter_rows_acc(&g0, &idx, as_f32(&mut o[0]), rows_out, cols));
        }

        // Segment convolutions: segments that do not divide the rows.
        for (rows, c, k, dil, seg) in [(100usize, 24usize, 5i32, 2i32, 37usize), (64, 33, 7, 1, 64), (50, 8, 3, 3, 1)] {
            let s = format!("rows{rows} c{c} k{k} dil{dil} seg{seg}");
            let kc = k as usize * c;
            let (xv, wv) = (r.fs(rows * c, 1.0), r.fs(kc, 0.5));
            let (x, w) = (up(&xv), up(&wv));
            let colv = r.fs(rows * kc, 1.0);
            let colb = up(&colv);
            t.check(&format!("im2col {s}"), 0.0, vec![out_f(colv.clone())],
                &|o| call!(mkt_im2col(x.p(), o[0], rows, c, k, dil, seg, st)), &|o| cpu::im2col(&xv, as_f32(&mut o[0]), rows, c, k, dil, seg));
            t.check(&format!("col2im_acc {s}"), T, vec![out_f(xv.clone())],
                &|o| call!(mkt_col2im_acc(colb.p(), o[0], rows, c, k, dil, seg, st)), &|o| cpu::col2im_acc(&colv, as_f32(&mut o[0]), rows, c, k, dil, seg));
            let y0 = r.fs(rows * c, 1.0);
            t.check(&format!("dwconv {s}"), T, vec![out_f(y0.clone())],
                &|o| call!(mkt_dwconv(x.p(), w.p(), o[0], rows, c, k, seg, st)), &|o| cpu::dwconv(&xv, &wv, as_f32(&mut o[0]), rows, c, k, seg));
            t.check(&format!("dwconv_bwd_x {s}"), T, vec![out_f(y0.clone())],
                &|o| call!(mkt_dwconv_bwd_x(x.p(), w.p(), o[0], rows, c, k, seg, st)), &|o| cpu::dwconv_bwd_x(&xv, &wv, as_f32(&mut o[0]), rows, c, k, seg));
            let dy = up(&y0);
            t.check(&format!("dwconv_bwd_w {s}"), 1e-4, vec![out_f(wv.clone())],
                &|o| call!(mkt_dwconv_bwd_w(dy.p(), x.p(), o[0], rows, c, k, seg, st)), &|o| cpu::dwconv_bwd_w(&y0, &xv, as_f32(&mut o[0]), rows, c, k, seg));
        }

        // Row reductions.
        for (rows, cols) in [(9usize, 53usize), (16, 512), (5, 1500)] {
            let s = format!("{rows}x{cols}");
            let xv: Vec<f32> = r.fs(rows * cols, 2.0).iter().map(|v| v + 3.0).collect();
            let x = up(&xv);
            let (xh0, rs0) = (r.fs(rows * cols, 1.0), r.fs(rows, 1.0));
            t.check(&format!("layer_norm {s}"), 1e-4, vec![out_f(xh0.clone()), out_f(rs0.clone())],
                &|o| call!(mkt_layer_norm(x.p(), o[0], o[1], rows, cols, st)),
                &|o| { let (a, b) = o.split_at_mut(1); cpu::layer_norm(&xv, as_f32(&mut a[0]), as_f32(&mut b[0]), rows, cols) });
            let (dv, xhv, rsv) = (r.fs(rows * cols, 1.0), r.fs(rows * cols, 1.5), r.fs(rows, 1.0).iter().map(|v| v.abs() + 0.5).collect::<Vec<f32>>());
            let (d, xh, rs) = (up(&dv), up(&xhv), up(&rsv));
            t.check(&format!("layer_norm_bwd {s}"), 1e-4, vec![out_f(xh0.clone())],
                &|o| call!(mkt_layer_norm_bwd(d.p(), xh.p(), rs.p(), o[0], rows, cols, st)),
                &|o| cpu::layer_norm_bwd(&dv, &xhv, &rsv, as_f32(&mut o[0]), rows, cols));
        }
        // `past`: the first batch states more keys than a row holds; the row length bounds it.
        for (b, h, tq, s_len, past) in [(2usize, 3i32, 5usize, 37usize, 0u32), (1, 2, 4, 600, 0), (2, 2, 3, 40, 9)] {
            let rows = b * h as usize * tq;
            let s0 = r.fs(rows * s_len, 4.0);
            let kl: Vec<u32> = (0..b).map(|i| if i == 0 { s_len as u32 + past } else { 1 + r.below(s_len as u32 - 1) }).collect();
            let klb = upu(&kl);
            for has in [false, true] {
                let kp = if has { klb.p::<u32>().cast_const() } else { null() };
                t.check(&format!("softmax_rows key_len{has} S{s_len}"), 1e-5, vec![out_f(s0.clone())],
                    &|o| call!(mkt_softmax_rows(o[0], rows, tq, s_len, h, kp, 0.125, st)),
                    &|o| cpu::softmax_rows(as_f32(&mut o[0]), rows, tq, s_len, h, if has { Some(&kl[..]) } else { None }, 0.125));
            }
            let pv: Vec<f32> = r.fs(rows * s_len, 1.0).iter().map(|v| v.abs() / s_len as f32).collect();
            let pb = up(&pv);
            t.check(&format!("softmax_bwd_rows S{s_len}"), 1e-5, vec![out_f(s0.clone())],
                &|o| call!(mkt_softmax_bwd_rows(pb.p(), o[0], rows, s_len, 0.125, st)),
                &|o| cpu::softmax_bwd_rows(&pv, as_f32(&mut o[0]), rows, s_len, 0.125));
        }

        // Losses and sums (out[0] accumulates).
        {
            let (rows, cols, seg) = (60usize, 37usize, 7usize);
            let n = rows * cols;
            let (xv, tv, wv) = (r.fs(n, 1.0), r.fs(n, 1.0), r.fs(rows, 1.0).iter().map(|v| v.abs()).collect::<Vec<f32>>());
            let lim: Vec<u32> = (0..rows.div_ceil(seg)).map(|_| r.below(cols as u32 + 1)).collect();
            let (x, tb, w, lb) = (up(&xv), up(&tv), up(&wv), upu(&lim));
            for sq in [0, 1] {
                for (has_w, has_l) in [(false, false), (true, false), (false, true), (true, true)] {
                    let wp = if has_w { w.p::<f32>().cast_const() } else { null() };
                    let lp = if has_l { lb.p::<u32>().cast_const() } else { null() };
                    t.check(&format!("loss sq{sq} w{has_w} lim{has_l}"), 1e-4, vec![out_f(r.fs(n, 1.0)), out_f(vec![0.5])],
                        &|o| call!(mkt_loss(x.p(), tb.p(), wp, lp, seg, o[0], o[1], rows, cols, 1.0 / 99.0, sq, st)),
                        &|o| {
                            let (a, b) = o.split_at_mut(1);
                            cpu::loss(&xv, &tv, if has_w { Some(&wv[..]) } else { None }, if has_l { Some(&lim[..]) } else { None }, seg,
                                as_f32(&mut a[0]), as_f32(&mut b[0]), rows, cols, 1.0 / 99.0, sq)
                        });
                }
            }
            let tb01: Vec<f32> = tv.iter().map(|v| (v + 1.0) * 0.5).collect();
            let t01 = up(&tb01);
            t.check("bce", 1e-4, vec![out_f(r.fs(n, 1.0)), out_f(vec![0.25])],
                &|o| call!(mkt_bce(x.p(), t01.p(), o[0], o[1], n, st)),
                &|o| { let (a, b) = o.split_at_mut(1); cpu::bce(&xv, &tb01, as_f32(&mut a[0]), as_f32(&mut b[0]), n) });
            for m in [n, 4096] {
                let gv = r.fs(m, 1.0);
                let g = up(&gv);
                t.check(&format!("sumsq n{m}"), 1e-4, vec![out_f(vec![1.5])],
                    &|o| call!(mkt_sumsq(g.p(), m, o[0], st)), &|o| cpu::sumsq(&gv, m, as_f32(&mut o[0])));
            }
        }

        // RoPE and head layout.
        for (rows, c, heads, seg) in [(30usize, 64usize, 4i32, 11usize), (16, 48, 2, 16)] {
            let xv = r.fs(rows * c, 1.0);
            let x = up(&xv);
            let y0 = r.fs(rows * c, 1.0);
            for (sign, acc) in [(1.0f32, 0), (-1.0, 1)] {
                t.check(&format!("rope c{c} h{heads} sign{sign} acc{acc}"), 1e-4, vec![out_f(y0.clone())],
                    &|o| call!(mkt_rope(x.p(), o[0], rows, c, heads, seg, sign, acc, st)),
                    &|o| cpu::rope(&xv, as_f32(&mut o[0]), rows, c, heads, seg, sign, acc));
            }
        }
        for (b, tt, h, dh) in [(2usize, 7usize, 3i32, 5i32), (3, 16, 4, 16)] {
            let n = b * tt * (h * dh) as usize;
            let xv = r.fs(n, 1.0);
            let x = up(&xv);
            let y0 = r.fs(n, 1.0);
            t.check(&format!("split_heads {b}x{tt}x{h}x{dh}"), 0.0, vec![out_f(y0.clone())],
                &|o| call!(mkt_split_heads(x.p(), o[0], b, tt, h, dh, st)), &|o| cpu::split_heads(&xv, as_f32(&mut o[0]), b, tt, h, dh));
            for acc in [0, 1] {
                t.check(&format!("merge_heads {b}x{tt}x{h}x{dh} acc{acc}"), T, vec![out_f(y0.clone())],
                    &|o| call!(mkt_merge_heads(x.p(), o[0], b, tt, h, dh, acc, st)), &|o| cpu::merge_heads(&xv, as_f32(&mut o[0]), b, tt, h, dh, acc));
            }
        }

        // The harmonic-plus-noise filter.
        {
            let (rows, f) = (12usize, 65usize);
            let ins: Vec<Vec<f32>> = (0..8).map(|_| r.fs(rows * f, 1.0)).collect();
            let bufs: Vec<Buf> = ins.iter().map(|v| up(v)).collect();
            let ip: Vec<*const f32> = bufs.iter().map(|b| b.p::<f32>().cast_const()).collect();
            t.check("hn_filter", 1e-5, vec![out_f(r.fs(rows * 2 * f, 1.0))],
                &|o| call!(mkt_hn_filter(ip[0], ip[1], ip[2], ip[3], ip[4], ip[5], ip[6], ip[7], o[0], rows, f, st)),
                &|o| cpu::hn_filter(&ins[0], &ins[1], &ins[2], &ins[3], &ins[4], &ins[5], &ins[6], &ins[7], as_f32(&mut o[0]), rows, f));
            let dv = r.fs(rows * 2 * f, 1.0);
            let d = up(&dv);
            for mask in [15u32, 1, 6, 8] {
                let outs: Vec<Out> = (0..4).map(|_| out_f(r.fs(rows * f, 1.0))).collect();
                t.check(&format!("hn_filter_bwd mask{mask}"), 1e-4, outs,
                    &|o| {
                        let q = |i: usize| if mask & (1 << i) != 0 { o[i] } else { null_mut() };
                        call!(mkt_hn_filter_bwd(d.p(), ip[0], ip[1], ip[2], ip[3], ip[4], ip[5], ip[6], ip[7], q(0), q(1), q(2), q(3), rows, f, st))
                    },
                    &|o| {
                        let [a, b, c, e] = o else { unreachable!() };
                        let mut sl = [Some(as_f32(a)), Some(as_f32(b)), Some(as_f32(c)), Some(as_f32(e))];
                        for (i, s) in sl.iter_mut().enumerate() {
                            if mask & (1 << i) == 0 { *s = None; }
                        }
                        let [s0, s1, s2, s3] = sl;
                        cpu::hn_filter_bwd(&dv, &ins[0], &ins[1], &ins[2], &ins[3], &ins[4], &ins[5], &ins[6], &ins[7],
                            s0, s1, s2, s3, rows, f)
                    });
            }
        }

        // FFT, forward and inverse, every size class.
        for n in [2i32, 8, 64, 512, 2048, 4096] {
            let batch = 3usize;
            let (rev, imv) = (r.fs(batch * n as usize, 1.0), r.fs(batch * n as usize, 1.0));
            for inverse in [0, 1] {
                t.check(&format!("fft n{n} inv{inverse}"), 1e-4, vec![out_f(rev.clone()), out_f(imv.clone())],
                    &|o| call!(mkt_fft(o[0], o[1], batch, n, inverse, st)),
                    &|o| { let (a, b) = o.split_at_mut(1); cpu::fft(as_f32(&mut a[0]), as_f32(&mut b[0]), batch, n, inverse) });
            }
        }
        {
            let (b, len, n, hop) = (2usize, 1000usize, 64i32, 16i32);
            let frames = len / hop as usize + 1;
            let (xv, gv, wv) = (r.fs(b * len, 1.0), r.fs(b * len, 1.0), r.fs(n as usize, 1.0));
            let (x, g, w) = (up(&xv), up(&gv), up(&wv));
            let fr = b * frames * n as usize;
            for has in [false, true] {
                let gp = if has { g.p::<f32>().cast_const() } else { null() };
                t.check(&format!("frame gain{has}"), T, vec![out_f(r.fs(fr, 1.0)), out_f(r.fs(fr, 1.0))],
                    &|o| call!(mkt_frame(x.p(), gp, w.p(), o[0], o[1], b, len, frames, n, hop, st)),
                    &|o| { let (a, c) = o.split_at_mut(1); cpu::frame(&xv, if has { Some(&gv[..]) } else { None }, &wv, as_f32(&mut a[0]), as_f32(&mut c[0]), b, len, frames, n, hop) });
            }
            let frv = r.fs(fr, 1.0);
            let frb = up(&frv);
            let normv: Vec<f32> = r.fs(len, 1.0).iter().map(|v| v.abs() + 0.5).collect();
            let normb = up(&normv);
            for (has, acc) in [(false, 0), (true, 1)] {
                let np = if has { normb.p::<f32>().cast_const() } else { null() };
                t.check(&format!("overlap_add norm{has} acc{acc}"), 1e-5, vec![out_f(r.fs(b * len, 1.0))],
                    &|o| call!(mkt_overlap_add(frb.p(), w.p(), np, o[0], b, len, frames, n, hop, 0.5, acc, st)),
                    &|o| cpu::overlap_add(&frv, &wv, if has { Some(&normv[..]) } else { None }, as_f32(&mut o[0]), b, len, frames, n, hop, 0.5, acc));
            }
            let rows = 9usize;
            let bins = n as usize / 2 + 1;
            let (fre, fim) = (r.fs(rows * n as usize, 1.0), r.fs(rows * n as usize, 1.0));
            let (frb2, fib2) = (up(&fre), up(&fim));
            let (h0, h1) = (r.fs(rows * bins, 1.0), r.fs(rows * bins, 1.0));
            t.check("half", T, vec![out_f(h0.clone()), out_f(h1.clone())],
                &|o| call!(mkt_half(frb2.p(), fib2.p(), o[0], o[1], rows, n, 0.25, st)),
                &|o| { let (a, c) = o.split_at_mut(1); cpu::half(&fre, &fim, as_f32(&mut a[0]), as_f32(&mut c[0]), rows, n, 0.25) });
            t.check("half_c", T, vec![out_f(h0.clone()), out_f(h1.clone())],
                &|o| call!(mkt_half_c(frb2.p(), fib2.p(), o[0], o[1], rows, n, 0.5, 2.0, st)),
                &|o| { let (a, c) = o.split_at_mut(1); cpu::half_c(&fre, &fim, as_f32(&mut a[0]), as_f32(&mut c[0]), rows, n, 0.5, 2.0) });
            let (hb0, hb1) = (up(&h0), up(&h1));
            t.check("hermitian", T, vec![out_f(fre.clone()), out_f(fim.clone())],
                &|o| call!(mkt_hermitian(hb0.p(), hb1.p(), o[0], o[1], rows, n, 0.5, 2.0, st)),
                &|o| { let (a, c) = o.split_at_mut(1); cpu::hermitian(&h0, &h1, as_f32(&mut a[0]), as_f32(&mut c[0]), rows, n, 0.5, 2.0) });
            let f = bins;
            let yv = r.fs(rows * 2 * f, 1.0);
            let yb = up(&yv);
            t.check("split_ri", 0.0, vec![out_f(h0.clone()), out_f(h1.clone())],
                &|o| call!(mkt_split_ri(yb.p(), o[0], o[1], rows, f, st)),
                &|o| { let (a, c) = o.split_at_mut(1); cpu::split_ri(&yv, as_f32(&mut a[0]), as_f32(&mut c[0]), rows, f) });
            t.check("join_ri_acc", T, vec![out_f(yv.clone())],
                &|o| call!(mkt_join_ri_acc(hb0.p(), hb1.p(), o[0], rows, f, st)),
                &|o| cpu::join_ri_acc(&h0, &h1, as_f32(&mut o[0]), rows, f));
        }

        // Monotonic alignment.
        {
            let (b, n, tt, d) = (3usize, 13i32, 40i32, 9i32);
            let (nu, tu, du) = (n as usize, tt as usize, d as usize);
            let (dotv, muv, melv) = (r.fs(b * nu * tu, 4.0), r.fs(b * nu * du, 1.0), r.fs(b * tu * du, 1.0));
            let (mu, mel) = (up(&muv), up(&melv));
            t.check("mas_logp", 1e-4, vec![out_f(dotv.clone())],
                &|o| call!(mkt_mas_logp(o[0], mu.p(), mel.p(), b, n, tt, d, st)),
                &|o| cpu::mas_logp(as_f32(&mut o[0]), &muv, &melv, b, n, tt, d));
            let nt: Vec<u32> = vec![n as u32, 7, 1];
            let nf: Vec<u32> = vec![tt as u32, 25, 3];
            let (ntb, nfb) = (upu(&nt), upu(&nf));
            t.check("mas", 0.0, vec![out_f(dotv.clone()), out_u(vec![7; b * nu])],
                &|o| call!(mkt_mas(o[0], ntb.p(), nfb.p(), o[1].cast(), b, n, tt, st)),
                &|o| { let (a, c) = o.split_at_mut(1); cpu::mas(as_f32(&mut a[0]), &nt, &nf, &mut c[0], b, n, tt) });
            let dur: Vec<u32> = (0..b * nu).map(|_| r.below(5)).collect();
            let durb = upu(&dur);
            t.check("dur_to_idx", 1e-6, vec![out_u(vec![0xdead; b * tu]), out_f(r.fs(b * nu, 1.0))],
                &|o| call!(mkt_dur_to_idx(durb.p(), o[0].cast(), o[1], b, n, tt, st)),
                &|o| { let (a, c) = o.split_at_mut(1); cpu::dur_to_idx(&dur, &mut a[0], as_f32(&mut c[0]), b, n, tt) });
        }

        eprintln!("parity_train_all_57: {} cases", t.checked);
        assert!(t.failures.is_empty(), "{} failures:\n{}", t.failures.len(), t.failures.join("\n"));
    }

    #[test]
    fn parity_paint_extras_all_8() {
        let Some(device) = device() else { return };
        let mut t = Parity { device: device.clone(), failures: Vec::new(), checked: 0 };
        let mut r = Rng(11);
        let st: cudaStream_t = null_mut();
        let up = |v: &[f32]| Buf::of(&device, v);
        for (rows, cols) in [(37u32, 53u32), (320, 4096)] {
            let n = (rows * cols) as usize;
            let xv = r.fs(n, 1.0);
            let x = up(&xv);
            t.check(&format!("transpose {rows}x{cols}"), 0.0, vec![out_f(r.fs(n, 1.0))],
                &|o| call!(paint_transpose_f32(x.p(), o[0], rows, cols, st)),
                &|o| cpu::paint_transpose_f32(&xv, as_f32(&mut o[0]), rows, cols));
            for m in [n as u32, n as u32 - 1] {
                t.check(&format!("scale n{m}"), 0.0, vec![out_f(r.fs(n, 1.0))],
                    &|o| call!(paint_scale_f32(x.p(), o[0], 0.18215, m, st)),
                    &|o| cpu::paint_scale_f32(&xv, as_f32(&mut o[0]), 0.18215, m));
            }
        }
        for head_dim in [40u32, 64, 80, 128] {
            let (seq, heads, voxel) = (300u32, 4u32, 64u32);
            let hidden = heads * head_dim;
            let xv = r.fs((seq * hidden) as usize, 1.0);
            let xyz: Vec<u32> = (0..seq * 3).map(|_| r.below(voxel + 8)).collect();
            let (x, xb) = (up(&xv), Buf::of(&device, &xyz));
            t.check(&format!("pose_rope hd{head_dim}"), 1e-4, vec![out_f(r.fs(xv.len(), 1.0))],
                &|o| call!(paint_pose_rope_f32(x.p(), xb.p(), o[0], seq, hidden, heads, voxel, st)),
                &|o| cpu::paint_pose_rope_f32(&xv, &xyz, as_f32(&mut o[0]), seq, hidden, heads, voxel));
            let (batch, sq) = (3u32, 37u32);
            let m = (batch * sq * hidden) as usize;
            let hv = r.fs(m, 1.0);
            let hb = up(&hv);
            t.check(&format!("pack_heads hd{head_dim}"), 0.0, vec![out_f(r.fs(m, 1.0))],
                &|o| call!(paint_pack_heads_f32(hb.p(), o[0], batch, sq, heads, head_dim, st)),
                &|o| cpu::paint_pack_heads_f32(&hv, as_f32(&mut o[0]), batch, sq, heads, head_dim));
            t.check(&format!("unpack_heads hd{head_dim}"), 0.0, vec![out_f(r.fs(m, 1.0))],
                &|o| call!(paint_unpack_heads_f32(hb.p(), o[0], batch, sq, heads, head_dim, st)),
                &|o| cpu::paint_unpack_heads_f32(&hv, as_f32(&mut o[0]), batch, sq, heads, head_dim));
            // Attention: an odd query count, and the full 1024 x 1024 case at head_dim 80.
            let (q_len, kv_len) = if head_dim == 80 { (1024u32, 1024u32) } else { (37, 53) };
            let (qv, kv) = (r.fs((q_len * hidden) as usize, 1.0), r.fs((kv_len * hidden) as usize, 1.0));
            let (va, vm) = (r.fs((kv_len * hidden) as usize, 1.0), r.fs((kv_len * hidden) as usize, 1.0));
            let (q, k, vab, vmb) = (up(&qv), up(&kv), up(&va), up(&vm));
            let scale = 1.0 / (head_dim as f32).sqrt();
            let on = (q_len * hidden) as usize;
            t.check(&format!("ref_attn_wide_v hd{head_dim} q{q_len} kv{kv_len}"), 1e-4,
                vec![out_f(r.fs(on, 1.0)), out_f(r.fs(on, 1.0))],
                &|o| call!(paint_ref_attn_wide_v_f32(q.p(), k.p(), vab.p(), vmb.p(), o[0], o[1], q_len, kv_len, hidden, heads, scale, st)),
                &|o| { let (a, b) = o.split_at_mut(1); cpu::paint_ref_attn_wide_v_f32(&qv, &kv, &va, &vm, as_f32(&mut a[0]), as_f32(&mut b[0]), q_len, kv_len, hidden, heads, scale) });
            let (batch, sq) = if head_dim == 80 { (2u32, 512u32) } else { (3, 37) };
            let m = (batch * sq * hidden) as usize;
            let (qv, kv, vv) = (r.fs(m, 1.0), r.fs(m, 1.0), r.fs(m, 1.0));
            let (q, k, v) = (up(&qv), up(&kv), up(&vv));
            t.check(&format!("attn_batched_self hd{head_dim} b{batch} seq{sq}"), 1e-4, vec![out_f(r.fs(m, 1.0))],
                &|o| call!(paint_attn_batched_self_f32(q.p(), k.p(), v.p(), o[0], batch, sq, hidden, heads, scale, st)),
                &|o| cpu::paint_attn_batched_self_f32(&qv, &kv, &vv, as_f32(&mut o[0]), batch, sq, hidden, heads, scale));
        }
        for (b, c, g, w, h) in [(4u32, 320u32, 32u32, 32u32, 32u32), (2, 12, 3, 7, 9)] {
            let n = (c * b * w * h) as usize;
            // An offset mean so the variance cancellation matters.
            let xv: Vec<f32> = r.fs(n, 1.0).iter().map(|v| v + 20.0).collect();
            let (gm, bt) = (r.fs(c as usize, 1.0), r.fs(c as usize, 1.0));
            let (x, gb, bb) = (up(&xv), up(&gm), up(&bt));
            let stats = (b * g * 2) as usize;
            t.check(&format!("gn_batched b{b} c{c} g{g} {w}x{h}"), 2e-5, vec![out_f(vec![0.0; stats]), out_f(r.fs(n, 1.0))],
                &|o| call!(paint_gn_batched_f32(x.p(), gb.p(), bb.p(), o[0], o[1], w, h, c, g, b, 1e-6, st)),
                &|o| { let (a, d) = o.split_at_mut(1); cpu::paint_gn_batched_f32(&xv, &gm, &bt, as_f32(&mut a[0]), as_f32(&mut d[0]), w, h, c, g, b, 1e-6) });
        }
        eprintln!("parity_paint_extras_all_8: {} cases", t.checked);
        assert!(t.failures.is_empty(), "{} failures:\n{}", t.failures.len(), t.failures.join("\n"));
    }

    /// A synthetic scene: a textured plane seen by `views` cameras around the
    /// reference, `width x height` pixels each.
    fn geometry_scene(r: &mut Rng, width: u32, height: u32, views: usize) -> (Vec<f32>, Vec<GeometryCamera>) {
        let mut images = Vec::new();
        let mut cameras = Vec::new();
        let (fx, fy) = (width as f32 * 0.9, width as f32 * 0.9);
        for v in 0..views {
            let angle = v as f32 * 0.06 - 0.09;
            let (s, c) = angle.sin_cos();
            cameras.push(GeometryCamera {
                k: [fx, fy, width as f32 * 0.5, height as f32 * 0.5],
                rotation: if v == 0 { [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0] } else { [c, 0.0, s, 0.0, 1.0, 0.0, -s, 0.0, c] },
                translation: if v == 0 { [0.0; 3] } else { [0.15 * (v as f32 - 1.5), 0.02 * v as f32, 0.0] },
                width,
                height,
                offset: images.len() as u64,
            });
            let (p1, p2) = (r.f() * 3.0, r.f() * 3.0);
            for y in 0..height {
                for x in 0..width {
                    let (u, w) = (x as f32 + v as f32 * 1.7, y as f32);
                    let value = 0.5 + 0.25 * (u * 0.31 + p1).sin() * (w * 0.23 + p2).cos() + 0.2 * r.f().abs() * 0.3;
                    images.push(value.clamp(0.0, 1.0));
                }
            }
        }
        (images, cameras)
    }

    #[test]
    fn parity_geometry_patchmatch() {
        let Some(device) = device() else { return };
        let mut t = Parity { device: device.clone(), failures: Vec::new(), checked: 0 };
        let mut r = Rng(23);
        let st: cudaStream_t = null_mut();
        let (width, height) = (64u32, 48u32);
        let (images, cameras) = geometry_scene(&mut r, width, height, 4);
        let (ib, cb) = (Buf::of(&device, &images), Buf::of(&device, &cameras));
        let (ip, cp) = (ib.p::<f32>().cast_const(), cb.p::<GeometryCamera>().cast_const());
        let pixels = (width * height) as usize;
        for top_k in [1u32, 2, 3] {
            let params = GeometryParams {
                seed: 0x5eed_0000 + top_k as u64, width, height, radius: 3, step: 1, top_k, sources: 3,
                sigma_spatial: 3.0, sigma_color: 0.2, depth_min: 1.0, depth_max: 8.0,
            };
            for initial in [0u32, 1] {
                let mut map0 = vec![0.0f32; pixels * 5];
                if initial == 1 {
                    for i in 0..pixels {
                        let (x, y) = ((i as u32 % width) as f32, (i as u32 / width) as f32);
                        let ray = [(x - cameras[0].k[2]) / cameras[0].k[0], (y - cameras[0].k[3]) / cameras[0].k[1], 1.0f32];
                        let l = (ray[0] * ray[0] + ray[1] * ray[1] + 1.0).sqrt();
                        map0[i * 5..i * 5 + 4].copy_from_slice(&[3.0 + 0.5 * r.f(), -ray[0] / l, -ray[1] / l, -1.0 / l]);
                    }
                }
                // Each stage from the same state on every path (the CPU's state
                // after the previous stage): PatchMatch amplifies a near-tie flip
                // through later sweeps, so stages are compared one by one.
                t.check(&format!("geometry top_k{top_k} initial{initial} init"), 1e-4, vec![out_map(map0.clone())],
                    &|o| call!(geometry_init(ip, cp, params, o[0], initial, st)),
                    &|o| cpu::geometry_init(&images, &cameras, &params, as_f32(&mut o[0]), initial));
                let mut state = map0.clone();
                cpu::geometry_init(&images, &cameras, &params, &mut state, initial);
                let mut scale = 1.0;
                for iteration in 0..2u64 {
                    for colour in 0..2 {
                        let sweep = GeometrySweep { iteration, colour, scale };
                        t.check(&format!("geometry top_k{top_k} initial{initial} sweep {iteration}.{colour}"), 1e-4,
                            vec![out_map(state.clone())],
                            &|o| call!(geometry_sweep(ip, cp, params, o[0], sweep, st)),
                            &|o| cpu::geometry_sweep(&images, &cameras, &params, as_f32(&mut o[0]), sweep));
                        cpu::geometry_sweep(&images, &cameras, &params, &mut state, sweep);
                    }
                    scale *= 0.5;
                }
            }
        }
        // A stated size past camera 0's map: the rows beyond it stay as they were.
        {
            let params = GeometryParams {
                seed: 91, width, height: height + 4, radius: 3, step: 1, top_k: 2, sources: 3,
                sigma_spatial: 3.0, sigma_color: 0.2, depth_min: 1.0, depth_max: 8.0,
            };
            let mut padded = vec![0.0f32; pixels * 5];
            padded.resize((pixels + 4 * width as usize) * 5, 7.0);
            t.check("geometry init, stated size past camera 0", 1e-4, vec![out_map(padded)],
                &|o| call!(geometry_init(ip, cp, params, o[0], 0, st)),
                &|o| cpu::geometry_init(&images, &cameras, &params, as_f32(&mut o[0]), 0));
        }
        // The public entry point end to end.
        let params = GeometryParams {
            seed: 77, width, height, radius: 3, step: 1, top_k: 2, sources: 3,
            sigma_spatial: 3.0, sigma_color: 0.2, depth_min: 1.0, depth_max: 8.0,
        };
        let map = makepad_ai_cuda::geometry_ops::patchmatch(&images, &cameras, &params, None, 2);
        #[cfg(makepad_ai_cuda_kernels)]
        {
            let map = map.unwrap();
            assert_eq!(map.depth.len(), pixels);
            assert!(map.depth.iter().all(|d| d.is_finite() && *d >= 1.0 && *d <= 8.0));
        }
        #[cfg(not(makepad_ai_cuda_kernels))]
        let _ = map;
        eprintln!("parity_geometry_patchmatch: {} cases", t.checked);
        assert!(t.failures.is_empty(), "{} failures:\n{}", t.failures.len(), t.failures.join("\n"));
    }


    /// Kernels used inside a capture must be loaded before it: a graph of every
    /// preloaded family captures and replays, and a missing one answers 900.
    #[test]
    fn parity_5e1_cuda_graph_capture() {
        let Some(_device) = device() else { return };
        splash::preload_geom_paint(0).unwrap();
        splash::preload_train(0).unwrap();
        #[cfg(makepad_ai_cuda_kernels)]
        {
            let device = _device;
            let stream = Stream::new();
            let mut r = Rng(3);
            let n = 4096usize;
            let (x, y) = (Buf::of(&device, &r.fs(n, 1.0)), Buf::new(&device, n * 4));
            let (re, im) = (Buf::of(&device, &r.fs(n, 1.0)), Buf::of(&device, &r.fs(n, 1.0)));
            let out = Buf::new(&device, 4);
            let graph = stream.capture(|| unsafe {
                assert_eq!(splash::mkt_act_fwd(x.p(), y.p(), n, 1, stream.0), 0);
                assert_eq!(splash::mkt_fft(re.p(), im.p(), 2, 2048, 0, stream.0), 0);
                assert_eq!(splash::mkt_sumsq(y.p(), n, out.p(), stream.0), 0);
                assert_eq!(splash::paint_scale_f32(x.p(), y.p(), 2.0, n as u32, stream.0), 0);
            });
            for _ in 0..3 {
                graph.launch(stream.0).unwrap();
            }
            stream.sync();
            assert!(f32s(&out.words())[0] > 0.0);
        }
    }


    // -----------------------------------------------------------------------------
    // A CUDA stream to capture graphs on (the crate's runtime entry points are
    // there whenever its kernels are).

    #[cfg(makepad_ai_cuda_kernels)]
    struct Stream(cudaStream_t);

    #[cfg(makepad_ai_cuda_kernels)]
    impl Stream {
        fn new() -> Self {
            Self(makepad_ai_cuda::driver::create_non_blocking_stream().unwrap())
        }
        fn sync(&self) {
            makepad_ai_cuda::driver::synchronize_stream(self.0).unwrap();
        }
        fn capture(&self, launch: impl FnOnce()) -> makepad_ai_cuda::CudaGraphExec {
            use makepad_ai_cuda::driver as cuda;
            cuda::begin_stream_capture(self.0, cuda::CUDA_STREAM_CAPTURE_MODE_THREAD_LOCAL).unwrap();
            launch();
            cuda::end_stream_capture(self.0).unwrap().instantiate().unwrap()
        }
    }

    #[cfg(makepad_ai_cuda_kernels)]
    impl Drop for Stream {
        fn drop(&mut self) {
            let _ = makepad_ai_cuda::driver::destroy_stream(self.0);
        }
    }
}
