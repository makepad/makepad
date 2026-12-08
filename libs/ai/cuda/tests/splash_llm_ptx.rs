#![cfg(any(target_os = "linux", target_os = "windows"))]

use makepad_ai_cuda::{
    llm_ops,
    ptx_driver::{CUdeviceptr, PtxDevice},
    splash_llm::preload_llm_kernels,
};
use std::ffi::c_void;
use std::ptr::null_mut;
use std::sync::{Arc, Mutex, MutexGuard};

/// One test at a time on the shared primary context.
static SERIAL: Mutex<()> = Mutex::new(());

struct Fixture {
    device: Arc<PtxDevice>,
    _serial: MutexGuard<'static, ()>,
}

impl Fixture {
    fn new() -> Self {
        let guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let device = PtxDevice::primary(0).expect("Blackwell PTX driver");
        device.make_current().unwrap();
        Self { device, _serial: guard }
    }

    fn filled(&self, count: usize, byte: u8) -> Buffer {
        let address = self.device.alloc(count * 4).unwrap();
        self.device.memset_u8(address, byte, count * 4, null_mut()).unwrap();
        Buffer { device: self.device.clone(), address, count }
    }

    fn upload(&self, values: &[f32]) -> Buffer {
        let address = self.device.alloc(values.len() * 4).unwrap();
        let data: Vec<_> = values.iter().flat_map(|x| x.to_le_bytes()).collect();
        self.device.upload(address, &data, null_mut()).unwrap();
        Buffer { device: self.device.clone(), address, count: values.len() }
    }
}

struct Buffer {
    device: Arc<PtxDevice>,
    address: CUdeviceptr,
    count: usize,
}

impl Buffer {
    fn ptr(&self) -> *mut c_void {
        self.address as usize as *mut c_void
    }

    fn read(&self) -> Vec<f32> {
        let mut bytes = vec![0; self.count * 4];
        self.device.download(&mut bytes, self.address, null_mut()).unwrap();
        bytes.chunks_exact(4).map(|p| f32::from_le_bytes(p.try_into().unwrap())).collect()
    }
}

impl Drop for Buffer {
    fn drop(&mut self) {
        self.device.free(self.address).unwrap();
    }
}

#[test]
fn splash_ptx_layer_norm_parity() {
    let f = Fixture::new();
    // 384: layer_norm_v4 (wg 256); 385: the scalar layer_norm; 4096: the outlier at wg 1024;
    // 8192: the vec4 row loop.
    for (n, offset, in_place) in [
        (384, 0.0, false),
        (384, 1000.0, false),
        (384, 1000.0, true),
        (385, 1000.0, false),
        (4096, 0.0, false),
        (8192, 1000.0, false),
        (8192, 1000.0, true),
    ] {
        let values: Vec<_> = if n == 4096 {
            let mut values = vec![0.0; n];
            values[0] = 10000.0 + 3.0 / 1024.0;
            values
        } else {
            (0..n).map(|i| offset + ((i * 73 % 109) as f32 - 51.3) / 37.0).collect()
        };
        let mean = values.iter().map(|&x| x as f64).sum::<f64>() / n as f64;
        let var = values.iter().map(|&x| (x as f64 - mean).powi(2)).sum::<f64>() / n as f64;
        let eps = 1e-5f32;
        let expected: Vec<_> =
            values.iter().map(|&x| (x as f64 - mean) / (var + eps as f64).sqrt()).collect();
        let x = f.upload(&values);
        let separate = f.upload(&vec![0.0; n]);
        let dst = if in_place { &x } else { &separate };
        let stride = n * 4;
        let run = || unsafe {
            llm_ops::layer_norm(
                x.ptr(),
                dst.ptr(),
                n as i32,
                1,
                1,
                1,
                eps,
                stride,
                stride,
                stride,
                stride,
                stride,
                stride,
                null_mut(),
            )
        };
        let name = format!("layer_norm n={n} offset={offset} in_place={in_place}");
        assert_eq!(run(), 0, "Splash {name}");
        let got = dst.read();
        for (i, (&value, &want)) in got.iter().zip(&expected).enumerate() {
            let error = (f64::from(value) - want).abs();
            let bound = 1e-5 * want.abs().max(1.0);
            assert!(
                error <= bound,
                "{name}[{i}] got {} expected {want} error {error} bound {bound}\n{}",
                f64::from(value),
                makepad_ai_cuda::ptx_library::Library::new(&[(
                    "kernels/llm.splash",
                    include_str!("../../vulkan/kernels/llm.splash")
                )])
                .unwrap()
                .compile(if n % 4 == 0 { "layer_norm_v4" } else { "layer_norm" }, f.device.arch)
                .unwrap()
                .code
                .as_text()
                .unwrap()
            );
        }
    }
}

type Stream = makepad_ai_cuda::ptx_driver::CUstream;

fn timed_us(device: &PtxDevice, stream: Stream, launch: impl Fn()) -> f32 {
    let events: Vec<_> =
        (0..100).map(|_| (device.create_event().unwrap(), device.create_event().unwrap())).collect();
    for _ in 0..10 {
        launch();
    }
    for (start, end) in &events {
        device.record_event(start, stream).unwrap();
        launch();
        device.record_event(end, stream).unwrap();
    }
    let mut samples: Vec<_> =
        events.iter().map(|(start, end)| device.elapsed_ms(start, end).unwrap() * 1000.).collect();
    samples.sort_by(f32::total_cmp);
    (samples[49] + samples[50]) * 0.5
}

#[cfg(makepad_ai_cuda_kernels)]
struct BenchStream(Stream);

#[cfg(makepad_ai_cuda_kernels)]
impl Drop for BenchStream {
    fn drop(&mut self) {
        let _ = makepad_ai_cuda::driver::destroy_stream(self.0);
    }
}

fn benchmark(device: &PtxDevice, launch: &dyn Fn(Stream) -> i32) -> f32 {
    #[cfg(makepad_ai_cuda_kernels)]
    {
        // Capture the production launch: replaying a single GPU node keeps
        // host-side argument construction out of the time.
        use makepad_ai_cuda::driver as cuda;
        let stream = BenchStream(cuda::create_non_blocking_stream().unwrap());
        assert_eq!(launch(stream.0), 0);
        cuda::synchronize_stream(stream.0).unwrap();
        cuda::begin_stream_capture(stream.0, cuda::CUDA_STREAM_CAPTURE_MODE_THREAD_LOCAL).unwrap();
        assert_eq!(launch(stream.0), 0, "preloaded launch during CUDA Graph capture");
        let graph = cuda::end_stream_capture(stream.0).unwrap().instantiate().unwrap();
        timed_us(device, stream.0, || graph.launch(stream.0).unwrap())
    }
    #[cfg(not(makepad_ai_cuda_kernels))]
    {
        timed_us(device, null_mut(), || assert_eq!(launch(null_mut()), 0))
    }
}

fn gemm_1024(device: &PtxDevice, w: &Buffer, x: &Buffer, dst: &Buffer) -> (usize, f32) {
    use makepad_ai_cuda::ptx_library::Library;
    let mut gemm_lib =
        Library::new(&[("gemm.splash", include_str!("../../vulkan/kernels/gemm.splash"))]).unwrap();
    let name = "gemm_coop_16x16x16";
    let compiled = gemm_lib.compile_constants(name, device.arch, &[("half_x", 1)]).unwrap();
    let code = compiled.code.as_text().unwrap();
    let instructions =
        code.lines().map(str::trim).filter(|l| !l.starts_with('.') && l.ends_with(';')).count();
    let module = device.load_ptx(name, &compiled).unwrap_or_else(|e| panic!("{e}\n{code}"));
    let args = module
        .args()
        .buffer("w", w.address)
        .buffer("w4", w.address)
        .buffer("x", x.address)
        .buffer("x4", x.address)
        .buffer("xh", x.address)
        .buffer("xh2", x.address)
        .buffer("xh4", x.address)
        .buffer("dst", dst.address)
        .u32("m", 1024)
        .u32("n", 1024)
        .u32("k", 1024);
    let us =
        timed_us(device, null_mut(), || unsafe { module.launch(&args, [16, 16, 1], null_mut()).unwrap() });
    (instructions, us / 1000.)
}

#[test]
fn splash_ptx_preload_and_perf_report() {
    let f = Fixture::new();
    preload_llm_kernels(0).unwrap();
    let x = f.filled(1024 * 512 * 32, 0x3c);
    let dst = f.filled(x.count, 0);
    let weights = f.filled(14336 * 512, 0x3d);
    let q = f.filled(128 * 32 * 64, 0x3c);
    let k = f.filled(q.count, 0x3b);
    let gate = f.filled(q.count, 0);
    let beta = f.filled(32 * 64, 0x3d);
    let state = f.filled(128 * 128 * 32, 0x3c);
    let positions: Vec<_> = (0..4 * 512).map(|i| f32::from_bits(i % 512)).collect();
    let pos = f.upload(&positions);
    let causal: Vec<_> =
        (0..1024 * 512).map(|i| if i % 1024 <= 512 + i / 1024 { 0.0 } else { f32::NEG_INFINITY }).collect();
    let mask = f.upload(&causal);
    f.device.sync_stream(null_mut()).unwrap();
    let (a, b, d) = (x.ptr(), weights.ptr(), dst.ptr());
    let row = 4096 * 4;
    let plane = row * 512;
    eprintln!("workload                         Splash_us   kernel");
    const WG: &str = "workgroup_size";
    let measure = |label: &str, (kernel, consts): (&'static str, &'static [(&'static str, u32)]), launch: &dyn Fn(Stream) -> i32| {
        let splash = benchmark(&f.device, launch);
        eprintln!("{label:32} {splash:9.3}   {kernel} {consts:?}");
    };
    for rows in [512, 1] {
        let norm_v4 = ("norm_v4", &[(WG, 1024), ("l2_const", 0), ("simd32", 1)][..]);
        measure(if rows == 1 { "RMSNorm decode" } else { "RMSNorm prefill" }, norm_v4, &|s| unsafe {
            llm_ops::norm(
                0,
                a,
                d,
                4096,
                rows,
                1,
                1,
                1e-5,
                row,
                row * rows as usize,
                row * rows as usize,
                row,
                row * rows as usize,
                row * rows as usize,
                s,
            )
        });
    }
    measure("LayerNorm", ("layer_norm_v4", &[(WG, 1024), ("simd32", 1)]), &|s| unsafe {
        llm_ops::layer_norm(a, d, 4096, 512, 1, 1, 1e-5, row, plane, plane, row, plane, plane, s)
    });
    let rms_v4 = ("rms_norm_mul_4d_v4", &[(WG, 1024), ("has_add_const", 0), ("simd32", 1)][..]);
    measure("RMSNorm * Mul", rms_v4, &|s| unsafe {
        llm_ops::rms_norm_mul(
            a,
            b,
            null_mut(),
            d,
            4096,
            512,
            1,
            1,
            1e-5,
            row,
            plane,
            plane,
            row,
            plane,
            plane,
            row,
            row,
            row,
            4096,
            1,
            1,
            1,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            s,
        )
    });
    let softmax_v4 = ("softmax_mask_v4", &[(WG, 32), ("has_mask_const", 1), ("simd32", 1)][..]);
    measure("Causal softmax", softmax_v4, &|s| unsafe {
        llm_ops::softmax_mask(
            a,
            mask.ptr(),
            d,
            1024,
            512,
            32,
            1. / 8.,
            4096,
            4096 * 512,
            4096,
            4096,
            4096 * 512,
            s,
        )
    });
    for (label, sect) in [("RoPE NEOX", [64, 0, 0]), ("RoPE MROPE", [16, 24, 24])] {
        measure(label, ("rope_multi", &[]), &|s| unsafe {
            llm_ops::rope_multi(
                a,
                pos.ptr().cast(),
                d,
                128,
                32,
                512,
                1,
                0,
                128,
                sect[0],
                sect[1],
                sect[2],
                0,
                10000.,
                1.,
                0.,
                1.,
                0.,
                0.,
                4,
                512,
                row,
                plane,
                4,
                512,
                row,
                plane,
                s,
            )
        });
    }
    measure("SwiGLU", ("glu_v4", &[("op", 2)]), &|s| unsafe { llm_ops::glu(a, b, d, 14336 * 512, 2, s) });
    let add_v4 = ("binary_v4", &[("op", 0), (WG, 256), ("b_col_bc", 0)][..]);
    measure("Add row bias", add_v4, &|s| unsafe {
        llm_ops::binary(
            0, a, b, d, 4096, 512, 1, 1, 4096, 1, 1, 1, 4, row, plane, plane, 4, row, row, row, 4, row,
            plane, plane, s,
        )
    });
    measure("SSM conv + SiLU", ("ssm_conv_batched", &[("conv4", 1), ("silu", 1)]), &|s| unsafe {
        llm_ops::ssm_conv(a, b, d, 4, 4096, 512, 1, 1, 4, 515 * 4, 515 * row, 16, 4, row, plane, s)
    });
    for gate_g in [1, 128] {
        measure(
            if gate_g == 1 { "GDN scalar gate" } else { "GDN vector gate" },
            if gate_g == 1 {
                ("gated_delta_net_v4", &[("simd32", 1), ("gate_mode", 1)][..])
            } else {
                ("gated_delta_net_v4_vecg", &[("simd32", 1)][..])
            },
            &|s| unsafe {
                llm_ops::gated_delta_net(
                    q.ptr(),
                    k.ptr(),
                    a,
                    gate.ptr(),
                    beta.ptr(),
                    state.ptr(),
                    d,
                    128,
                    32,
                    64,
                    1,
                    gate_g,
                    32,
                    32,
                    128,
                    4096,
                    4096 * 64,
                    128,
                    4096,
                    4096 * 64,
                    128,
                    4096,
                    4096 * 64,
                    0,
                    null_mut(),
                    null_mut(),
                    null_mut(),
                    0,
                    s,
                )
            },
        );
    }

    let (instructions, ms) = gemm_1024(&f.device, &weights, &x, &dst);
    eprintln!("gemm_coop_16x16x16 1024^3: {instructions} PTX instructions, {ms:.6} ms");
}

fn check_gpu(name: &str, want: &[f64], tol: f64, run: impl Fn() -> Vec<f32>) {
    let out = run();
    assert_eq!(out.len(), want.len(), "{name}");
    for (i, (&v, &w)) in out.iter().zip(want).enumerate() {
        assert!((f64::from(v) - w).abs() <= tol * w.abs().max(1.0), "{name}[{i}] got {v}, expected {w}");
    }
}

fn values(n: usize) -> Vec<f32> {
    (0..n).map(|i| ((i * 13 + 5) % 31) as f32 / 16. - 0.875).collect()
}

fn activation(op: i32, x: f64) -> f64 {
    match op {
        0 => x.abs(),
        1 => {
            if x == 0. {
                0.
            } else {
                x.signum()
            }
        }
        2 => -x,
        3 => {
            if x > 0. {
                1.
            } else {
                0.
            }
        }
        4 => x.tanh(),
        5 => {
            if x > 0. {
                x
            } else {
                x.exp_m1()
            }
        }
        6 => x.max(0.),
        7 => 1. / (1. + (-x).exp()),
        8 => 0.5 * x * (1. + (0.7978845608028654 * (x + 0.044715 * x.powi(3))).tanh()),
        9 => x / (1. + (-1.702 * x).exp()),
        10 => x / (1. + (-x).exp()),
        11 => x * ((x + 3.) / 6.).clamp(0., 1.),
        12 => ((x + 3.) / 6.).clamp(0., 1.),
        13 => x.exp(),
        14 => x.exp_m1(),
        15 => x.exp().ln_1p(),
        16 => {
            let t = x / std::f64::consts::SQRT_2;
            let mut power = t;
            let mut sum = t;
            for k in 1..28 {
                power *= -t * t / f64::from(k);
                sum += power / f64::from(2 * k + 1);
            }
            0.5 * x * (1. + 2. * sum / std::f64::consts::PI.sqrt())
        }
        64 => x.sin(),
        65 => x.cos(),
        66 => x * x,
        67 => x.sqrt(),
        68 => x.ln(),
        _ => unreachable!(),
    }
}

#[test]
fn splash_ptx_unary_and_unary_mul_parity() {
    let f = Fixture::new();
    let g = values(69);
    let gate = f.upload(&g);
    // 73: the scalar kernel; 72 (16-byte aligned allocations): unary_v4.
    for (op, len) in (0..=16).chain(64..=68).flat_map(|op| [(op, 73), (op, 72)]) {
        let mut a = values(len);
        if op == 67 || op == 68 {
            for v in &mut a {
                *v = v.abs() + 0.125;
            }
        }
        let x = f.upload(&a);
        let expected: Vec<_> = a.iter().map(|&v| activation(op, f64::from(v))).collect();
        let dst = f.filled(a.len(), 0xff);
        let tol = if matches!(op, 0..=3 | 6 | 66) { 0. } else { 1e-5 };
        check_gpu(&format!("unary {op} n={len}"), &expected, tol, || {
            assert_eq!(unsafe { llm_ops::unary(x.ptr(), dst.ptr(), a.len(), op, null_mut()) }, 0);
            dst.read()
        });
        let (rows, n, ax, gx) = (4, 13usize, 18, 16);
        let expected: Vec<_> = (0..rows * n)
            .map(|i| activation(op, f64::from(a[(i / n) * ax + i % n])) * f64::from(g[(i / n) * gx + i % n]))
            .collect();
        let dst = f.filled(rows * n, 0xff);
        check_gpu(&format!("unary_mul {op} n={len}"), &expected, 1e-5, || {
            assert_eq!(
                unsafe {
                    llm_ops::unary_mul(
                        x.ptr(),
                        gate.ptr(),
                        dst.ptr(),
                        n * rows,
                        n as i32,
                        op,
                        ax,
                        gx,
                        null_mut(),
                    )
                },
                0
            );
            dst.read()
        });
    }
}

#[test]
fn splash_ptx_glu_parity() {
    let f = Fixture::new();
    // 73: the scalar glu; 72: glu_v4.
    for len in [73, 72] {
        let a = values(len);
        let b: Vec<_> = a.iter().rev().copied().collect();
        let (x, g, d) = (f.upload(&a), f.upload(&b), f.filled(a.len(), 0xff));
        for (glu, op) in [(0, 6), (1, 8), (2, 10), (4, 16), (5, 9)] {
            let want: Vec<_> =
                a.iter().zip(&b).map(|(&v, &w)| activation(op, v.into()) * f64::from(w)).collect();
            check_gpu(&format!("glu {glu} n={len}"), &want, 1e-5, || {
                assert_eq!(unsafe { llm_ops::glu(x.ptr(), g.ptr(), d.ptr(), a.len(), glu, null_mut()) }, 0);
                d.read()
            });
        }
    }
}

#[test]
fn splash_ptx_stream_is_capturing_without_current_context() {
    let _f = Fixture::new();
    // A thread that never made a context current: no CUDA_ERROR_INVALID_CONTEXT.
    let capturing = std::thread::spawn(|| makepad_ai_cuda::ptx_driver::stream_is_capturing(null_mut()))
        .join()
        .unwrap();
    assert_eq!(capturing, Ok(false));
}

#[test]
fn splash_ptx_ssm_conv_batched_parity() {
    let f = Fixture::new();
    // ggml's layout: src [d_conv - 1 + T, C, S] (tokens contiguous), dst [C, T, S]. d_conv 4 with
    // T >= 4 takes the 32x32 tile (C and T not multiples of 32); d_conv 3 the scalar kernel.
    for (dc, inner, t, seqs) in [(4usize, 40usize, 37usize, 2usize), (3, 40, 37, 1), (4, 33, 64, 1)] {
        let len = dc - 1 + t;
        let a = values(len * inner * seqs);
        let b = values(dc * inner);
        let (x, w, d) = (f.upload(&a), f.upload(&b), f.filled(inner * t * seqs, 0xff));
        for silu in [false, true] {
            let mut want = Vec::new();
            for s in 0..seqs {
                for j in 0..t {
                    for c in 0..inner {
                        let v: f64 = (0..dc)
                            .map(|k| f64::from(a[(s * inner + c) * len + j + k]) * f64::from(b[c * dc + k]))
                            .sum();
                        want.push(if silu { v / (1. + (-v).exp()) } else { v });
                    }
                }
            }
            check_gpu(&format!("ssm_conv d_conv={dc} C={inner} T={t} silu={silu}"), &want, 1e-5, || {
                assert_eq!(
                    unsafe {
                        llm_ops::ssm_conv(
                            x.ptr(),
                            w.ptr(),
                            d.ptr(),
                            dc as i32,
                            inner as i32,
                            t as i32,
                            seqs as i32,
                            i32::from(silu),
                            4,
                            len * 4,
                            len * inner * 4,
                            dc * 4,
                            4,
                            inner * 4,
                            inner * t * 4,
                            null_mut(),
                        )
                    },
                    0
                );
                d.read()
            });
        }
    }
}

#[test]
fn splash_ptx_norm_rms_and_l2_parity() {
    let f = Fixture::new();
    let eps = 1e-5f32;
    for n in [64, 128, 384, 4096] {
        let (s1, s2, s3) = (n + 3, 2 * n + 9, 4 * n + 22);
        let a = values(s3 * 2);
        for l2 in [0, 1] {
            let mut expected = Vec::new();
            for plane in 0..2 {
                for channel in 0..2 {
                    for row in 0..2 {
                        let base = plane * s3 + channel * s2 + row * s1;
                        let data = &a[base..base + n];
                        let sum = data.iter().map(|&v| f64::from(v).powi(2)).sum::<f64>();
                        let denom =
                            if l2 == 1 { sum.max(eps.into()) } else { sum / n as f64 + f64::from(eps) };
                        expected.extend(data.iter().map(|&v| f64::from(v) / denom.sqrt()));
                    }
                }
            }
            for alias in [true, false] {
                check_gpu(&format!("norm n={n} l2={l2} alias={alias}"), &expected, 1e-5, || {
                    let x = f.upload(&a);
                    let other = f.filled(8 * n, 0xff);
                    let (dst, d1, d2, d3) = if alias { (&x, s1, s2, s3) } else { (&other, n, 2 * n, 4 * n) };
                    assert_eq!(
                        unsafe {
                            llm_ops::norm(
                                l2,
                                x.ptr(),
                                dst.ptr(),
                                n as i32,
                                2,
                                2,
                                2,
                                eps,
                                s1 * 4,
                                s2 * 4,
                                s3 * 4,
                                d1 * 4,
                                d2 * 4,
                                d3 * 4,
                                null_mut(),
                            )
                        },
                        0
                    );
                    let data = dst.read();
                    let mut out = Vec::new();
                    for i3 in 0..2 {
                        for i2 in 0..2 {
                            for i1 in 0..2 {
                                let base = i3 * d3 + i2 * d2 + i1 * d1;
                                out.extend_from_slice(&data[base..base + n]);
                            }
                        }
                    }
                    out
                });
            }
        }
    }
}

#[test]
fn splash_ptx_rms_norm_mul_4d_parity() {
    let f = Fixture::new();
    let a = values(12 * 2 * 3 * 2);
    let m = values(3 * 2 * 2);
    let b = values(4 * 3);
    let (x, mul, add, dst) = (f.upload(&a), f.upload(&m), f.upload(&b), f.filled(a.len(), 0xff));
    let eps = 1e-5f32;
    for with_add in [false, true] {
        let mut want = Vec::new();
        for (r, row) in a.chunks(12).enumerate() {
            let rms = (row.iter().map(|&v| f64::from(v).powi(2)).sum::<f64>() / 12. + f64::from(eps)).sqrt();
            for (c, &v) in row.iter().enumerate() {
                let product = f64::from(v) / rms * f64::from(m[c % 3 + 3 * (r % 2) + 6 * (r / 6)]);
                want.push(product + if with_add { f64::from(b[c % 4 + 4 * (r / 2 % 3)]) } else { 0. });
            }
        }
        let flag = i32::from(with_add);
        check_gpu("rms_norm_mul_4d", &want, 1e-5, || {
            assert_eq!(
                unsafe {
                    llm_ops::rms_norm_mul(
                        x.ptr(),
                        mul.ptr(),
                        if with_add { add.ptr() } else { null_mut() },
                        dst.ptr(),
                        12,
                        2,
                        3,
                        2,
                        eps,
                        48,
                        96,
                        288,
                        48,
                        96,
                        288,
                        12,
                        24,
                        24,
                        3,
                        2,
                        1,
                        2,
                        16,
                        16,
                        48,
                        4 * flag,
                        flag,
                        3 * flag,
                        flag,
                        null_mut(),
                    )
                },
                0
            );
            dst.read()
        });
    }
}

#[test]
fn splash_ptx_softmax_mask_parity() {
    let f = Fixture::new();
    for n in [33usize, 256, 1024, 2048] {
        let rows = 4;
        let a = values(n * rows * 2);
        let mask: Vec<_> = (0..n * rows)
            .map(|i| if i / n < 3 && i % n <= (i / n + 1) * n / 4 { 0. } else { f32::NEG_INFINITY })
            .collect();
        let (x, m, d) = (f.upload(&a), f.upload(&mask), f.filled(a.len(), 0xff));
        for masked in [false, true] {
            let mut expected = Vec::new();
            for (row, data) in a.chunks(n).enumerate() {
                if masked && row % rows == 3 {
                    continue;
                }
                let exps: Vec<_> = data
                    .iter()
                    .enumerate()
                    .map(|(i, &v)| {
                        (f64::from(v) * 0.25 + if masked { f64::from(mask[row % rows * n + i]) } else { 0. })
                            .exp()
                    })
                    .collect();
                let total: f64 = exps.iter().sum();
                expected.extend(exps.iter().map(|v| v / total));
            }
            check_gpu("softmax_mask", &expected, 1e-5, || {
                assert_eq!(
                    unsafe {
                        llm_ops::softmax_mask(
                            x.ptr(),
                            if masked { m.ptr() } else { null_mut() },
                            d.ptr(),
                            n as i32,
                            4,
                            2,
                            0.25,
                            n * 4,
                            rows * n * 4,
                            n * 4,
                            n * 4,
                            rows * n * 4,
                            null_mut(),
                        )
                    },
                    0
                );
                let mut out = Vec::new();
                for (i, row) in d.read().chunks(n).enumerate() {
                    if masked && i % rows == 3 {
                        assert!(row.iter().all(|&x| x == 0.), "masked row {i} written");
                    } else {
                        out.extend_from_slice(row);
                    }
                }
                out
            });
        }
    }
}

#[test]
fn splash_ptx_binary_4d_parity() {
    let f = Fixture::new();
    for (n0, n1, n2, n3) in [(4usize, 4, 3, 2), (2, 65536, 1, 1)] {
        let (a0, a1, a2, a3) = (2, n0 * 2 + 1, (n0 * 2 + 1) * n1 + 2, ((n0 * 2 + 1) * n1 + 2) * n2 + 1);
        let a = values(a3 * n3);
        let b: Vec<_> = (0..16).map(|i| 0.5 + (i % 7) as f32 / 4.).collect();
        let (x, y, d) = (f.upload(&a), f.upload(&b), f.filled(n0 * n1 * n2 * n3, 0xff));
        for op in 0..4 {
            let mut expected = Vec::new();
            for t in 0..n3 {
                for z in 0..n2 {
                    for r in 0..n1 {
                        for c in 0..n0 {
                            let av = a[t * a3 + z * a2 + r * a1 + c * a0] as f64;
                            let bv = b[c % 2 + (r % 2) * 2 + (t % 2) * 8] as f64;
                            expected.push(match op {
                                0 => av + bv,
                                1 => av - bv,
                                2 => av * bv,
                                _ => av / bv,
                            });
                        }
                    }
                }
            }
            let invoke = || {
                assert_eq!(
                    unsafe {
                        llm_ops::binary(
                            op,
                            x.ptr(),
                            y.ptr(),
                            d.ptr(),
                            n0 as i32,
                            n1 as i32,
                            n2 as i32,
                            n3 as i32,
                            2,
                            2,
                            1,
                            2,
                            4 * a0,
                            4 * a1,
                            4 * a2,
                            4 * a3,
                            4,
                            8,
                            16,
                            32,
                            4,
                            4 * n0,
                            4 * n0 * n1,
                            4 * n0 * n1 * n2,
                            null_mut(),
                        )
                    },
                    0
                );
                d.read()
            };
            check_gpu("binary_4d", &expected, if op == 3 { 1e-6 } else { 0. }, invoke);
        }
    }
}

#[test]
fn splash_ptx_rope_multi_parity() {
    let f = Fixture::new();
    let (n, d, h, tokens) = (132usize, 128usize, 2usize, 3usize);
    let pitch = n + 4;
    let a = values(pitch * h * tokens);
    let positions: Vec<_> = (0..4 * tokens).map(|p| f32::from_bits((p + 1) as u32)).collect();
    let pos = f.upload(&positions);
    for (sections, interleave, yarn) in [
        ([64, 0, 0, 0], false, false),
        ([16, 24, 24, 0], false, false),
        ([16, 24, 24, 0], true, false),
        ([16, 24, 24, 0], true, true),
    ] {
        let scale = if yarn { 0.5 } else { 1.0 };
        let mut want = Vec::new();
        for row in 0..h * tokens {
            let mut out: Vec<_> = a[row * pitch..row * pitch + n].iter().map(|&v| f64::from(v)).collect();
            for c in 0..d / 2 {
                let stream = if interleave {
                    let s = c % 3;
                    if c < (3 * sections[s]) as usize {
                        s
                    } else {
                        3
                    }
                } else {
                    let mut end = 0;
                    sections
                        .iter()
                        .position(|&n| {
                            end += n;
                            (c as i32) < end
                        })
                        .unwrap()
                };
                let th = (row / h + stream * tokens + 1) as f64 * 10000f64.powf(-2. * c as f64 / d as f64);
                let ramp = if yarn { 1. - ((c as f64 - 8.) / 32.).clamp(0., 1.) } else { 0. };
                let (s, co) = (th * (scale * (1. - ramp) + ramp)).sin_cos();
                let gain = if yarn { 1. + 0.1 * (1. / scale).ln() } else { 1. };
                let (x, y) = (out[c], out[c + d / 2]);
                out[c] = (x * co - y * s) * gain;
                out[c + d / 2] = (x * s + y * co) * gain;
            }
            want.extend(out);
        }
        for alias in [false, true] {
            check_gpu("rope_multi", &want, 1e-5, || {
                let x = f.upload(&a);
                let separate = f.filled(a.len(), 0xff);
                let out = if alias { &x } else { &separate };
                let (rs, ts, ss) = (pitch * 4, pitch * h * 4, pitch * h * tokens * 4);
                assert_eq!(
                    unsafe {
                        llm_ops::rope_multi(
                            x.ptr(),
                            pos.ptr().cast(),
                            out.ptr(),
                            n as i32,
                            h as i32,
                            tokens as i32,
                            1,
                            i32::from(interleave),
                            d as i32,
                            sections[0],
                            sections[1],
                            sections[2],
                            sections[3],
                            10000.,
                            scale as f32,
                            if yarn { 1. } else { 0. },
                            1.,
                            8.,
                            40.,
                            4,
                            rs,
                            ts,
                            ss,
                            4,
                            rs,
                            ts,
                            ss,
                            null_mut(),
                        )
                    },
                    0
                );
                out.read().chunks(pitch).flat_map(|row| row[..n].iter().copied()).collect()
            });
        }
    }
}

#[test]
fn splash_ptx_ssm_conv_parity() {
    let f = Fixture::new();
    let (dc, inner, t, seqs) = (4usize, 7usize, 5usize, 2usize);
    let (st, ss, ws, dt, ds) = (inner + 3, (inner + 3) * (t + dc), dc + 2, inner + 2, (inner + 2) * (t + 1));
    let a = values(seqs * ss);
    let b = values(inner * ws);
    let (x, w, d) = (f.upload(&a), f.upload(&b), f.filled(seqs * ds, 0xff));
    for silu in [false, true] {
        let mut want = Vec::new();
        for s in 0..seqs {
            for j in 0..t {
                for c in 0..inner {
                    let v: f64 = (0..dc)
                        .map(|k| f64::from(a[s * ss + (j + k) * st + c]) * f64::from(b[c * ws + k]))
                        .sum();
                    want.push(if silu { v / (1. + (-v).exp()) } else { v });
                }
            }
        }
        let unpack = |data: Vec<f32>| {
            let mut out = Vec::new();
            for s in 0..seqs {
                for j in 0..t {
                    let base = s * ds + j * dt;
                    out.extend_from_slice(&data[base..base + inner]);
                }
            }
            out
        };
        check_gpu("ssm_conv", &want, 1e-5, || {
            assert_eq!(
                unsafe {
                    llm_ops::ssm_conv(
                        x.ptr(),
                        w.ptr(),
                        d.ptr(),
                        dc as i32,
                        inner as i32,
                        t as i32,
                        seqs as i32,
                        i32::from(silu),
                        st * 4,
                        4,
                        ss * 4,
                        ws * 4,
                        4,
                        dt * 4,
                        ds * 4,
                        null_mut(),
                    )
                },
                0
            );
            unpack(d.read())
        });
        check_gpu("legacy ssm launch", &want, 1e-5, || {
            assert_eq!(
                makepad_ai_cuda::splash_llm::ssm_conv_legacy(
                    x.ptr().cast(),
                    w.ptr().cast(),
                    d.ptr().cast(),
                    dc as u32,
                    inner as u32,
                    t as u32,
                    seqs as u32,
                    st as u32,
                    ss as u32,
                    ws as u32,
                    dt as u32,
                    ds as u32,
                    u32::from(silu),
                    null_mut()
                ),
                0
            );
            unpack(d.read())
        });
        #[cfg(makepad_ai_cuda_kernels)]
        {
            let rt = makepad_ai_cuda::CudaRuntime::load().unwrap();
            let load = |v: &[f32]| {
                rt.load_bytes(&v.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<_>>()).unwrap()
            };
            let (src, weights, dst) = (load(&a), load(&b), rt.alloc_f32(seqs * ds).unwrap());
            check_gpu("CudaRuntime::ssm_conv_f32", &want, 1e-5, || {
                rt.ssm_conv_f32(&src, &weights, &dst, dc, inner, t, seqs, st, ss, ws, dt, ds, silu).unwrap();
                unpack(rt.read_f32s(&dst, seqs * ds).unwrap())
            });
        }
    }
}

#[test]
fn splash_ptx_gated_delta_net_parity() {
    let f = Fixture::new();
    for (sv, tokens) in [(64usize, 1usize), (128, 64)] {
        for gate_g in [1, sv] {
            let (h, qh) = (4, 2);
            let qvals: Vec<_> = values(sv * qh * tokens).iter().map(|x| x * 0.125).collect();
            let kvals: Vec<_> = qvals.iter().rev().map(|x| x * 0.5).collect();
            let vvals = values(sv * h * tokens);
            let gvals: Vec<_> = values(gate_g * h * tokens).iter().map(|v| -0.5 - v.abs()).collect();
            let bvals: Vec<_> = values(h * tokens).iter().map(|v| 0.25 + v * 0.125).collect();
            let initial: Vec<_> = values(sv * sv * h).iter().map(|v| v * 0.125).collect();
            let (q, k, v, g, b, s) = (
                f.upload(&qvals),
                f.upload(&kvals),
                f.upload(&vvals),
                f.upload(&gvals),
                f.upload(&bvals),
                f.upload(&initial),
            );
            for checkpoints in [false, true] {
                let count = sv * h * tokens + (if checkpoints { tokens } else { 1 }) * initial.len();
                let out = f.filled(count, 0xff);
                let mut want = vec![0.; sv * h * tokens];
                let mut state: Vec<_> = initial.iter().map(|&v| f64::from(v)).collect();
                for t in 0..tokens {
                    for head in 0..h {
                        let base = (t * qh + head % qh) * sv;
                        let block = t * h + head;
                        for c in 0..sv {
                            let at = (head * sv + c) * sv;
                            let col = &mut state[at..at + sv];
                            let mut dot = 0.;
                            for (r, entry) in col.iter_mut().enumerate() {
                                *entry *= f64::from(gvals[block * gate_g + r % gate_g]).exp();
                                dot += *entry * f64::from(kvals[base + r]);
                            }
                            let delta = (f64::from(vvals[block * sv + c]) - dot) * f64::from(bvals[block]);
                            let mut y = 0.;
                            for (r, entry) in col.iter_mut().enumerate() {
                                *entry += f64::from(kvals[base + r]) * delta;
                                y += *entry * f64::from(qvals[base + r]);
                            }
                            want[block * sv + c] = y / (sv as f64).sqrt();
                        }
                    }
                    if checkpoints {
                        want.extend_from_slice(&state);
                    }
                }
                if !checkpoints {
                    want.extend(state);
                }
                check_gpu("gated_delta_net", &want, 2e-4, || {
                    assert_eq!(
                        unsafe {
                            llm_ops::gated_delta_net(
                                q.ptr(),
                                k.ptr(),
                                v.ptr(),
                                g.ptr(),
                                b.ptr(),
                                s.ptr(),
                                out.ptr(),
                                sv as i32,
                                h as i32,
                                tokens as i32,
                                1,
                                gate_g as i32,
                                qh as i32,
                                qh as i32,
                                sv,
                                sv * qh,
                                sv * qh * tokens,
                                sv,
                                sv * qh,
                                sv * qh * tokens,
                                sv,
                                sv * h,
                                sv * h * tokens,
                                i32::from(checkpoints),
                                null_mut(),
                                null_mut(),
                                null_mut(),
                                0,
                                null_mut(),
                            )
                        },
                        0
                    );
                    out.read()
                });
            }
        }
    }
    let (sv, h, t, seqs) = (5usize, 4usize, 3usize, 4usize);
    let qh = 2;
    let rq3 = 2;
    let qv = values(sv * qh * t * seqs / rq3);
    let kv: Vec<_> = qv.iter().rev().map(|v| v * 0.125).collect();
    let vv = values(sv * h * t * seqs);
    let sb1 = 2;
    let sb2 = h * sb1 + 1;
    let sb3 = t * sb2 + 1;
    let bv: Vec<_> = values(seqs * sb3).iter().map(|v| 0.25 + 0.125 * v).collect();
    let gv: Vec<_> = values(seqs * sb3 * sv).iter().map(|v| -1. + v * 0.125).collect();
    let initial = values(seqs * h * sv * sv);
    let mut state: Vec<_> = initial.iter().map(|&x| x as f64).collect();
    let mut want = vec![0.; vv.len()];
    for seq in 0..seqs {
        for token in 0..t {
            for head in 0..h {
                let qo = ((seq / rq3 * t + token) * qh + head / (h / qh)) * sv;
                let vo = ((seq * t + token) * h + head) * sv;
                let bo = seq * sb3 + token * sb2 + head * sb1;
                for c in 0..sv {
                    let at = ((seq * h + head) * sv + c) * sv;
                    let col = &mut state[at..at + sv];
                    let mut dot = 0.;
                    for (r, v) in col.iter_mut().enumerate() {
                        *v *= f64::from(gv[bo * sv + r]).exp();
                        dot += *v * f64::from(kv[qo + r]);
                    }
                    let delta = (f64::from(vv[vo + c]) - dot) * f64::from(bv[bo]);
                    let mut y = 0.;
                    for (r, v) in col.iter_mut().enumerate() {
                        *v += f64::from(kv[qo + r]) * delta;
                        y += *v * f64::from(qv[qo + r]);
                    }
                    want[vo + c] = y / (sv as f64).sqrt();
                }
            }
        }
    }
    want.extend(state);
    let (q, k, v, g, b, s) =
        (f.upload(&qv), f.upload(&kv), f.upload(&vv), f.upload(&gv), f.upload(&bv), f.upload(&initial));
    let d = f.filled(want.len(), 0xff);
    check_gpu("gdn_legacy grouped heads and sequences", &want, 2e-4, || {
        assert_eq!(
            makepad_ai_cuda::splash_llm::gated_delta_net_legacy(
                q.ptr().cast(),
                k.ptr().cast(),
                v.ptr().cast(),
                g.ptr().cast(),
                b.ptr().cast(),
                s.ptr().cast(),
                d.ptr().cast(),
                sv as u32,
                h as u32,
                t as u32,
                seqs as u32,
                sv as u32,
                (sv * qh) as u32,
                (sv * qh * t) as u32,
                sv as u32,
                (sv * h) as u32,
                (sv * h * t) as u32,
                sb1 as u32,
                sb2 as u32,
                sb3 as u32,
                qh as u32,
                rq3 as u32,
                1,
                null_mut()
            ),
            0
        );
        d.read()
    });
    #[cfg(makepad_ai_cuda_kernels)]
    {
        let rt = makepad_ai_cuda::CudaRuntime::load().unwrap();
        let load =
            |v: &[f32]| rt.load_bytes(&v.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<_>>()).unwrap();
        let (q, k, v, g, b, s) = (load(&qv), load(&kv), load(&vv), load(&gv), load(&bv), load(&initial));
        for alias in [false, true] {
            check_gpu("CudaRuntime GDN bridge", &want, 2e-4, || {
                let dst = if alias {
                    let mut data = vec![0.; vv.len()];
                    data.extend_from_slice(&initial);
                    load(&data)
                } else {
                    rt.alloc_f32(want.len()).unwrap()
                };
                if alias {
                    rt.gated_delta_net_f32_state_offset(
                        &q,
                        &k,
                        &v,
                        &g,
                        &b,
                        &dst,
                        vv.len(),
                        sv,
                        h,
                        t,
                        seqs,
                        sv,
                        sv * qh,
                        sv * qh * t,
                        sv,
                        sv * h,
                        sv * h * t,
                        sb1,
                        sb2,
                        sb3,
                        qh,
                        rq3,
                        true,
                    )
                    .unwrap();
                } else {
                    rt.gated_delta_net_f32(
                        &q,
                        &k,
                        &v,
                        &g,
                        &b,
                        &s,
                        &dst,
                        sv,
                        h,
                        t,
                        seqs,
                        sv,
                        sv * qh,
                        sv * qh * t,
                        sv,
                        sv * h,
                        sv * h * t,
                        sb1,
                        sb2,
                        sb3,
                        qh,
                        rq3,
                        true,
                    )
                    .unwrap();
                }
                rt.read_f32s(&dst, want.len()).unwrap()
            });
        }
    }
}
