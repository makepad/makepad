//! F16 inputs against a dense F32 reference. MAKEPAD_BENCH_FP8_FA2=1 also
//! times complete attention calls, including the FP8 packing launches.
//! MAKEPAD_CHECK_FP8_FA2=1 checks every row even for long contexts.
#![cfg(any(target_os = "linux", target_os = "windows"))]

use makepad_ai_cuda::ptx_driver::{CUdeviceptr, PtxDevice};
use makepad_ai_cuda::splash_diff_mma as mma;
use makepad_script::makepad_math::f32_to_f16_bits;
use std::ptr::null_mut;

struct Buffer<'a>(&'a PtxDevice, CUdeviceptr);

impl<'a> Buffer<'a> {
    fn new(device: &'a PtxDevice, bytes: usize) -> Self {
        Self(device, device.alloc(bytes).unwrap())
    }

    fn upload(device: &'a PtxDevice, data: Vec<u8>) -> Self {
        let b = Self::new(device, data.len());
        device.upload(b.1, &data, null_mut()).unwrap();
        b
    }

    fn ptr<T>(&self) -> *mut T {
        self.1 as usize as *mut T
    }
}

impl Drop for Buffer<'_> {
    fn drop(&mut self) {
        if let Err(e) = self.0.free(self.1) {
            if !std::thread::panicking() { panic!("{e}"); }
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Shape {
    d: usize,
    nq: usize,
    n: usize,
    h: usize,
    hkv: usize,
    causal: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Case { Dense, Masked, Outliers, Tiny, Bench }

// Different ranges per token and head, all exactly representable in F16.
fn values(rows: usize, heads: usize, d: usize, mut seed: u32) -> Vec<f32> {
    (0..rows * heads * d).map(|i| {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        let gain = 1 + (i / d + i / (d * heads)) % 4;
        ((seed % 129) as f32 - 64.0) * gain as f32 / 256.0
    }).collect()
}

fn benchmark(device: &PtxDevice, s: Shape, f16: &dyn Fn() -> i32, fp8: &dyn Fn() -> i32) {
    let start = device.create_event().unwrap();
    let end = device.create_event().unwrap();
    let batch = |call: &dyn Fn() -> i32| {
        for _ in 0..10 { assert_eq!(call(), 0); }
    };
    batch(f16);
    batch(fp8);
    let mut samples = [[0.0f32; 9]; 2];
    for i in 0..9 {
        for j in [i % 2, 1 - i % 2] {
            device.record_event(&start, null_mut()).unwrap();
            batch(if j == 0 { f16 } else { fp8 });
            device.record_event(&end, null_mut()).unwrap();
            samples[j][i] = device.elapsed_ms(&start, &end).unwrap() * 1000.0 / 10.0;
        }
    }
    let [a, b] = samples.map(|mut times| {
        times.sort_by(f32::total_cmp);
        times[4]
    });
    assert!(a > 0.0 && b > 0.0 && a.is_finite() && b.is_finite());
    eprintln!("FA2 {:?} N={} D={} H={} F16={a:.3} us FP8={b:.3} us speedup={:.4}x",
        device.arch, s.n, s.d, s.h, a / b);
}

fn check(device: &PtxDevice, s: Shape, case: Case) {
    let Shape { d, nq, n, h, hkv, causal } = s;
    let scale = 1.0 / (d as f32).sqrt();
    let mut q = values(nq, h, d, 0x841);
    let mut k = values(n, hkv, d, 0x326);
    let mut v = values(n, hkv, d, 0x8c4);
    if case == Case::Tiny {
        // A zero V head has a nominal scale of one, much larger than
        // the scale of the live head. Every query should get half of V1.
        q.fill(0.0);
        k.fill(0.0);
        v[..d].fill(-0.0);
        v[d..].fill(1.0 / 16384.0);
    } else if case == Case::Outliers {
        // Alternately select the first and last key with scores far beyond
        // exp's range. A new maximum in the tail must discard the prefix.
        q.fill(0.0);
        k.fill(0.0);
        v.fill(0.0);
        for t in 0..nq { q[t * d] = if t % 2 == 0 { 1024.0 } else { -1024.0 }; }
        k[0] = -1024.0;
        k[(n - 1) * d] = 1024.0;
        v[0] = -896.0;
        v[n * d - 1] = 1792.0;
    } else if case != Case::Bench {
        q[..d].fill(0.0);
        k[..d].fill(0.0);
        if n > 1 { v[hkv * d..hkv * d + d].fill(0.0); }
    }
    let mask = (case == Case::Masked).then(|| (0..nq * n).map(|i| {
        let (t, j) = (i / n, i % n);
        if t == 0 || (t % 31 == 1 && j < 64) || (t * 3 + j) % 7 == 0 {
            f32::NEG_INFINITY
        } else {
            (j % 11) as f32 * 0.125 - 0.625
        }
    }).collect::<Vec<_>>());
    let halves = |x: &[f32]| Buffer::upload(device, x.iter().flat_map(|&f| f32_to_f16_bits(f).to_le_bytes()).collect());
    let (qb, kb, vb) = (halves(&q), halves(&k), halves(&v));
    let mb = mask.as_ref().map(|x| Buffer::upload(device, x.iter().flat_map(|f| f.to_le_bytes()).collect()));
    let bytes = mma::fa2_fp8_workspace_bytes(n as u32, hkv as u32, d as u32).unwrap();
    let workspace = Buffer::new(device, bytes);
    let out_bytes = (q.len() + d) * 4;
    let out = Buffer::new(device, out_bytes);
    device.memset_u8(out.1, 0xff, out_bytes, null_mut()).unwrap();
    let mask_ptr = mb.as_ref().map_or(std::ptr::null(), |b| b.ptr::<f32>().cast_const());
    // SAFETY: all buffers cover the contiguous shape and stay live through
    // the synchronous readback or the final event on the same stream.
    let launch = |stream, size| unsafe {
        mma::flash_attention2_fp8_f32(qb.ptr(), kb.ptr(), vb.ptr(), mask_ptr,
            out.ptr(), workspace.ptr(), size, nq as u32, n as u32, h as u32, hkv as u32, d as u32, scale, causal, stream)
    };
    let fp8 = || launch(null_mut(), bytes);
    if case == Case::Bench {
        let (n, h, hidden) = (n as u32, h as u32, (h * d) as u32);
        // SAFETY: dense self-attention uses the same allocations and stream.
        let f16 = || unsafe {
            if d == 64 {
                mma::flash_attention2_d64_f32(qb.ptr(), kb.ptr(), vb.ptr(), out.ptr(), n, n, h, hidden, scale, null_mut())
            } else {
                mma::flash_attention2_f32(qb.ptr(), kb.ptr(), vb.ptr(), out.ptr(), n, h, hidden, scale, null_mut())
            }
        };
        benchmark(device, s, &f16, &fp8);
        return;
    }
    assert_eq!(launch(null_mut(), bytes - 1), 1);
    assert_eq!(fp8(), 0, "{case:?} {s:?}");
    let mut data = vec![0; out_bytes];
    device.download(&mut data, out.1, null_mut()).unwrap();
    #[cfg(makepad_ai_cuda_kernels)]
    if case == Case::Masked && causal {
        use makepad_ai_cuda::driver as cuda;
        let stream = cuda::create_non_blocking_stream().unwrap();
        cuda::begin_stream_capture(stream, cuda::CUDA_STREAM_CAPTURE_MODE_THREAD_LOCAL).unwrap();
        assert_eq!(launch(stream, bytes), 0);
        let exec = cuda::end_stream_capture(stream).unwrap().instantiate().unwrap();
        device.memset_u8(workspace.1, 0xff, bytes, stream).unwrap();
        device.memset_u8(out.1, 0xff, out_bytes, stream).unwrap();
        exec.launch(stream).unwrap();
        let mut replay = vec![0; out_bytes];
        device.download(&mut replay, out.1, stream).unwrap();
        assert_eq!(replay, data);
        drop(exec);
        cuda::destroy_stream(stream).unwrap();
    }
    assert!(data[q.len() * 4..].iter().all(|&x| x == 0xff), "overrun {s:?}");
    let got: Vec<_> = data[..q.len() * 4].chunks_exact(4).map(|x| f32::from_le_bytes(x.try_into().unwrap())).collect();
    assert!(got.iter().all(|x| x.is_finite()), "nonfinite or unwritten {case:?} {s:?}");

    let mut peak = 0.0f32;
    let mut err = 0.0f64;
    let mut energy = 0.0f64;
    let full = nq <= 256 || std::env::var("MAKEPAD_CHECK_FP8_FA2").as_deref() == Ok("1");
    for t in 0..nq {
        // Full reference on short cases. Sample both sides of tile boundaries
        // and the end of long contexts to bound the CPU work.
        if !full && ![0, 1, 15, 16, 63, 64, 127, 128, nq / 2, nq - 1].contains(&t) { continue; }
        for head in 0..h {
            let at = (t * h + head) * d;
            let kv = |j| (j * hkv + head / (h / hkv)) * d;
            let mut scores = vec![f32::NEG_INFINITY; n];
            for j in 0..if causal { (t + 1).min(n) } else { n } {
                let bias = mask.as_ref().map_or(0.0, |m| m[t * n + j]);
                let key = &k[kv(j)..kv(j) + d];
                scores[j] = q[at..at + d].iter().zip(key).map(|(x, y)| x * y).sum::<f32>() * scale + bias;
            }
            let max = scores.iter().copied().fold(f32::NEG_INFINITY, f32::max);
            if max == f32::NEG_INFINITY {
                assert!(got[at..at + d].iter().all(|&x| x == 0.0), "masked row {t} head {head} {s:?}");
                continue;
            }
            let mut sum = 0.0;
            let mut acc = vec![0.0f32; d];
            for (j, score) in scores.iter().enumerate() {
                let p = (score - max).exp();
                sum += p;
                for (a, x) in acc.iter_mut().zip(&v[kv(j)..kv(j) + d]) { *a += p * x; }
            }
            for (x, a) in got[at..at + d].iter().zip(acc) {
                let want = a / sum;
                let delta = (x - want).abs();
                peak = peak.max(delta);
                err += f64::from(delta).powi(2);
                energy += f64::from(want).powi(2);
            }
        }
    }
    let rel = (err / energy).sqrt();
    eprintln!("FA2 {case:?} {s:?} full={full} max_abs={peak:.7} rel_l2={rel:.7}");
    assert!(peak <= 0.1 && rel <= 0.1, "{case:?} {s:?} max_abs={peak} rel_l2={rel}");
}

#[test]
fn fp8_fa2_parity_and_benchmark() {
    let device = PtxDevice::primary(0).unwrap();
    if !device.arch.supports_fp8_mma() { return; }
    device.make_current().unwrap();
    mma::preload_fp8_fa2(0).unwrap();
    for d in [64, 128] {
        for n in [1, 17, 64, 128, 512, 1024, 4096] {
            let s = Shape { d, nq: n, n, h: 2, hkv: 2, causal: false };
            check(&device, s, Case::Dense);
            check(&device, Shape { h: 4, causal: true, ..s }, Case::Dense);
        }
        for causal in [false, true] {
            check(&device, Shape { d, nq: 133, n: 71, h: 4, hkv: 2, causal }, Case::Masked);
        }
        check(&device, Shape { d, nq: 17, n: 65, h: 1, hkv: 1, causal: false }, Case::Outliers);
        check(&device, Shape { d, nq: 1, n: 2, h: 1, hkv: 1, causal: false }, Case::Tiny);
    }
    if std::env::var("MAKEPAD_BENCH_FP8_FA2").as_deref() == Ok("1") {
        for d in [64, 128] {
            for n in [1024, 4096, 8192] {
                check(&device, Shape { d, nq: n, n, h: 8, hkv: 8, causal: false }, Case::Bench);
            }
        }
    }
}
