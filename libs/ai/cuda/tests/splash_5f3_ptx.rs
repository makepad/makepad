//! The Splash tensor-core attention, grouped-query decode and 3x3 convolution
//! kernels (`splash_diff_mma`): PTX emission on every host, and on a CUDA GPU
//! parity against an f64 reference, and CUDA graph capture.
use makepad_ai_cuda::ptx_library::Library;
use makepad_ai_cuda::splash_diff_mma::DIFF_MMA_SOURCES;
use makepad_script::shader_ir_compute::PtxArch;

/// Every kernel compiles for Sm89 and Sm120 with no local-memory spills or
/// f64, the tensor-core kernels on ldmatrix + mma.sync + cp.async with the
/// planned shared memory, and the GQA kernels without `activemask` (their
/// warp-level loops are warp-uniform).
#[test]
fn emission_5f3_all_kernels() {
    let mut lib = Library::new(DIFF_MMA_SOURCES).unwrap();
    let names = lib.names();
    assert_eq!(names.len(), 21, "{names:?}");
    let mut failures = Vec::new();
    for name in &names {
        for arch in [PtxArch::Sm89, PtxArch::Sm120] {
            let kernel = match lib.compile(name, arch) {
                Ok(kernel) => kernel,
                Err(error) => {
                    failures.push(format!("{name} {arch:?}: {error}"));
                    continue;
                }
            };
            let text = kernel.code.as_text().unwrap();
            let smem = kernel.layout.dynamic_shared_bytes;
            let mut fail = |what: &str| failures.push(format!("{name} {arch:?}: {what}"));
            if text.contains(".local") {
                fail("local memory");
            }
            if text.contains(".f64") {
                fail("f64 arithmetic");
            }
            let mma = name.starts_with("fa2") || name.starts_with("sdpa") || name.starts_with("conv");
            if mma && !["mma.sync.aligned.m16n8k16", "ldmatrix.sync.aligned", "cp.async"].iter().all(|op| text.contains(op)) {
                fail("missing mma / ldmatrix / cp.async");
            }
            if name.starts_with("gqa") && text.contains("activemask") {
                fail("activemask in a warp-uniform kernel");
            }
            let want = match name.as_str() {
                n if n.starts_with("fa2_d128") => 69_632,
                "sdpa_d64v128_f16" => 53_248,
                "conv3x3_mma_s2_b64" => 73_216,
                _ => 0,
            };
            if smem != want {
                fail(&format!("dynamic shared memory {smem}, planned {want}"));
            }
        }
    }
    // The u64-indexed conv variant (inputs past u32::MAX elements), which no
    // GPU test can reach.
    for name in names.iter().filter(|n| n.starts_with("conv")) {
        for is_f16 in [0, 1] {
            match lib.compile_constants(name, PtxArch::Sm120, &[("wide_x", 1), ("is_f16", is_f16)]) {
                Ok(kernel) if kernel.code.as_text().unwrap().contains(".local") => failures.push(format!("{name} wide_x: local memory")),
                Ok(_) => {}
                Err(error) => failures.push(format!("{name} wide_x: {error}")),
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
mod gpu {
    use makepad_ai_cuda::ptx_driver::{CUdeviceptr, PtxDevice};
    use makepad_ai_cuda::splash_diff_mma as mma;
    use std::ptr::null_mut;
    use std::sync::{Arc, Mutex, MutexGuard};

    /// One test at a time on the shared primary context.
    static SERIAL: Mutex<()> = Mutex::new(());

    struct Fixture {
        device: Arc<PtxDevice>,
        _serial: MutexGuard<'static, ()>,
    }

    struct Buffer {
        device: Arc<PtxDevice>,
        address: CUdeviceptr,
        bytes: usize,
    }

    impl Fixture {
        fn new() -> Self {
            let guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
            let device = PtxDevice::primary(0).expect("CUDA PTX driver");
            device.make_current().unwrap();
            Self { device, _serial: guard }
        }
        fn raw(&self, data: &[u8]) -> Buffer {
            let address = self.device.alloc(data.len().max(4)).unwrap();
            self.device.upload(address, data, null_mut()).unwrap();
            Buffer { device: self.device.clone(), address, bytes: data.len() }
        }
        fn halves(&self, data: &[u16]) -> Buffer {
            self.raw(&data.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<_>>())
        }
        fn floats(&self, data: &[f32]) -> Buffer {
            self.raw(&data.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<_>>())
        }
        /// `count` f32 (2 * count f16) of NaN in either reading, so an
        /// unwritten output shows.
        fn out(&self, count: usize) -> Buffer {
            self.floats(&vec![f32::from_bits(0x7fff_7fff); count])
        }
        fn sync(&self) {
            self.device.sync_stream(null_mut()).unwrap();
        }
    }

    impl Buffer {
        fn p<T>(&self) -> *mut T {
            self.address as usize as *mut T
        }
        fn bytes(&self) -> Vec<u8> {
            let mut bytes = vec![0; self.bytes];
            self.device.download(&mut bytes, self.address, null_mut()).unwrap();
            bytes
        }
        fn f32s(&self) -> Vec<f32> {
            self.bytes().chunks_exact(4).map(|p| f32::from_le_bytes(p.try_into().unwrap())).collect()
        }
        fn halves(&self) -> Vec<f32> {
            self.bytes().chunks_exact(2).map(|p| f16_value(u16::from_le_bytes(p.try_into().unwrap()))).collect()
        }
    }

    impl Drop for Buffer {
        fn drop(&mut self) {
            self.device.free(self.address).unwrap();
        }
    }

    /// Deterministic values k / 64, |k| <= 64: exact in f16 and in bf16.
    fn values(count: usize, seed: u32) -> Vec<f32> {
        let mut s = seed.wrapping_mul(2654435761).wrapping_add(12345);
        (0..count)
            .map(|_| {
                s ^= s << 13;
                s ^= s >> 17;
                s ^= s << 5;
                ((s % 129) as i32 - 64) as f32 / 64.0
            })
            .collect()
    }

    /// f16 bits of an exactly representable normal (or zero) value.
    fn f16_bits(x: f32) -> u16 {
        if x == 0.0 {
            return 0;
        }
        let sign = if x < 0.0 { 0x8000 } else { 0 };
        let a = x.abs();
        let e = a.log2().floor() as i32;
        let mantissa = ((a / 2f32.powi(e) - 1.0) * 1024.0).round() as u16;
        sign | (((e + 15) as u16) << 10) | mantissa
    }

    fn f16_value(bits: u16) -> f32 {
        let sign = if bits & 0x8000 != 0 { -1.0 } else { 1.0 };
        let e = ((bits >> 10) & 31) as i32;
        let m = (bits & 1023) as f32;
        sign * match e {
            0 => m * 2f32.powi(-24),
            31 => f32::NAN,
            _ => (1.0 + m / 1024.0) * 2f32.powi(e - 15),
        }
    }

    fn bf16_bits(x: f32) -> u16 {
        (x.to_bits() >> 16) as u16
    }

    struct Shape {
        batch: usize,
        heads: usize,
        kv_heads: usize,
        q_len: usize,
        kv_len: usize,
        d: usize,
        dv: usize,
        scale: f32,
    }

    type At<'a> = &'a dyn Fn(usize, usize, usize, usize) -> f32;

    /// Reference attention in f64, out [batch][head][row][0..dv];
    /// `live(row, key)` masks. Element readers take (batch, head, row, col).
    fn reference(s: &Shape, q: At, k: At, v: At, live: &dyn Fn(usize, usize) -> bool) -> Vec<f64> {
        let mut out = vec![0.0; s.batch * s.heads * s.q_len * s.dv];
        let group = s.heads / s.kv_heads;
        for b in 0..s.batch {
            for h in 0..s.heads {
                let kh = h / group;
                for r in 0..s.q_len {
                    let scores: Vec<Option<f64>> = (0..s.kv_len)
                        .map(|key| live(r, key).then(|| (0..s.d).map(|i| q(b, h, r, i) as f64 * k(b, kh, key, i) as f64).sum::<f64>() * s.scale as f64))
                        .collect();
                    let max = scores.iter().flatten().fold(f64::NEG_INFINITY, |a, &b| a.max(b));
                    let weights: Vec<f64> = scores.iter().map(|x| x.map_or(0.0, |x| (x - max).exp())).collect();
                    let sum: f64 = weights.iter().sum();
                    for c in 0..s.dv {
                        let acc: f64 = weights.iter().enumerate().map(|(key, w)| w * v(b, kh, key, c) as f64).sum();
                        out[((b * s.heads + h) * s.q_len + r) * s.dv + c] = if sum > 0.0 { acc / sum } else { 0.0 };
                    }
                }
            }
        }
        out
    }

    /// The head-major reference reordered token-major [row][head][col].
    fn token_major(hm: &[f64], heads: usize, rows: usize, d: usize) -> Vec<f64> {
        let mut out = vec![0.0; hm.len()];
        for h in 0..heads {
            for r in 0..rows {
                for c in 0..d {
                    out[r * heads * d + h * d + c] = hm[(h * rows + r) * d + c];
                }
            }
        }
        out
    }

    fn max_error(got: &[f32], want: &[f64]) -> f64 {
        got.iter().zip(want).map(|(&g, &w)| if g.is_nan() { f64::INFINITY } else { (g as f64 - w).abs() }).fold(0.0, f64::max)
    }

    /// Splash vs the f64 reference within `bound`.
    fn check(name: &str, splash: &[f32], want: &[f64], bound: f64) {
        assert_eq!(splash.len(), want.len(), "{name}: output length");
        let error = max_error(splash, want);
        assert!(error <= bound, "{name}: Splash vs f64 reference error {error} > {bound}");
    }

    #[test]
    fn parity_5f3_fa2_d128_all_7() {
        let f = Fixture::new();
        let d = 128;
        // (export, q_len, kv_len, heads, kv_heads, causal, window, precision, bf16)
        let cases: &[(&str, usize, usize, usize, usize, bool, i32, i32, bool)] = &[
            ("flash_attention2_f32", 200, 200, 2, 2, false, 0, 0, false),
            ("flash_attention2_cross_f32", 77, 300, 2, 2, false, 0, 0, false),
            ("flash_attention2_causal_f32", 257, 257, 2, 2, true, 0, 0, false),
            ("flash_attention2_causal_bf16", 190, 190, 2, 2, true, 0, 0, true),
            ("flash_attention2_sliding_bf16", 300, 300, 2, 2, false, 70, 0, true),
            ("flash_attention2_sliding_bf16", 130, 130, 1, 1, false, 0, 0, true),
            ("flash_attention2_cross_bf16", 1, 129, 2, 2, false, 0, 0, true),
            ("flash_attention2_gqa_bf16", 150, 150, 4, 2, true, 0, 0, true),
            ("flash_attention2_gqa_bf16", 70, 333, 4, 1, false, 0, 0, true),
            ("flash_attention2_gqa_bf16", 150, 150, 4, 2, true, 0, 1, true),
            ("flash_attention2_gqa_bf16", 70, 333, 4, 4, false, 0, 1, true),
            ("flash_attention2_gqa_bf16", 150, 150, 4, 2, true, 0, 2, true),
            ("flash_attention2_gqa_bf16", 70, 333, 4, 2, false, 0, 2, true),
        ];
        for (i, &(export, q_len, kv_len, heads, kv_heads, causal, window, precision, bf16)) in cases.iter().enumerate() {
            let (tq, tk, tv) = (values(q_len * heads * d, 100 + 3 * i as u32), values(kv_len * kv_heads * d, 101 + 3 * i as u32), values(kv_len * kv_heads * d, 102 + 3 * i as u32));
            let enc = |x: &Vec<f32>| -> Vec<u16> { x.iter().map(|&x| if bf16 { bf16_bits(x) } else { f16_bits(x) }).collect() };
            let (q, k, v) = (f.halves(&enc(&tq)), f.halves(&enc(&tk)), f.halves(&enc(&tv)));
            let scale = 1.0 / (d as f32).sqrt();
            let shape = Shape { batch: 1, heads, kv_heads, q_len, kv_len, d, dv: d, scale };
            let live = |r: usize, key: usize| (!causal || key <= r) && (window <= 0 || (key as i64 - r as i64).abs() <= window as i64);
            let want = token_major(&reference(&shape, &|_, h, r, i| tq[r * heads * d + h * d + i], &|_, h, r, i| tk[r * kv_heads * d + h * d + i],
                &|_, h, r, i| tv[r * kv_heads * d + h * d + i], &live), heads, q_len, d);
            let hidden = (heads * d) as u32;
            let run = |out: &Buffer| -> i32 {
                let (qp, kp, vp, o) = (q.p(), k.p(), v.p(), out.p());
                let (ql, kl, h, kvh) = (q_len as u32, kv_len as u32, heads as u32, kv_heads as u32);
                let c = causal as i32;
                unsafe {
                    match export {
                        "flash_attention2_f32" => mma::flash_attention2_f32(qp, kp, vp, o, ql, h, hidden, scale, null_mut()),
                        "flash_attention2_cross_f32" => mma::flash_attention2_cross_f32(qp, kp, vp, o, ql, kl, h, hidden, scale, null_mut()),
                        "flash_attention2_causal_f32" => mma::flash_attention2_causal_f32(qp, kp, vp, o, ql, h, hidden, scale, null_mut()),
                        "flash_attention2_causal_bf16" => mma::flash_attention2_causal_bf16(qp, kp, vp, o, ql, h, hidden, scale, null_mut()),
                        "flash_attention2_sliding_bf16" => mma::flash_attention2_sliding_bf16(qp, kp, vp, o, ql, h, hidden, scale, window, null_mut()),
                        "flash_attention2_cross_bf16" => mma::flash_attention2_cross_bf16(qp, kp, vp, o, ql, kl, h, hidden, scale, null_mut()),
                        _ => mma::flash_attention2_gqa_bf16(qp, kp, vp, o, ql, kl, h, kvh, scale, c, precision, null_mut()),
                    }
                }
            };
            let name = format!("{export} q{q_len} kv{kv_len} h{heads}/{kv_heads} causal={causal} window={window} precision={precision}");
            let out = f.out(q_len * heads * d);
            assert_eq!(run(&out), 0, "{name}: Splash status");
            f.sync();
            let splash = out.f32s();
            // P is rounded to bf16 / f16 before P V; precision 2 also rounds
            // Q K and the accumulator through f16. About twice the worst measured on
            // an sm_120 GPU: 1.3e-3 with bf16 inputs, 1.7e-4 with f32.
            let bound = if bf16 { 2.5e-3 } else { 4e-4 };
            check(&name, &splash, &want, bound);
        }
    }

    #[test]
    fn parity_5f3_fa2_d64_and_sdpa_all_4() {
        let f = Fixture::new();
        let d = 64;
        // Token-major d64, f16 and bf16 operands, f32 out.
        let cases = [("flash_attention2_d64_f32", 200usize, 200usize, 3usize), ("flash_attention2_d64_f32", 64, 1000, 2),
            ("flash_attention_bf16_d64_f32", 190, 77, 2), ("flash_attention_bf16_d64_f32", 129, 129, 1)];
        for (i, &(export, q_len, kv_len, heads)) in cases.iter().enumerate() {
            let bf16 = export.contains("bf16");
            let (tq, tk, tv) = (values(q_len * heads * d, 200 + 3 * i as u32), values(kv_len * heads * d, 201 + 3 * i as u32), values(kv_len * heads * d, 202 + 3 * i as u32));
            let enc = |x: &Vec<f32>| -> Vec<u16> { x.iter().map(|&x| if bf16 { bf16_bits(x) } else { f16_bits(x) }).collect() };
            let (q, k, v) = (f.halves(&enc(&tq)), f.halves(&enc(&tk)), f.halves(&enc(&tv)));
            let scale = 0.125;
            let shape = Shape { batch: 1, heads, kv_heads: heads, q_len, kv_len, d, dv: d, scale };
            let at = |x: &Vec<f32>, h: usize, r: usize, i: usize| x[r * heads * d + h * d + i];
            let want = token_major(&reference(&shape, &|_, h, r, i| at(&tq, h, r, i), &|_, h, r, i| at(&tk, h, r, i), &|_, h, r, i| at(&tv, h, r, i), &|_, _| true), heads, q_len, d);
            let hidden = (heads * d) as u32;
            let (ql, kl, h) = (q_len as u32, kv_len as u32, heads as u32);
            let name = format!("{export} q{q_len} kv{kv_len} h{heads}");
            let run = |out: &Buffer| -> i32 {
                unsafe {
                    if bf16 { mma::flash_attention_bf16_d64_f32(q.p(), k.p(), v.p(), out.p(), ql, kl, h, hidden, scale, null_mut()) }
                    else { mma::flash_attention2_d64_f32(q.p(), k.p(), v.p(), out.p(), ql, kl, h, hidden, scale, null_mut()) }
                }
            };
            let out = f.out(q_len * heads * d);
            assert_eq!(run(&out), 0, "{name}: Splash status");
            f.sync();
            let splash = out.f32s();
            // About twice the worst measured: 4.7e-4 with bf16 inputs, 4.2e-5 with f32.
            check(&name, &splash, &want, if bf16 { 1e-3 } else { 1e-4 });
        }
        // SDPA: head-major [batch, heads, rows, d] with padded rows, f16 out;
        // wide: V rows of 128, output halves to o0 / o1. Odd output strides
        // take the 16-bit store path.
        let cases = [(false, 2usize, 150usize, 99usize, 2usize, 0usize), (false, 1, 64, 300, 3, 1), (true, 2, 130, 80, 2, 0), (true, 1, 200, 257, 1, 3)];
        for (i, &(wide, batch, q_len, kv_len, heads, o_pad)) in cases.iter().enumerate() {
            let dv = if wide { 128 } else { 64 };
            let (q_rs, k_rs, v_rs, o_rs) = (d + 8, d + 16, dv + 8, 64 + o_pad);
            let qv = values(batch * heads * q_len * q_rs, 300 + i as u32);
            let kv = values(batch * heads * kv_len * k_rs, 400 + i as u32);
            let vv = values(batch * heads * kv_len * v_rs, 500 + i as u32);
            let (q_hs, k_hs, v_hs, o_hs) = (q_len * q_rs, kv_len * k_rs, kv_len * v_rs, q_len * o_rs);
            let (q_bs, k_bs, v_bs, o_bs) = (heads * q_hs, heads * k_hs, heads * v_hs, heads * o_hs);
            let enc = |x: &Vec<f32>| -> Vec<u16> { x.iter().map(|&x| f16_bits(x)).collect() };
            let (q, k, v) = (f.halves(&enc(&qv)), f.halves(&enc(&kv)), f.halves(&enc(&vv)));
            let scale = 0.125;
            let shape = Shape { batch, heads, kv_heads: heads, q_len, kv_len, d, dv, scale };
            let want = reference(&shape, &|b, h, r, c| qv[b * q_bs + h * q_hs + r * q_rs + c], &|b, h, r, c| kv[b * k_bs + h * k_hs + r * k_rs + c],
                &|b, h, r, c| vv[b * v_bs + h * v_hs + r * v_rs + c], &|_, _| true);
            let out_len = batch * o_bs;
            let name = format!("sdpa wide={wide} b{batch} q{q_len} kv{kv_len} h{heads} o_pad{o_pad}");
            let s = [q_bs, k_bs, v_bs, o_bs, q_hs, k_hs, v_hs, o_hs, q_rs, k_rs, v_rs, o_rs].map(|x| x as u32);
            let (b, ql, kl, h) = (batch as u32, q_len as u32, kv_len as u32, heads as u32);
            let run = |o0: &Buffer, o1: &Buffer| -> i32 {
                unsafe {
                    if wide { mma::sdpa_flash_f16_d64v128(q.p(), k.p(), v.p(), o0.p(), o1.p(), b, ql, kl, h, s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7], s[8], s[9], s[10], s[11], scale, null_mut()) }
                    else { mma::sdpa_flash_f16_d64(q.p(), k.p(), v.p(), o0.p(), b, ql, kl, h, s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7], s[8], s[9], s[10], s[11], scale, null_mut()) }
                }
            };
            // Gather [b][h][row][0..dv] from o0 (cols 0..64) and o1 (64..128).
            let gather = |o0: &[f32], o1: &[f32]| -> Vec<f32> {
                let mut got = Vec::with_capacity(want.len());
                for b in 0..batch { for h in 0..heads { for r in 0..q_len { for c in 0..dv {
                    let src = if c < 64 { o0 } else { o1 };
                    got.push(src[b * o_bs + h * o_hs + r * o_rs + c % 64]);
                } } } }
                got
            };
            let pair = || (f.out(out_len.div_ceil(2)), f.out(out_len.div_ceil(2)));
            let (o0, o1) = pair();
            assert_eq!(run(&o0, &o1), 0, "{name}: Splash status");
            f.sync();
            let splash = gather(&o0.halves(), &o1.halves());
            // About twice the worst measured (1.0e-4).
            check(&name, &splash, &want, 2.5e-4);
        }
    }

    /// Reference GQA decode for one query row per (beam, query head):
    /// q [beams, query_heads * d], k / v rows by (beam, position).
    /// `bf16_p` rounds each probability to bf16 as the bf16 decode does.
    #[allow(clippy::too_many_arguments)]
    fn decode_reference(q: &[f32], k: &dyn Fn(usize, usize) -> usize, kf: &[f32], vf: &[f32], beams: usize, seq: usize,
        heads: usize, kv_heads: usize, d: usize, scale: f32, bf16_p: bool) -> Vec<f64> {
        let mut out = vec![0.0; beams * heads * d];
        let group = heads / kv_heads;
        for b in 0..beams {
            for h in 0..heads {
                let kh = h / group;
                let dots: Vec<f64> = (0..seq).map(|p| (0..d).map(|i| q[(b * heads + h) * d + i] as f64 * kf[k(b, p) + kh * d + i] as f64).sum::<f64>() * scale as f64).collect();
                let max = dots.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
                let e: Vec<f64> = dots.iter().map(|x| (x - max).exp()).collect();
                let sum: f64 = e.iter().sum();
                for c in 0..d {
                    out[(b * heads + h) * d + c] = (0..seq).map(|p| {
                        let prob = e[p] / sum;
                        let prob = if bf16_p { f32::from_bits(((prob as f32).to_bits() + 0x7fff + (((prob as f32).to_bits() >> 16) & 1)) & 0xffff_0000) as f64 } else { prob };
                        prob * vf[k(b, p) + kh * d + c] as f64
                    }).sum();
                }
            }
        }
        out
    }

    #[test]
    fn parity_5f3_gqa_decode_all_6() {
        let f = Fixture::new();
        // decode_bf16 and pair: (beams, seq, heads, kv_heads, d); 9000 takes
        // the chunked (> 8192 positions) path, d 96 the generic dot.
        for (i, &(beams, seq, heads, kv_heads, d)) in [(2usize, 300usize, 8usize, 2usize, 128usize), (2, 9000, 2, 1, 64), (3, 37, 3, 3, 96)].iter().enumerate() {
            let q = values(beams * heads * d, 600 + i as u32);
            let kv = values(beams * seq * kv_heads * d, 700 + i as u32);
            let vv = values(beams * seq * kv_heads * d, 800 + i as u32);
            let scale = 1.0 / (d as f32).sqrt();
            let row = |b: usize, p: usize| (b * seq + p) * kv_heads * d;
            let want = decode_reference(&q, &row, &kv, &vv, beams, seq, heads, kv_heads, d, scale, true);
            let (qb, kb, vb) = (f.floats(&q), f.floats(&kv), f.floats(&vv));
            let name = format!("gqa_decode_bf16 b{beams} s{seq} h{heads}/{kv_heads} d{d}");
            let (b, s, h, kvh, dd) = (beams as u32, seq as u32, heads as u32, kv_heads as u32, d as u32);
            let out = f.out(beams * heads * d);
            assert_eq!(unsafe { mma::attention_gqa_decode_bf16_f32(qb.p(), kb.p(), vb.p(), out.p(), b, s, h, kvh, dd, scale, null_mut()) }, 0, "{name}");
            f.sync();
            let splash = out.f32s();
            check(&name, &splash, &want, 2e-4);
            // The pair: beam 0 and 1 over separate caches (the first two beams' rows).
            if beams >= 2 {
                let half = seq * kv_heads * d;
                let (k0, k1) = (f.floats(&kv[..half]), f.floats(&kv[half..2 * half]));
                let (v0, v1) = (f.floats(&vv[..half]), f.floats(&vv[half..2 * half]));
                let q2 = f.floats(&q[..2 * heads * d]);
                let dots = f.out(2 * heads * seq);
                let name = format!("gqa_pair s{seq} h{heads}/{kv_heads} d{d}");
                let out = f.out(2 * heads * d);
                assert_eq!(unsafe { mma::attention_gqa_decode_pair_bf16_f32(q2.p(), k0.p(), v0.p(), k1.p(), v1.p(), dots.p(), out.p(), s, h, kvh, dd, scale, null_mut()) }, 0, "{name}");
                f.sync();
                let pair = out.f32s();
                // Same math as the decode on the concatenated caches.
                assert!(pair.iter().zip(&splash).all(|(a, b)| a.to_bits() == b.to_bits()), "{name}: pair differs from decode");
            }
        }
        // Flash-decoding splits: (seq, capacity, heads, kv_heads, bf16);
        // capacity > seq runs the device-length exports.
        for (i, &(seq, capacity, heads, kv_heads, bf16)) in [(300usize, 0usize, 8usize, 2usize, false), (33, 0, 6, 2, true), (1000, 0, 2, 2, false),
            (64, 0, 4, 2, true), (300, 512, 8, 2, false), (77, 4096, 8, 2, true), (0, 64, 4, 4, false)].iter().enumerate()
        {
            let d = 128;
            let rows = seq.max(capacity);
            let q = values(heads * d, 900 + i as u32);
            let kv = values(rows * kv_heads * d, 1000 + i as u32);
            let vv = values(rows * kv_heads * d, 1100 + i as u32);
            let scale = 1.0 / (d as f32).sqrt();
            let want = if seq == 0 { vec![0.0; heads * d] }
                else { decode_reference(&q, &|_, p| p * kv_heads * d, &kv, &vv, 1, seq, heads, kv_heads, d, scale, false) };
            let qb = f.floats(&q);
            let (kb, vb) = if bf16 { (f.halves(&kv.iter().map(|&x| bf16_bits(x)).collect::<Vec<_>>()), f.halves(&vv.iter().map(|&x| bf16_bits(x)).collect::<Vec<_>>())) }
                else { (f.floats(&kv), f.floats(&vv)) };
            let launch = rows.div_ceil(32);
            let name = format!("gqa_split s{seq} cap{capacity} h{heads}/{kv_heads} bf16={bf16}");
            let seq_dev = f.raw(&(seq as u32).to_le_bytes());
            let run = || -> Vec<f32> {
                let ws = f.out(heads * launch * 130);
                let out = f.out(heads * d);
                let (s, cap, h, kvh) = (seq as u32, capacity as u32, heads as u32, kv_heads as u32);
                let status = unsafe {
                    match (capacity != 0, bf16) {
                        (false, false) => mma::attention_gqa_decode_split_f32(qb.p(), kb.p(), vb.p(), ws.p(), out.p(), s, h, kvh, scale, null_mut()),
                        (false, true) => mma::attention_gqa_decode_split_bf16(qb.p(), kb.p(), vb.p(), ws.p(), out.p(), s, h, kvh, scale, null_mut()),
                        (true, false) => mma::attention_gqa_decode_split_device_f32(qb.p(), kb.p(), vb.p(), ws.p(), out.p(), seq_dev.p(), cap, h, kvh, scale, null_mut()),
                        (true, true) => mma::attention_gqa_decode_split_device_bf16(qb.p(), kb.p(), vb.p(), ws.p(), out.p(), seq_dev.p(), cap, h, kvh, scale, null_mut()),
                    }
                };
                assert_eq!(status, 0, "{name}: status");
                f.sync();
                out.f32s()
            };
            let splash = run();
            check(&name, &splash, &want, 1e-4);
        }
    }

    /// One conv3x3 case: planar maps, f32 or f16, weights packed
    /// [ci / 16][co rounded up to 64][9][16].
    struct Conv {
        ci: usize,
        co: usize,
        ih: usize,
        iw: usize,
        stride: usize,
        oh: usize,
        ow: usize,
        x: Vec<f32>,
        w: Vec<f32>,
        bias: Option<Vec<f32>>,
    }

    impl Conv {
        fn new(ci: usize, co: usize, ih: usize, iw: usize, stride: usize, bias: bool, seed: u32) -> Self {
            let (oh, ow) = if stride == 1 { (ih, iw) } else { ((ih - 3) / 2 + 1, (iw - 3) / 2 + 1) };
            let w = values(co * ci * 9, seed + 1).iter().map(|v| v / 8.0).collect();
            let bias = bias.then(|| values(co, seed + 2).iter().map(|v| v * 0.37).collect());
            Self { ci, co, ih, iw, stride, oh, ow, x: values(ci * ih * iw, seed), w, bias }
        }
        fn packed(&self) -> Vec<u16> {
            let co_pad = self.co.div_ceil(64) * 64;
            let mut packed = vec![0u16; self.ci / 16 * co_pad * 9 * 16];
            for co in 0..self.co {
                for ci in 0..self.ci {
                    for tap in 0..9 {
                        packed[((ci / 16 * co_pad + co) * 9 + tap) * 16 + ci % 16] = f16_bits(self.w[(co * self.ci + ci) * 9 + tap]);
                    }
                }
            }
            packed
        }
        fn reference(&self) -> Vec<f64> {
            let pad = if self.stride == 1 { 1 } else { 0 };
            let mut out = vec![0.0; self.co * self.oh * self.ow];
            for co in 0..self.co {
                for oy in 0..self.oh {
                    for ox in 0..self.ow {
                        let mut acc = self.bias.as_ref().map_or(0.0, |b| b[co] as f64);
                        for ci in 0..self.ci {
                            for tap in 0..9 {
                                let iy = (oy * self.stride + tap / 3) as i64 - pad;
                                let ix = (ox * self.stride + tap % 3) as i64 - pad;
                                if iy >= 0 && ix >= 0 && (iy as usize) < self.ih && (ix as usize) < self.iw {
                                    acc += self.w[(co * self.ci + ci) * 9 + tap] as f64 * self.x[(ci * self.ih + iy as usize) * self.iw + ix as usize] as f64;
                                }
                            }
                        }
                        out[(co * self.oh + oy) * self.ow + ox] = acc;
                    }
                }
            }
            out
        }
    }

    #[test]
    fn parity_5f3_conv3x3_mma_and_probe() {
        let f = Fixture::new();
        assert_eq!(mma::mma_available(), 0, "the CUDA GPU runs sm_80 tensor-core kernels");
        // (ci, co, ih, iw, stride, bias, half): every block shape with two or
        // more 16-channel chunks, partial tiles and channel blocks, and one
        // single-chunk case; odd output widths take the per-pixel stores,
        // even ones the pixel-pair stores in whole tiles and the per-pixel
        // ones in partial tiles.
        let cases = [(32usize, 24usize, 21usize, 35usize, 1usize, true, false), (48, 70, 19, 17, 1, false, false), (32, 64, 37, 41, 2, true, false),
            (16, 8, 9, 9, 1, false, false), (64, 32, 18, 20, 1, true, true), (32, 40, 11, 33, 1, false, true), (48, 100, 23, 19, 2, false, true),
            (32, 64, 20, 34, 1, true, false), (32, 16, 33, 32, 1, false, false), (32, 48, 17, 18, 1, true, true), (32, 64, 24, 65, 2, true, false)];
        for (i, &(ci, co, ih, iw, stride, bias, half)) in cases.iter().enumerate() {
            let c = Conv::new(ci, co, ih, iw, stride, bias, 1200 + 3 * i as u32);
            let want = c.reference();
            let x = if half { f.halves(&c.x.iter().map(|&v| f16_bits(v)).collect::<Vec<_>>()) } else { f.floats(&c.x) };
            let packed = f.halves(&c.packed());
            let bias_buf = c.bias.as_ref().map(|b| f.floats(b));
            let bias_p = bias_buf.as_ref().map_or(null_mut(), |b| b.p());
            let n = co * c.oh * c.ow;
            let name = format!("conv3x3 ci{ci} co{co} {ih}x{iw} s{stride} bias={bias} half={half}");
            let run = || -> Vec<f32> {
                let out = f.out(if half { n.div_ceil(2) } else { n });
                let dims = (iw as u32, ih as u32, c.ow as u32, c.oh as u32, ci as u32, co as u32, stride as u32);
                let status = unsafe {
                    if half {
                        mma::conv3x3_planar_f16_mma_half(x.p(), packed.p(), bias_p, out.p(), dims.0, dims.1, dims.2, dims.3, dims.4, dims.5, dims.6, null_mut())
                    } else {
                        mma::conv3x3_planar_f16_mma(x.p(), packed.p(), bias_p, out.p(), dims.0, dims.1, dims.2, dims.3, dims.4, dims.5, dims.6, null_mut())
                    }
                };
                assert_eq!(status, 0, "{name}: status");
                f.sync();
                let mut got = if half { out.halves() } else { out.f32s() };
                got.truncate(n);
                got
            };
            let splash = run();
            // f16 inputs and weights are exact; f32 accumulation, and for
            // f16 maps a final rounding (|y| < 4: ulp 2^-9).
            check(&name, &splash, &want, if half { 2.5e-3 } else { 1e-4 });
        }
    }

    /// CUDA graphs through the driver API (the driver-only build has no
    /// runtime graph wrappers), on the per-thread default stream.
    #[cfg(target_os = "linux")]
    mod graph {
        use std::ffi::{c_char, c_void};
        use std::sync::OnceLock;
        pub type Stream = makepad_ai_cuda::ptx_driver::CUstream;
        type Handle = *mut c_void;
        unsafe extern "C" {
            fn dlopen(name: *const c_char, flags: i32) -> *mut c_void;
            fn dlsym(lib: *mut c_void, name: *const c_char) -> *mut c_void;
        }
        struct Api {
            begin: unsafe extern "C" fn(Stream, i32) -> i32,
            finish: unsafe extern "C" fn(Stream, *mut Handle) -> i32,
            instantiate: unsafe extern "C" fn(*mut Handle, Handle, u64) -> i32,
            launch: unsafe extern "C" fn(Handle, Stream) -> i32,
            destroy_exec: unsafe extern "C" fn(Handle) -> i32,
            destroy_graph: unsafe extern "C" fn(Handle) -> i32,
        }
        // Function pointers into the process-wide driver library.
        unsafe impl Send for Api {}
        unsafe impl Sync for Api {}
        fn api() -> &'static Api {
            static API: OnceLock<Api> = OnceLock::new();
            API.get_or_init(|| unsafe {
                let lib = dlopen(c"libcuda.so.1".as_ptr(), 2);
                assert!(!lib.is_null());
                macro_rules! sym {
                    ($name:literal) => {{
                        let sym = dlsym(lib, $name.as_ptr());
                        assert!(!sym.is_null(), "missing {:?}", $name);
                        std::mem::transmute::<*mut c_void, _>(sym)
                    }};
                }
                Api {
                    begin: sym!(c"cuStreamBeginCapture_v2"),
                    finish: sym!(c"cuStreamEndCapture"),
                    instantiate: sym!(c"cuGraphInstantiateWithFlags"),
                    launch: sym!(c"cuGraphLaunch"),
                    destroy_exec: sym!(c"cuGraphExecDestroy"),
                    destroy_graph: sym!(c"cuGraphDestroy"),
                }
            })
        }
        /// CU_STREAM_PER_THREAD: capturable, no stream to manage.
        pub const STREAM: Stream = 2usize as Stream;
        pub struct Exec(Handle, Handle);
        /// Captures `record` (thread-local mode) and instantiates it.
        pub fn capture(record: impl FnOnce()) -> Exec {
            let api = api();
            unsafe {
                assert_eq!((api.begin)(STREAM, 1), 0, "cuStreamBeginCapture");
                record();
                let mut graph = std::ptr::null_mut();
                assert_eq!((api.finish)(STREAM, &mut graph), 0, "cuStreamEndCapture");
                let mut exec = std::ptr::null_mut();
                assert_eq!((api.instantiate)(&mut exec, graph, 0), 0, "cuGraphInstantiate");
                Exec(graph, exec)
            }
        }
        impl Exec {
            pub fn launch(&self) {
                assert_eq!(unsafe { (api().launch)(self.1, STREAM) }, 0, "cuGraphLaunch");
            }
        }
        impl Drop for Exec {
            fn drop(&mut self) {
                unsafe {
                    (api().destroy_exec)(self.1);
                    (api().destroy_graph)(self.0);
                }
            }
        }
    }

    #[test]
    fn parity_5f3_error_codes_and_graph_capture() {
        let f = Fixture::new();
        let n = null_mut();
        let b = f.out(1 << 16);
        let (h, o) = (b.p::<u16>(), b.p::<f32>());
        let w = b.p::<u16>();
        unsafe {
            // Flash attention d128: empty -> 0, bad shape -> 1.
            assert_eq!(mma::flash_attention2_f32(h, h, h, o, 0, 2, 256, 1.0, n), 0);
            assert_eq!(mma::flash_attention2_cross_bf16(h, h, h, o, 4, 4, 0, 0, 1.0, n), 0);
            assert_eq!(mma::flash_attention2_cross_f32(h, h, h, o, 4, 0, 2, 256, 1.0, n), 1);
            assert_eq!(mma::flash_attention2_causal_bf16(h, h, h, o, 4, 2, 255, 1.0, n), 1);
            assert_eq!(mma::flash_attention2_gqa_bf16(h, h, h, o, 4, 4, 4, 2, 1.0, 0, 3, n), 1);
            assert_eq!(mma::flash_attention2_gqa_bf16(h, h, h, o, 4, 4, 4, 3, 1.0, 1, 0, n), 1);
            // d64 and SDPA.
            assert_eq!(mma::flash_attention2_d64_f32(h, h, h, o, 0, 4, 2, 128, 1.0, n), 0);
            assert_eq!(mma::flash_attention2_d64_f32(h, h, h, o, 4, 0, 2, 128, 1.0, n), 1);
            assert_eq!(mma::flash_attention_bf16_d64_f32(h, h, h, o, 0, 4, 2, 128, 1.0, n), 1);
            assert_eq!(mma::sdpa_flash_f16_d64(h, h, h, h, 0, 4, 4, 1, 0, 0, 0, 0, 64, 64, 64, 64, 64, 64, 64, 64, 1.0, n), 1);
            assert_eq!(mma::sdpa_flash_f16_d64v128(h, h, h, h, h, 1, 4, 0, 1, 0, 0, 0, 0, 64, 64, 128, 64, 64, 64, 128, 64, 1.0, n), 1);
            // GQA decode.
            assert_eq!(mma::attention_gqa_decode_bf16_f32(o, o, o, o, 0, 4, 4, 2, 128, 1.0, n), 0);
            assert_eq!(mma::attention_gqa_decode_bf16_f32(o, o, o, o, 1, 0, 4, 2, 128, 1.0, n), 0);
            assert_eq!(mma::attention_gqa_decode_bf16_f32(o, o, o, o, 1, 4, 4, 3, 128, 1.0, n), 1);
            assert_eq!(mma::attention_gqa_decode_bf16_f32(o, o, o, o, 1, 4, 4, 2, 1025, 1.0, n), 1);
            assert_eq!(mma::attention_gqa_decode_pair_bf16_f32(o, o, o, o, o, o, o, 0, 4, 2, 0, 1.0, n), 0);
            assert_eq!(mma::attention_gqa_decode_pair_bf16_f32(o, o, o, o, o, o, o, 4, 4, 2, 0, 1.0, n), 1);
            assert_eq!(mma::attention_gqa_decode_split_f32(o, o, o, o, o, 0, 8, 2, 1.0, n), 1);
            assert_eq!(mma::attention_gqa_decode_split_bf16(o, h, h, o, o, 4, 10, 2, 1.0, n), 1);
            assert_eq!(mma::attention_gqa_decode_split_device_f32(o, o, o, o, o, null_mut(), 64, 8, 2, 1.0, n), 1);
            assert_eq!(mma::attention_gqa_decode_split_device_bf16(o, h, h, o, o, b.p(), 0, 8, 2, 1.0, n), 1);
            // conv3x3.
            assert_eq!(mma::conv3x3_planar_f16_mma(o, w, n.cast(), o, 8, 8, 8, 8, 8, 16, 1, n), 1);
            assert_eq!(mma::conv3x3_planar_f16_mma(o, w, n.cast(), o, 8, 8, 8, 8, 16, 0, 1, n), 1);
            assert_eq!(mma::conv3x3_planar_f16_mma_half(h, w, n.cast(), h, 8, 8, 8, 8, 16, 16, 3, n), 1);
            assert_eq!(mma::conv3x3_planar_f16_mma_half(h, w, n.cast(), h, 8, 8, 0, 8, 16, 16, 1, n), 0);
        }
        f.sync();

        // After the preload, one launch of each family records into a CUDA
        // graph, and the replay writes what the direct launch wrote.
        #[cfg(target_os = "linux")]
        {
            mma::preload_diff_mma(f.device.ordinal).unwrap();
            let q = f.halves(&values(256 * 256, 1).iter().map(|&v| bf16_bits(v)).collect::<Vec<_>>());
            let qf = f.floats(&values(64 * 128 * 8, 2));
            let seq = f.raw(&40u32.to_le_bytes());
            let ws = f.out(8 * 2 * 130);
            let packed = f.halves(&Conv::new(16, 16, 8, 8, 1, false, 3).packed());
            let launch = |out: &Buffer, s: graph::Stream| unsafe {
                let (o, op) = (out.p::<f32>(), out.p::<f32>().add(32 * 256));
                assert_eq!(mma::flash_attention2_gqa_bf16(q.p(), q.p(), q.p(), o, 32, 32, 2, 1, 0.1, 1, 1, s), 0);
                assert_eq!(mma::flash_attention_bf16_d64_f32(q.p(), q.p(), q.p(), o.add(8192), 32, 32, 2, 128, 0.1, s), 0);
                assert_eq!(mma::attention_gqa_decode_split_device_f32(qf.p(), qf.p(), qf.p(), ws.p(), op, seq.p(), 64, 8, 2, 0.1, s), 0);
                assert_eq!(mma::attention_gqa_decode_pair_bf16_f32(qf.p(), qf.p(), qf.p(), qf.p(), qf.p(), ws.p(), op.add(1024), 16, 4, 2, 128, 0.1, s), 0);
                assert_eq!(mma::attention_gqa_decode_bf16_f32(qf.p(), qf.p(), qf.p(), op.add(2048), 2, 16, 4, 2, 128, 0.1, s), 0);
                assert_eq!(mma::conv3x3_planar_f16_mma(qf.p(), packed.p(), null_mut(), op.add(4096), 8, 8, 8, 8, 16, 16, 1, s), 0);
            };
            let direct = f.out(32 * 256 + 8192);
            launch(&direct, graph::STREAM);
            f.device.sync_stream(graph::STREAM).unwrap();
            let replayed = f.out(32 * 256 + 8192);
            let exec = graph::capture(|| launch(&replayed, graph::STREAM));
            exec.launch();
            f.device.sync_stream(graph::STREAM).unwrap();
            assert!(direct.f32s().iter().zip(replayed.f32s()).all(|(a, b)| a.to_bits() == b.to_bits()), "graph replay differs from the direct launches");
        }
    }
}
