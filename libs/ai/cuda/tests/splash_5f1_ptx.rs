use makepad_ai_cuda::ptx_library::Library;
use makepad_ai_cuda::splash_diff_core::{diff_core_variants, DIFF_CORE_SOURCES};
use makepad_script::shader_ir_compute::PtxArch;

/// Every specialization compiles for Ada and Blackwell with no local or
/// 64-bit float memory, no 64-bit integer division, static shared memory
/// within 48 KiB and full-warp reductions.
#[test]
fn emit_all_5f1_kernels_clean_ptx_sm89_and_sm120() {
    let mut library = Library::new(DIFF_CORE_SOURCES).unwrap();
    let names = library.names();
    let variants = diff_core_variants();
    for name in &names {
        assert!(variants.iter().any(|v| v.0 == name), "kernel {name} has no launched variant");
    }
    let mut failures = Vec::new();
    for arch in [PtxArch::Sm89, PtxArch::Sm120] {
        for &(name, constants) in &variants {
            let kernel = match library.compile_constants(name, arch, constants) {
                Ok(kernel) => kernel,
                Err(error) => {
                    failures.push(format!("{name} {constants:?} {arch:?}: {error}"));
                    continue;
                }
            };
            let ptx = kernel.code.as_text().unwrap();
            let mut fail = |what: &str| failures.push(format!("{name} {constants:?} {arch:?}: {what}"));
            for op in [".local ", ".f64", "div.u64", "rem.u64", "div.s64", "rem.s64", "activemask", "vote."] {
                if ptx.contains(op) {
                    fail(op);
                }
            }
            if kernel.layout.shared_bytes > 49_152 || kernel.layout.dynamic_shared_bytes != 0 {
                fail(&format!("shared {} dynamic {}", kernel.layout.shared_bytes, kernel.layout.dynamic_shared_bytes));
            }
            if name.contains("norm") && !ptx.contains("shfl.sync.down.b32") {
                fail("no warp shuffle reduction");
            }
            if name.ends_with("_cached") && kernel.layout.shared_bytes < 12_288 {
                fail("row cache not in shared memory");
            }
        }
    }
    assert!(failures.is_empty(), "{} failures:\n{}", failures.len(), failures.join("\n"));
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
mod gpu {
    use makepad_ai_cuda::{cudaStream_t, ptx_driver::PtxDevice, splash_diff_core as splash};
    use makepad_ai_loader::quant::{f16_to_f32, f32_to_f16_rn};
    use std::ptr::{null, null_mut};
    use std::sync::Arc;

    macro_rules! call {
        ($f:ident($($a:expr),* $(,)?)) => {
            unsafe { splash::$f($($a),*) }
        };
    }

    // -----------------------------------------------------------------
    // Device buffers and data.

    fn device() -> Arc<PtxDevice> {
        let device = PtxDevice::primary(0).expect("CUDA device");
        device.make_current().unwrap();
        device
    }

    struct Buf {
        device: Arc<PtxDevice>,
        at: u64,
        bytes: usize,
    }

    fn raw<T: Copy>(values: &[T]) -> Vec<u8> {
        let bytes = std::mem::size_of_val(values);
        unsafe { std::slice::from_raw_parts(values.as_ptr().cast::<u8>(), bytes) }.to_vec()
    }

    impl Buf {
        /// `bytes` of 0xAB, a pattern no output of these tests produces.
        fn new(device: &Arc<PtxDevice>, bytes: usize) -> Self {
            let at = device.alloc(bytes.max(16)).unwrap();
            device.memset_u8(at, 0xAB, bytes.max(16), null_mut()).unwrap();
            Self { device: device.clone(), at, bytes }
        }
        fn of<T: Copy>(device: &Arc<PtxDevice>, values: &[T]) -> Self {
            let b = Self::new(device, std::mem::size_of_val(values));
            b.write(values);
            b
        }
        fn write<T: Copy>(&self, values: &[T]) {
            self.device.upload(self.at, &raw(values), null_mut()).unwrap();
        }
        fn p<T>(&self) -> *mut T {
            self.at as usize as *mut T
        }
        fn bytes(&self) -> Vec<u8> {
            self.device.sync_stream(null_mut()).unwrap();
            let mut out = vec![0; self.bytes];
            self.device.download(&mut out, self.at, null_mut()).unwrap();
            out
        }
        fn f32s(&self) -> Vec<f32> {
            self.bytes().chunks_exact(4).map(|b| f32::from_le_bytes(b.try_into().unwrap())).collect()
        }
        fn u16s(&self) -> Vec<u16> {
            self.bytes().chunks_exact(2).map(|b| u16::from_le_bytes(b.try_into().unwrap())).collect()
        }
        /// bf16 words widened to f32.
        fn bf16s(&self) -> Vec<f32> {
            self.u16s().into_iter().map(bf).collect()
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
            (self.0 >> 32) as u32
        }
        /// Uniform in [-1, 1).
        fn f(&mut self) -> f32 {
            (self.u32() >> 8) as f32 / 8388608.0 - 1.0
        }
        fn fs(&mut self, n: usize, scale: f32) -> Vec<f32> {
            (0..n).map(|_| self.f() * scale).collect()
        }
    }

    fn bf(h: u16) -> f32 {
        f32::from_bits((h as u32) << 16)
    }
    fn bf16_trunc(v: f32) -> u16 {
        (v.to_bits() >> 16) as u16
    }
    fn bf16_rn(v: f32) -> u16 {
        if v.is_nan() {
            return 0x7fc0;
        }
        let b = v.to_bits();
        (b.wrapping_add(0x7fff + ((b >> 16) & 1)) >> 16) as u16
    }
    fn round_bf16(v: f32) -> f32 {
        if v.to_bits() & 0x7f80_0000 == 0x7f80_0000 { v } else { bf(bf16_rn(v)) }
    }

    // -----------------------------------------------------------------
    // Checks.

    /// `got` within `tol * max(1, mag)` of `want`, NaN for NaN, equal at
    /// infinities.
    fn near(case: &str, got: &[f32], want: &[f64], mag: &[f64], tol: f64) {
        assert_eq!(got.len(), want.len(), "{case}: length");
        for (i, (&g, &w)) in got.iter().zip(want).enumerate() {
            let ok = if tol == 0.0 {
                g.to_bits() == (w as f32).to_bits()
            } else if w.is_nan() {
                g.is_nan()
            } else if w.is_infinite() {
                g as f64 == w
            } else {
                ((g as f64) - w).abs() <= tol * mag[i].max(1.0)
            };
            assert!(ok, "{case} [{i}]: got {g:e} ({:#010x}), expected {w:e}, tolerance {tol:e} x {:e}",
                g.to_bits(), mag[i].max(1.0));
        }
    }

    fn abs_of(want: &[f64]) -> Vec<f64> {
        want.iter().map(|w| w.abs()).collect()
    }

    /// Runs the Splash path and checks it against the CPU reference.
    fn verify(case: &str, run: &dyn Fn() -> Vec<f32>, want: &[f64], mag: &[f64], tol: f64) {
        near(&format!("{case}: Splash vs CPU"), &run(), want, mag, tol);
    }

    fn s() -> cudaStream_t {
        null_mut()
    }

    #[derive(Clone, Copy)]
    enum Storage {
        F32,
        F16,
        Bf16,
    }

    impl Storage {
        fn width(self) -> usize {
            match self {
                Self::F32 => 4,
                Self::F16 | Self::Bf16 => 2,
            }
        }

        fn read(self, buf: &Buf) -> Vec<f32> {
            match self {
                Self::F32 => buf.f32s(),
                Self::F16 => buf.u16s().into_iter().map(f16_to_f32).collect(),
                Self::Bf16 => buf.bf16s(),
            }
        }
    }

    // Allocate a fresh output. An in-place operation or a strided
    // output can supply its initial contents with `from`.
    macro_rules! case {
        ($device:expr, $shape:expr, $storage:ident, $len:expr, $tol:expr,
         |$i:ident| $expected:expr, $(from $initial:expr,)? |$out:ident| $op:ident($($arg:expr),* $(,)?)) => {{
            let storage = Storage::$storage;
            let name = format!("{} {}", stringify!($op), $shape);
            let want: Vec<f64> = (0..$len).map(|$i| ($expected) as f64).collect();
            verify(&name, &|| {
                let $out = Buf::new(&$device, want.len() * storage.width());
                $($out.write($initial);)?
                assert_eq!(call!($op($($arg),*)), 0, "{name}: launch");
                storage.read(&$out)
            }, &want, &abs_of(&want), $tol);
        }};
    }

    fn half(x: f32) -> f32 {
        f16_to_f32(f32_to_f16_rn(x))
    }

    #[test]
    fn parity_5f1_bf16_f16_conversions_11() {
        let device = device();
        let mut rng = Rng(51);
        // Even and odd halfway significands for both formats, and values on
        // either side of the zero/subnormal and subnormal/normal boundaries.
        let special = [
            -0.0, 0.0, f32::INFINITY, f32::NEG_INFINITY,
            f32::from_bits(1), -f32::from_bits(1), bf(1), -bf(1),
            f16_to_f32(1), -f16_to_f32(1), f16_to_f32(0x03ff), f16_to_f32(0x0400),
            f32::from_bits(0x3f80_8000), f32::from_bits(0x3f81_8000),
            f32::from_bits(0x3f80_1000), f32::from_bits(0x3f80_3000), 65520.0,
        ];
        for (rows, cols) in [(1usize, 1usize), (1, 17), (16, 64), (1, 4099)] {
            let len = rows * cols;
            let (r, c, n) = (rows as u32, cols as u32, len as u32);
            let shape = format!("{rows}x{cols}");
            let mut x = rng.fs(len, 4.0);
            let count = special.len().min(len);
            x[..count].copy_from_slice(&special[..count]);
            let delta = rng.fs(len, 0.5);
            let bias = rng.fs(cols, 0.25);
            let h: Vec<_> = x.iter().copied().map(f32_to_f16_rn).collect();
            let xf = Buf::of(&device, &x);
            let xh = Buf::of(&device, &h);
            let add = Buf::of(&device, &delta);
            let column = Buf::of(&device, &bias);

            case!(device, shape, F32, len, 0.0, |i| round_bf16(x[i]),
                |out| bf16_round_f32(xf.p(), out.p(), n, s()));
            case!(device, shape, F32, len, 0.0, |i| round_bf16(x[i] + delta[i]),
                |out| add_bf16_f32(xf.p(), add.p(), out.p(), n, s()));
            case!(device, shape, F16, len, 0.0, |i| half(x[i]),
                |out| f32_to_f16(xf.p(), out.p(), n, s()));
            case!(device, shape, F32, len, 0.0, |i| f16_to_f32(h[i]),
                |out| f16_to_f32_precise(xh.p(), out.p(), n, s()));
            case!(device, shape, Bf16, len, 0.0, |i| round_bf16(x[i]),
                |out| f32_to_bf16_rn(xf.p(), out.p(), n, s()));
            case!(device, shape, F16, len, 0.0, |i| half(round_bf16(x[i])),
                |out| f32_to_bf16_rn_f16(xf.p(), out.p(), n, s()));
            case!(device, shape, F16, len, 0.0, |i| half(bf(bf16_trunc(x[i]))),
                |out| f32_to_bf16_trunc_f16(xf.p(), out.p(), n, s()));
            case!(device, shape, F32, len, 0.0, |i| f16_to_f32(h[i]) + bias[i % cols],
                |out| f16_bias_to_f32(xh.p(), column.p(), out.p(), r, c, s()));
            case!(device, shape, F16, len, 0.0, |i| half(f16_to_f32(h[i]) + bias[i % cols]),
                from &h, |out| f16_bias_inplace(out.p(), column.p(), r, c, s()));

            let off = if cols % 4 == 0 { 4 } else { 1 };
            let stride = off + cols + 4;
            let mut slab = vec![0x4788u16; rows * stride];
            for (row, values) in x.chunks_exact(cols).enumerate() {
                for (j, &v) in values.iter().enumerate() {
                    slab[row * stride + off + j] = bf16_rn(v);
                }
            }
            let packed = Buf::of(&device, &slab);
            case!(device, shape, F32, len, 0.0, |i| bf(slab[(i / cols) * stride + off + i % cols]),
                |out| bf16_slab_to_f32(packed.p(), out.p(), r, stride as u32, off as u32, c, s()));

            let left = cols.div_ceil(2);
            let right = cols - left;
            let words: Vec<_> = x.iter().rev().take(rows * right).map(|&v| bf16_trunc(v)).collect();
            let rhs = Buf::of(&device, &words);
            case!(device, shape, Bf16, len, 0.0, |i| {
                let (row, col) = (i / cols, i % cols);
                if col < left { round_bf16(x[row * left + col]) }
                else { bf(words[row * right + col - left]) }
            }, |out| concat_f32rn_bf16(xf.p(), rhs.p(), out.p(), r, left as u32, right as u32, s()));
        }
    }

    #[test]
    fn parity_5f1_elem_broadcast_gated_12() {
        let device = device();
        let mut rng = Rng(52);
        for cols in [17usize, 256] {
            let rows = 5;
            let len = rows * cols;
            let (r, c, n) = (rows as u32, cols as u32, len as u32);
            let shape = format!("{rows}x{cols}");
            let x = rng.fs(len, 2.0);
            let u = rng.fs(len, 1.5);
            let gate = rng.fs(cols, 1.0);
            let shift = rng.fs(cols, 0.5);
            let a = Buf::of(&device, &x);
            let b = Buf::of(&device, &u);
            let g = Buf::of(&device, &gate);
            let sh = Buf::of(&device, &shift);
            case!(device, shape, F32, len, 1e-6, |i| x[i] as f64 + u[i] as f64,
                |out| add_f32_precise(a.p(), b.p(), out.p(), n, s()));
            case!(device, shape, F32, len, 1e-6, |i| x[i] as f64 * u[i] as f64,
                |out| mul_f32_precise(a.p(), b.p(), out.p(), n, s()));
            let plus = |i: usize| x[i] as f64 + gate[i % cols] as f64;
            case!(device, shape, F32, len, 1e-6, |i| plus(i),
                |out| add_rows_vec_f32(a.p(), g.p(), out.p(), r, c, s()));
            case!(device, shape, F32, len, 1e-6, |i| plus(i),
                |out| add_cols_broadcast_f32(a.p(), g.p(), out.p(), r, c, s()));
            case!(device, shape, F32, len, 1e-6, |i| x[i] as f64 * gate[i % cols] as f64,
                |out| mul_rows_vec_f32(a.p(), g.p(), out.p(), r, c, s()));
            case!(device, shape, F32, len, 1e-6, |i| x[i] as f64 + gate[i / cols] as f64,
                from &x, |out| add_planes_vec_f32(out.p(), g.p(), c, r, s()));
            case!(device, shape, F32, len, 1e-6, |i| x[i] as f64 + u[i] as f64 * gate[i % cols] as f64,
                |out| gated_residual_vec_f32(a.p(), b.p(), g.p(), out.p(), r, c, s()));
            case!(device, shape, F32, len, 0.0, |i| round_bf16(gate[i % cols].mul_add(u[i], x[i])),
                |out| gated_residual_vec_round_bf16_f32(a.p(), b.p(), g.p(), out.p(), r, c, s()));
            case!(device, shape, F32, len, 0.0, |i| round_bf16(x[i] + round_bf16(gate[i % cols].mul_add(u[i], 0.0))),
                |out| gated_residual_round_add_bf16_f32(a.p(), b.p(), g.p(), out.p(), r, c, s()));
            case!(device, shape, F32, len, 1e-6, |i| x[i] as f64 * (1.0 + gate[i % cols] as f64) + shift[i % cols] as f64,
                |out| adaln_mod_f32(a.p(), g.p(), sh.p(), out.p(), r, c, s()));

            let indices = [2u32, 0, 2, 1, 0];
            let off = if cols % 4 == 0 { 4 } else { 1 };
            let stride = cols + off + 4;
            let table = rng.fs(3 * stride, 2.0);
            let t = Buf::of(&device, &table);
            let ix = Buf::of(&device, &indices);
            case!(device, shape, F32, len, 1e-6, |i| {
                let weight = table[indices[i / cols] as usize * stride + off + i % cols];
                x[i] as f64 + u[i] as f64 * weight as f64
            }, |out| gated_residual_indexed_f32(a.p(), b.p(), t.p(), ix.p(), out.p(), r, c, stride as u32, off as u32, s()));

            let dst_stride = cols + 8;
            let src = rng.fs(rows * stride, 4.0);
            let source = Buf::of(&device, &src);
            let initial = vec![13.5f32; rows * dst_stride];
            case!(device, shape, F32, initial.len(), 0.0, |i| {
                let col = i % dst_stride;
                if col < cols { src[(i / dst_stride) * stride + col] } else { initial[i] }
            }, from &initial, |out| copy_submatrix_f32(source.p(), out.p(), stride as u32, dst_stride as u32, r, c, s()));
        }
    }
    #[cfg(makepad_ai_cuda_kernels)]
    use makepad_ai_cuda::launch_profile as profile;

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


    #[cfg(makepad_ai_cuda_kernels)]
    fn check_swiglu_profile(device: &Arc<PtxDevice>) {
        let stream = Stream::new();
        let x = Buf::of(device, &[1.0f32, 2.0, -0.5, 0.25]);
        let out = Buf::new(device, 8);
        device.sync_stream(s()).unwrap();
        let launch = || unsafe {
            assert_eq!(splash::swiglu_value_gate_f32(x.p(), out.p(), 1, 2, stream.0), 0, "swiglu launch");
        };
        launch();
        stream.sync();
        profile::clear();
        assert_eq!(profile::begin(2, stream.0), 0, "swiglu profile begin");
        let graph = stream.capture(|| {
            assert_eq!(profile::capture_start(), 0, "swiglu capture start");
            launch();
            assert_eq!(profile::capture_stop(), 0, "swiglu capture stop");
        });
        graph.launch(stream.0).unwrap();
        stream.sync();
        let (mut span, mut count) = (0.0, 0);
        let mut names = Vec::new();
        assert_eq!(profile::end(&mut span, &mut count), 0, "swiglu profile end");
        for i in 0..count {
            let timing = profile::read(i).expect("swiglu profile read");
            assert!(timing.microseconds >= 0.0, "invalid timing at {i}");
            names.push(timing.name.to_string_lossy().into_owned());
        }
        profile::clear();
        assert!(names.iter().any(|name| name == "swiglu"), "launch profile lacks swiglu: {names:?}");
    }

    fn gelu(x: f64) -> f64 {
        0.5 * x * (1.0 + ((2.0 / std::f64::consts::PI).sqrt() * x * (1.0 + 0.044715 * x * x)).tanh())
    }

    fn silu(x: f64) -> f64 {
        x / (1.0 + (-x).exp())
    }

    // Power series for the integral of exp(-t²), for |x| <= 3/sqrt(2).
    fn erf(x: f64) -> f64 {
        let (mut power, mut value) = (x, x);
        for k in 1..36 {
            power *= -x * x / f64::from(k);
            value += power / f64::from(2 * k + 1);
        }
        value * 2.0 / std::f64::consts::PI.sqrt()
    }

    #[test]
    fn parity_5f1_activations_glu_snake_14() {
        let device = device();
        let mut rng = Rng(53);
        for cols in [17usize, 128] {
            let rows = 3;
            let len = rows * cols;
            let (r, c, n) = (rows as u32, cols as u32, len as u32);
            let shape = format!("{rows}x{cols}");
            let x = rng.fs(2 * len, 3.0);
            let h: Vec<_> = x.iter().copied().map(f32_to_f16_rn).collect();
            let scale: Vec<_> = rng.fs(cols, 1.0).into_iter().map(|v| v + 1.25).collect();
            let shift = rng.fs(cols, 0.75);
            let a = Buf::of(&device, &x);
            let ah = Buf::of(&device, &h);
            let g = Buf::of(&device, &scale);
            let b = Buf::of(&device, &shift);
            case!(device, shape, F32, len, 1e-5, |i| gelu(x[i] as f64),
                |out| gelu_f32_precise(a.p(), out.p(), n, s()));
            case!(device, shape, F32, len, 1e-5, |i| {
                let v = x[i] as f64;
                0.5 * v * (1.0 + erf(v * std::f64::consts::FRAC_1_SQRT_2))
            }, |out| gelu_erf_f32(a.p(), out.p(), n, s()));
            case!(device, shape, F32, len, 1e-5, |i| silu(x[i] as f64),
                |out| silu_f32_precise(a.p(), out.p(), n, s()));
            for bias in [false, true] {
                let label = format!("{shape} bias={bias}");
                case!(device, label, F16, len, 2e-3, |i| {
                    let v = f16_to_f32(h[i]) + if bias { shift[i % cols] } else { 0.0 };
                    half(gelu(v as f64) as f32)
                }, |out| gelu_f16(ah.p(), if bias { b.p() } else { null() }, out.p(), r, c, s()));
            }
            let up = Buf::of(&device, &x[len..]);
            case!(device, shape, F32, len, 1e-5, |i| round_bf16(round_bf16(silu(x[i] as f64) as f32) * x[len + i]),
                |out| silu_round_mul_round_bf16_f32(a.p(), up.p(), out.p(), n, s()));
            case!(device, shape, F32, len, 1e-5, |i| (0.7f32 as f64 * x[i] as f64).tanh() * scale[i % cols] as f64 + shift[i % cols] as f64,
                |out| dyt_f32(a.p(), g.p(), b.p(), out.p(), r, c, 0.7, s()));
            let sine_sq = |i: usize| (scale[i % cols] as f64 * x[i] as f64).sin().powi(2);
            case!(device, shape, F32, len, 1e-5, |i| x[i] as f64 + shift[i % cols] as f64 * sine_sq(i),
                |out| snake_rows_f32(a.p(), g.p(), b.p(), out.p(), r, c, s()));
            case!(device, shape, F32, len, 1e-5, |i| x[i] as f64 + sine_sq(i) / (scale[i % cols] as f64 + 1e-9),
                |out| snake_cols_f32(a.p(), g.p(), out.p(), r, c, s()));

            let value = |i: usize| (i / cols) * 2 * cols + i % cols;
            case!(device, shape, F32, len, 1e-5, |i| x[value(i)] as f64 * silu(x[value(i) + cols] as f64),
                |out| swiglu_value_gate_f32(a.p(), out.p(), r, c, s()));
            case!(device, shape, F16, len, 2e-3, |i| {
                let v = f16_to_f32(h[value(i)]) as f64;
                half((v * silu(f16_to_f32(h[value(i) + cols]) as f64)) as f32)
            }, |out| swiglu_value_gate_f16(ah.p(), out.p(), r, c, s()));
            case!(device, shape, F32, len, 1e-5, |i| x[value(i)] as f64 * gelu(x[value(i) + cols] as f64),
                |out| geglu_tanh_value_gate_f32(a.p(), out.p(), r, c, s()));
            case!(device, shape, F32, len, 1e-5, |i| (x[value(i)] as f64).tanh() / (1.0 + (-(x[value(i) + cols] as f64)).exp()),
                |out| wavenet_gate_f32(a.p(), out.p(), r, c, s()));

            let off = if cols % 4 == 0 { 4 } else { 1 };
            let stride = 2 * cols + off + 4;
            let slab = rng.fs(rows * stride, 2.0);
            let words: Vec<_> = slab.iter().copied().map(bf16_rn).collect();
            let slab32 = Buf::of(&device, &slab);
            let slab16 = Buf::of(&device, &words);
            let gate = |i: usize| i / cols * stride + off + i % cols;
            case!(device, shape, F32, len, 1e-5, |i| silu(slab[gate(i)] as f64) * slab[gate(i) + cols] as f64,
                |out| swiglu_gate_first_strided_f32(slab32.p(), out.p(), r, stride as u32, off as u32, c, s()));
            case!(device, shape, Bf16, len, 1e-5, |i| {
                let v = bf(words[gate(i) + cols]) as f64 * silu(bf(words[gate(i)]) as f64);
                round_bf16(v as f32)
            }, |out| swiglu_gate_first_bf16slab(slab16.p(), out.p(), r, stride as u32, off as u32, c, s()));
        }
        #[cfg(makepad_ai_cuda_kernels)]
        check_swiglu_profile(&device);
    }

    #[test]
    fn parity_5f1_layernorm_rmsnorm_9() {
        let device = device();
        let mut rng = Rng(54);
        let eps = 1e-5f32;
        for cols in [17usize, 256, 768, 1024, 3072, 3073] {
            let rows = 2;
            let len = rows * cols;
            let (r, c) = (rows as u32, cols as u32);
            let shape = format!("{rows}x{cols}");
            let x = rng.fs(len, 2.0);
            let gamma = rng.fs(cols, 1.0);
            let beta = rng.fs(cols, 0.4);
            let a = Buf::of(&device, &x);
            let g = Buf::of(&device, &gamma);
            let b = Buf::of(&device, &beta);
            let mut norm = Vec::with_capacity(len);
            for row in x.chunks_exact(cols) {
                let mean = row.iter().map(|&v| v as f64).sum::<f64>() / cols as f64;
                let var = row.iter().map(|&v| (v as f64 - mean).powi(2)).sum::<f64>() / cols as f64;
                norm.extend(row.iter().map(|&v| (v as f64 - mean) / (var + eps as f64).sqrt()));
            }
            let affine = |i: usize, add: f64| norm[i] * (gamma[i % cols] as f64 + add) + beta[i % cols] as f64;
            case!(device, shape, F32, len, 1e-5, |i| affine(i, 1.0),
                |out| layer_norm_mul_add_f32(a.p(), g.p(), b.p(), out.p(), r, c, eps, 1.0, s()));
            case!(device, shape, F16, len, 2e-3, |i| half(affine(i, 1.0) as f32),
                |out| layer_norm_mul_add_f32_out16(a.p(), g.p(), b.p(), out.p(), r, c, eps, 1.0, s()));
            case!(device, shape, Bf16, len, 1e-5, |i| round_bf16(affine(i, 1.0) as f32),
                |out| layer_norm_mul_add_f32_out_bf16(a.p(), g.p(), b.p(), out.p(), r, c, eps, 1.0, s()));
            if cols % 4 == 0 {
                let name = format!("layer_norm_pytorch_f32 {shape}");
                let want: Vec<_> = (0..len).map(|i| affine(i, 0.0)).collect();
                verify(&name, &|| {
                    let out = Buf::new(&device, len * 4);
                    assert_eq!(call!(layer_norm_pytorch_f32(a.p(), g.p(), b.p(), out.p(), r, c, eps, s())), 0,
                        "{name}: launch");
                    out.f32s()
                }, &want, &abs_of(&want), 1e-5);
            }
        }

        for cols in [31usize, 256, 1024] {
            let rows = 4;
            let (r, c) = (rows as u32, cols as u32);
            let stride = cols + 3;
            let shape = format!("{rows}x{cols} stride={stride}");
            let x = rng.fs(rows * stride, 2.0);
            let h: Vec<_> = x.iter().copied().map(f32_to_f16_rn).collect();
            let weights = rng.fs(2 * cols, 1.5);
            let a = Buf::of(&device, &x);
            let ah = Buf::of(&device, &h);
            let w = Buf::of(&device, &weights);
            let inv = |row: usize, pitch: usize, is_half: bool| {
                let sum: f64 = (row * pitch..row * pitch + cols).map(|i| {
                    let v = if is_half { f16_to_f32(h[i]) } else { x[i] };
                    (v as f64).powi(2)
                }).sum();
                (sum / cols as f64 + eps as f64).sqrt().recip()
            };
            let half_inv: Vec<_> = (0..rows).map(|row| inv(row, stride, true)).collect();
            let stride_inv: Vec<_> = (0..rows).map(|row| inv(row, stride, false)).collect();
            let packed_inv: Vec<_> = (0..rows).map(|row| inv(row, cols, false)).collect();
            let pad = 17.0f32;
            let h_init = vec![f32_to_f16_rn(pad); x.len()];
            let f_init = vec![pad; x.len()];
            case!(device, shape, F16, x.len(), 2e-3, |i| {
                let col = i % stride;
                if col >= cols { pad } else {
                    half((f16_to_f32(h[i]) as f64 * half_inv[i / stride] * weights[col] as f64) as f32)
                }
            }, from &h_init, |out| rms_norm_rows_weighted_f16(ah.p(), w.p(), out.p(), r, stride as u32, c, eps, s()));
            case!(device, shape, F32, x.len(), 1e-5, |i| {
                let col = i % stride;
                if col >= cols { pad } else {
                    round_bf16((x[i] as f64 * stride_inv[i / stride] * weights[col] as f64) as f32)
                }
            }, from &f_init, |out| rms_norm_weighted_precise_round_bf16(a.p(), w.p(), out.p(), r, stride as u32, c, eps, s()));

            let packed = format!("{rows}x{cols}");
            case!(device, packed, F32, rows * cols, 1e-5, |i| {
                x[i] as f64 * packed_inv[i / cols] * weights[i % (2 * cols)] as f64
            }, |out| rms_norm_perhead_f32(a.p(), w.p(), out.p(), r, c, 2, eps, s()));

            let ids = [2u32, 0, 1, 2];
            let scale = 2;
            let shift = scale + cols + 1;
            let pitch = shift + cols + 2;
            let table = rng.fs(3 * pitch, 0.7);
            let tab = Buf::of(&device, &table);
            let ix = Buf::of(&device, &ids);
            let modulated = |i: usize| {
                let row = i / cols;
                let col = i % cols;
                let at = ids[row] as usize * pitch + col;
                let weighted = x[i] as f64 * packed_inv[row] * weights[col] as f64;
                weighted * (1.0 + table[at + scale] as f64) + table[at + shift] as f64
            };
            case!(device, packed, F32, rows * cols, 1e-5, |i| modulated(i),
                |out| rms_norm_mod_indexed_f32(a.p(), w.p(), tab.p(), ix.p(), out.p(), r, c,
                    pitch as u32, scale as u32, shift as u32, eps, s()));
            case!(device, packed, F16, rows * cols, 2e-3, |i| half(modulated(i) as f32),
                |out| rms_norm_mod_indexed_out16(a.p(), w.p(), tab.p(), ix.p(), out.p(), r, c,
                    pitch as u32, scale as u32, shift as u32, eps, s()));
        }
    }

    #[test]
    fn parity_5f1_rope_audio1d_9() {
        let device = device();
        let mut rng = Rng(55);
        let (tokens, heads) = (3usize, 2usize);
        let (t, h) = (tokens as u32, heads as u32);
        for (rot, tail) in [(7usize, 5usize), (128, 0)] {
            let dim = 2 * rot + tail;
            let len = tokens * heads * dim;
            let shape = format!("{tokens}x{heads}x{dim} rot_half={rot}");
            let x = rng.fs(len, 2.0);
            let words: Vec<_> = x.iter().copied().map(f32_to_f16_rn).collect();
            let angles = rng.fs(tokens * rot, 3.0);
            let cos: Vec<_> = angles.iter().map(|v| v.cos()).collect();
            let sin: Vec<_> = angles.iter().map(|v| v.sin()).collect();
            let a = Buf::of(&device, &x);
            let ah = Buf::of(&device, &words);
            let cb = Buf::of(&device, &cos);
            let sb = Buf::of(&device, &sin);
            let (c, d) = (rot as u32, dim as u32);

            // Interleaved rows have width 2*rot, with a shared table per token.
            let interleaved = |i: usize, is_half: bool| {
                let pair = i / 2;
                let j = pair / (heads * rot) * rot + pair % rot;
                let read = |k: usize| if is_half { f16_to_f32(words[k]) as f64 } else { x[k] as f64 };
                let (u, v) = (read(2 * pair), read(2 * pair + 1));
                let (co, si) = (cos[j] as f64, sin[j] as f64);
                if i % 2 == 0 { u * co - v * si } else { u * si + v * co }
            };
            let pairs_len = tokens * heads * rot * 2;
            case!(device, shape, F32, pairs_len, 1e-5, |i| interleaved(i, false),
                |out| rope_interleaved_f32(a.p(), cb.p(), sb.p(), out.p(), t, h, c, s()));
            case!(device, shape, F16, pairs_len, 1e-5, |i| half(interleaved(i, true) as f32),
                |out| rope_interleaved_f16(ah.p(), cb.p(), sb.p(), out.p(), t, h, c, s()));

            let mut full = x.iter().map(|&v| v as f64).collect::<Vec<_>>();
            let mut fp16: Vec<_> = words.iter().copied().map(f16_to_f32).collect();
            let mut products = x.clone();
            let mut stores: Vec<_> = x.iter().copied().map(round_bf16).collect();
            for row in 0..tokens * heads {
                for k in 0..rot {
                    let (lo, hi) = (row * dim + k, row * dim + rot + k);
                    let j = row / heads * rot + k;
                    let (co, si) = (cos[j], sin[j]);
                    let (u, v) = (x[lo], x[hi]);
                    full[lo] = u as f64 * co as f64 - v as f64 * si as f64;
                    full[hi] = v as f64 * co as f64 + u as f64 * si as f64;
                    let (uh, vh) = (f16_to_f32(words[lo]), f16_to_f32(words[hi]));
                    fp16[lo] = half(uh.mul_add(co, -(vh * si)));
                    fp16[hi] = half(vh.mul_add(co, uh * si));
                    products[lo] = round_bf16(round_bf16(u * co) - round_bf16(v * si));
                    products[hi] = round_bf16(round_bf16(v * co) + round_bf16(u * si));
                    stores[lo] = round_bf16(u.mul_add(co, -(v * si)));
                    stores[hi] = round_bf16(v.mul_add(co, u * si));
                }
            }
            case!(device, shape, F32, len, 1e-5, |i| full[i],
                |out| rope_half_f32(a.p(), cb.p(), sb.p(), out.p(), t, h, d, c, s()));
            case!(device, shape, F16, len, 1e-5, |i| fp16[i],
                |out| rope_half_f16(ah.p(), cb.p(), sb.p(), out.p(), t, h, d, c, s()));
            case!(device, shape, F32, len, 0.0, |i| products[i],
                |out| rope_half_bf16_f32(a.p(), cb.p(), sb.p(), out.p(), t, h, d, c, s()));
            case!(device, shape, F32, len, 0.0, |i| stores[i],
                |out| rope_half_round_bf16_f32(a.p(), cb.p(), sb.p(), out.p(), t, h, d, c, s()));
        }

        for ch in [7usize, 16] {
            let rows = 13;
            let x = rng.fs(rows * ch, 1.5);
            let a = Buf::of(&device, &x);
            let (r, c) = (rows as u32, ch as u32);
            for k in [3usize, 7] {
                let weights = rng.fs(ch * k, 0.5);
                let bias = rng.fs(ch, 0.3);
                let w = Buf::of(&device, &weights);
                let b = Buf::of(&device, &bias);
                for with_bias in [false, true] {
                    let shape = format!("{rows}x{ch} k={k} bias={with_bias}");
                    case!(device, shape, F32, x.len(), 1e-5, |i| {
                        let col = i % ch;
                        let mut sum = if with_bias { bias[col] as f64 } else { 0.0 };
                        for j in 0..k {
                            let t = (i / ch + j) as isize - (k / 2) as isize;
                            if (0..rows as isize).contains(&t) {
                                sum += x[t as usize * ch + col] as f64 * weights[col * k + j] as f64;
                            }
                        }
                        sum
                    }, |out| dwconv1d_f32(a.p(), w.p(), if with_bias { b.p() } else { null() }, out.p(), r, c, k as u32, s()));
                }
            }

            let stride = 3;
            let pad = 1;
            let out_rows = (rows + 1) * stride;
            let high = rng.fs(rows * stride * ch, 1.0);
            let low = rng.fs(high.len(), 0.5);
            let hi = Buf::of(&device, &high);
            let lo = Buf::of(&device, &low);
            case!(device, format!("{rows}->{out_rows}x{ch}"), F32, out_rows * ch, 1e-5, |i| {
                let at = i + pad * ch;
                let mut sum = 0.0;
                if at < high.len() { sum += high[at] as f64; }
                if (stride * ch..stride * ch + low.len()).contains(&at) { sum += low[at - stride * ch] as f64; }
                sum
            }, |out| tconv_stitch_f32(hi.p(), lo.p(), out.p(), r, out_rows as u32, c, stride as u32, pad as u32, s()));

            let params = rng.fs(2 * ch + 24, 0.5);
            let pb = Buf::of(&device, &params);
            let scale = 0.75;
            // Construct the complete upsampled signal first. The downsample
            // then reads its clamped halo, independently of the fused kernel.
            let mut up = vec![0.0; 2 * rows * ch];
            for t in 0..2 * rows {
                for col in 0..ch {
                    let mut v = 0.0;
                    for tap in (0..12).filter(|k| (t + 15 - k) % 2 == 0) {
                        let src = (((t + 15 - tap) / 2) as isize - 5).clamp(0, rows as isize - 1);
                        v += params[2 * ch + tap] as f64 * (scale * x[src as usize * ch + col] as f64);
                    }
                    up[t * ch + col] = v + params[ch + col] as f64 * (params[col] as f64 * v).sin().powi(2);
                }
            }
            case!(device, format!("{rows}x{ch}"), F32, x.len(), 1e-5, |i| {
                (0..12).map(|tap| {
                    let t = ((2 * (i / ch) + tap) as isize - 5).clamp(0, (2 * rows - 1) as isize);
                    up[t as usize * ch + i % ch] * params[2 * ch + 12 + tap] as f64
                }).sum::<f64>()
            }, |out| alias_snake_updown2x_f32(a.p(), pb.p(), out.p(), r, c, scale as f32, s()));
        }
    }

    #[cfg(makepad_ai_cuda_kernels)]
    fn graph_capture(device: &Arc<PtxDevice>) {
        let (rows, cols, heads) = (4u32, 32u32, 2u32);
        let dim = cols / heads;
        let count = (rows * cols) as usize;
        let mut rng = Rng(56);
        let input = Buf::of(device, &rng.fs(count, 2.0));
        let update = Buf::of(device, &rng.fs(count, 1.0));
        let gamma = Buf::of(device, &rng.fs(cols as usize, 0.8));
        let beta = Buf::of(device, &rng.fs(cols as usize, 0.3));
        let cos = Buf::of(device, &rng.fs((rows * dim / 2) as usize, 1.0));
        let sin = Buf::of(device, &rng.fs((rows * dim / 2) as usize, 1.0));
        let outputs = || (0..6).map(|k| Buf::new(device, if k == 5 { 2 * count } else { 4 * count })).collect::<Vec<_>>();
        let eager = outputs();
        let replay = outputs();
        device.sync_stream(s()).unwrap();
        let stream = Stream::new();
        let step = |o: &[Buf]| unsafe {
            let st = stream.0;
            assert_eq!(splash::add_f32_precise(input.p(), update.p(), o[0].p(), rows * cols, st), 0, "graph add");
            assert_eq!(splash::add_rows_vec_f32(o[0].p(), beta.p(), o[1].p(), rows, cols, st), 0, "graph broadcast");
            assert_eq!(splash::layer_norm_mul_add_f32(o[1].p(), gamma.p(), beta.p(), o[2].p(), rows, cols, 1e-5, 1.0, st), 0, "graph LN");
            assert_eq!(splash::rms_norm_perhead_f32(o[2].p(), gamma.p(), o[3].p(), rows * heads, dim, heads, 1e-5, st), 0, "graph RMS");
            assert_eq!(splash::rope_half_f32(o[3].p(), cos.p(), sin.p(), o[4].p(), rows, heads, dim, dim / 2, st), 0, "graph RoPE");
            assert_eq!(splash::swiglu_value_gate_f32(o[4].p(), o[5].p(), rows, cols / 2, st), 0, "graph SwiGLU");
        };
        // Capture first, so an eager launch cannot hide a missing preload.
        let graph = stream.capture(|| step(&replay));
        graph.launch(stream.0).unwrap();
        step(&eager);
        stream.sync();
        for ((captured, direct), stage) in replay.iter().zip(&eager).zip(["add", "broadcast", "LN", "RMS", "RoPE", "SwiGLU"]) {
            let bytes = direct.bytes();
            assert!(bytes.chunks_exact(4).all(|word| word != [0xab; 4]), "{stage}: eager output unwritten");
            assert_eq!(captured.bytes(), bytes, "{stage}: graph replay differs from eager");
        }
    }

    fn code(failures: &mut Vec<String>, case: &str, run: &dyn Fn() -> i32, expected: i32) {
        let got = run();
        if got != expected {
            failures.push(format!("{case}: returned {got}, expected {expected}"));
        }
    }

    #[test]
    fn parity_5f1_error_codes_and_graph_capture() {
        let device = device();
        splash::preload_diff_core(0).expect("preload 5f1 before capture");
        #[cfg(makepad_ai_cuda_kernels)]
        graph_capture(&device);

        let data = Buf::new(&device, 256);
        device.sync_stream(s()).unwrap();
        let st = s();
        let mut failures = Vec::new();
        for (r, c, expected, label) in [(0, 4, 0, "empty rows"), (1, 0, 0, "empty width"), (1, 4, 1, "null input")] {
            let n = r * c;
            macro_rules! contract {
                ($op:ident($($arg:expr),*)) => {
                    code(&mut failures, &format!("{} {label}", stringify!($op)),
                        &|| {
                            let input = if n == 0 { data.p() } else { null_mut() };
                            call!($op(input, $($arg,)* st))
                        }, expected)
                };
            }
            contract!(bf16_round_f32(data.p(), n));
            contract!(add_bf16_f32(data.p(), data.p(), n));
            contract!(f32_to_f16(data.p(), n));
            contract!(f16_to_f32_precise(data.p(), n));
            contract!(f32_to_bf16_rn(data.p(), n));
            contract!(f32_to_bf16_rn_f16(data.p(), n));
            contract!(f32_to_bf16_trunc_f16(data.p(), n));
            contract!(f16_bias_to_f32(data.p(), data.p(), r, c));
            contract!(f16_bias_inplace(data.p(), r, c));
            contract!(bf16_slab_to_f32(data.p(), r, 2 * c, 0, c));
            contract!(concat_f32rn_bf16(data.p(), data.p(), r, c, c));

            contract!(add_f32_precise(data.p(), data.p(), n));
            contract!(mul_f32_precise(data.p(), data.p(), n));
            contract!(add_rows_vec_f32(data.p(), data.p(), r, c));
            contract!(add_cols_broadcast_f32(data.p(), data.p(), r, c));
            contract!(mul_rows_vec_f32(data.p(), data.p(), r, c));
            contract!(add_planes_vec_f32(data.p(), c, r));
            contract!(gated_residual_vec_f32(data.p(), data.p(), data.p(), r, c));
            contract!(gated_residual_vec_round_bf16_f32(data.p(), data.p(), data.p(), r, c));
            contract!(gated_residual_round_add_bf16_f32(data.p(), data.p(), data.p(), r, c));
            contract!(adaln_mod_f32(data.p(), data.p(), data.p(), r, c));
            contract!(gated_residual_indexed_f32(data.p(), data.p(), data.p(), data.p(), r, c, 2 * c, 0));
            contract!(copy_submatrix_f32(data.p(), c, c, r, c));

            contract!(gelu_f32_precise(data.p(), n));
            contract!(gelu_erf_f32(data.p(), n));
            contract!(silu_f32_precise(data.p(), n));
            contract!(gelu_f16(data.p(), data.p(), r, c));
            contract!(silu_round_mul_round_bf16_f32(data.p(), data.p(), n));
            contract!(dyt_f32(data.p(), data.p(), data.p(), r, c, 1.0));
            contract!(snake_rows_f32(data.p(), data.p(), data.p(), r, c));
            contract!(snake_cols_f32(data.p(), data.p(), r, c));
            contract!(swiglu_value_gate_f32(data.p(), r, c));
            contract!(swiglu_value_gate_f16(data.p(), r, c));
            contract!(geglu_tanh_value_gate_f32(data.p(), r, c));
            contract!(wavenet_gate_f32(data.p(), r, c));
            contract!(swiglu_gate_first_strided_f32(data.p(), r, 2 * c, 0, c));
            contract!(swiglu_gate_first_bf16slab(data.p(), r, 2 * c, 0, c));

            contract!(layer_norm_mul_add_f32(data.p(), data.p(), data.p(), r, c, 1e-5, 1.0));
            contract!(layer_norm_mul_add_f32_out16(data.p(), data.p(), data.p(), r, c, 1e-5, 1.0));
            contract!(layer_norm_mul_add_f32_out_bf16(data.p(), data.p(), data.p(), r, c, 1e-5, 1.0));
            contract!(layer_norm_pytorch_f32(data.p(), data.p(), data.p(), r, c, 1e-5));
            contract!(rms_norm_rows_weighted_f16(data.p(), data.p(), r, c, c, 1e-5));
            // Its empty rows or width are invalid.
            code(&mut failures, &format!("rms_norm_weighted_precise_round_bf16 {label}"),
                &|| {
                    let input = if n == 0 { data.p() } else { null_mut() };
                    call!(rms_norm_weighted_precise_round_bf16(input, data.p(), data.p(), r, c, c, 1e-5, st))
                }, 1);
            contract!(rms_norm_perhead_f32(data.p(), data.p(), r, c, 1, 1e-5));
            contract!(rms_norm_mod_indexed_f32(data.p(), data.p(), data.p(), data.p(), r, c, 2 * c, 0, c, 1e-5));
            contract!(rms_norm_mod_indexed_out16(data.p(), data.p(), data.p(), data.p(), r, c, 2 * c, 0, c, 1e-5));

            contract!(rope_interleaved_f32(data.p(), data.p(), data.p(), r, 1, c));
            contract!(rope_interleaved_f16(data.p(), data.p(), data.p(), r, 1, c));
            contract!(rope_half_f32(data.p(), data.p(), data.p(), r, 1, 2 * c, c));
            contract!(rope_half_bf16_f32(data.p(), data.p(), data.p(), r, 1, 2 * c, c));
            contract!(rope_half_round_bf16_f32(data.p(), data.p(), data.p(), r, 1, 2 * c, c));
            contract!(rope_half_f16(data.p(), data.p(), data.p(), r, 1, 2 * c, c));
            contract!(tconv_stitch_f32(data.p(), data.p(), 1, r, c, 1, 0));
            contract!(dwconv1d_f32(data.p(), data.p(), data.p(), r, c, 3));
            contract!(alias_snake_updown2x_f32(data.p(), data.p(), r, c, 1.0));
        }
        macro_rules! invalid {
            ($why:literal, $op:ident($($arg:expr),*)) => {
                code(&mut failures, concat!(stringify!($op), " ", $why), &|| call!($op($($arg,)* st)), 1)
            };
        }
        invalid!("cols=3", layer_norm_pytorch_f32(data.p(), data.p(), data.p(), data.p(), 1, 3, 1e-5));
        for k in [0, 4] {
            code(&mut failures, &format!("dwconv1d_f32 k={k}"), &|| {
                call!(dwconv1d_f32(data.p(), data.p(), null(), data.p(), 1, 4, k, st))
            }, 1);
        }
        invalid!("rows=65536", dwconv1d_f32(data.p(), data.p(), null(), data.p(), 65536, 1, 3));
        invalid!("stride=3 n=4", rms_norm_weighted_precise_round_bf16(data.p(), data.p(), data.p(), 1, 3, 4, 1e-5));
        invalid!("t_in=0x40000000", alias_snake_updown2x_f32(data.p(), data.p(), data.p(), 0x4000_0000, 1, 1.0));
        invalid!("slab exceeds stride", bf16_slab_to_f32(data.p(), data.p(), 1, 4, 1, 4));
        invalid!("slab exceeds stride", swiglu_gate_first_bf16slab(data.p(), data.p(), 1, 4, 1, 2));
        invalid!("slab exceeds stride", swiglu_gate_first_strided_f32(data.p(), data.p(), 1, 4, 1, 2));
        invalid!("total overflow", bf16_slab_to_f32(data.p(), data.p(), u32::MAX, 2, 0, 2));
        invalid!("total overflow", concat_f32rn_bf16(data.p(), data.p(), data.p(), u32::MAX, 1, 1));
        invalid!("total overflow", swiglu_gate_first_bf16slab(data.p(), data.p(), u32::MAX, 4, 0, 2));
        invalid!("total overflow", swiglu_gate_first_strided_f32(data.p(), data.p(), u32::MAX, 4, 0, 2));
        invalid!("total overflow", swiglu_value_gate_f32(data.p(), data.p(), u32::MAX, 2));
        invalid!("total overflow", swiglu_value_gate_f16(data.p(), data.p(), u32::MAX, 2));
        invalid!("total overflow", wavenet_gate_f32(data.p(), data.p(), u32::MAX, 2));
        invalid!("total overflow", alias_snake_updown2x_f32(data.p(), data.p(), data.p(), 1 << 29, 8, 1.0));
        // A null input with a column offset is still null.
        invalid!("null input, col_off 4", bf16_slab_to_f32(null(), data.p(), 1, 8, 4, 4));
        invalid!("null input, gate_offset 4", swiglu_gate_first_strided_f32(null(), data.p(), 1, 8, 4, 2));
        invalid!("null input, gate_offset 4", swiglu_gate_first_bf16slab(null(), data.p(), 1, 8, 4, 2));
        // Offsets, widths and 2n that wrap in u32.
        invalid!("col_off + cols wraps", bf16_slab_to_f32(data.p(), data.p(), 1, 4, u32::MAX, 2));
        invalid!("gate_offset + 2n wraps", swiglu_gate_first_strided_f32(data.p(), data.p(), 1, 4, 0, 0x8000_0001));
        invalid!("gate_offset + 2n wraps", swiglu_gate_first_bf16slab(data.p(), data.p(), 1, 4, 0, 0x8000_0001));
        invalid!("a_cols + b_cols wraps", concat_f32rn_bf16(data.p(), data.p(), data.p(), 1, u32::MAX, 2));
        invalid!("2n wraps", swiglu_value_gate_f32(data.p(), data.p(), 1, 0x8000_0000));
        invalid!("2n wraps", swiglu_value_gate_f16(data.p(), data.p(), 1, 0x8000_0000));
        invalid!("2n wraps", geglu_tanh_value_gate_f32(data.p(), data.p(), 1, 0x8000_0000));
        invalid!("2n wraps", wavenet_gate_f32(data.p(), data.p(), 1, 0x8000_0000));
        assert!(failures.is_empty(), "{} contract failures:\n{}", failures.len(), failures.join("\n"));
    }
}
