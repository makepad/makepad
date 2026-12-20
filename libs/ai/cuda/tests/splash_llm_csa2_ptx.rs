//! Synthetic cache, sparse attention and residual-stream parity checks.
use makepad_ai_cuda::ptx_library::Library;
use makepad_ai_cuda::splash_llm_csa2::{CSA2_KERNELS, CSA2_SPLASH_SOURCES};
use makepad_ai_cuda::splash_llm_qwen4::MHC_SPLASH_SOURCES;
use makepad_script::shader_ir_compute::PtxArch;

#[test]
fn csa2_and_single_pass_mhc_ptx() {
    let mut lib = Library::new(&[CSA2_SPLASH_SOURCES[0], MHC_SPLASH_SOURCES[0]]).unwrap();
    for arch in [PtxArch::Sm89, PtxArch::Sm120] {
        for name in CSA2_KERNELS.into_iter().chain([
            "mhc_single_pass_pre_rms_f32", "mhc_single_pass_post_next_pre_f32",
        ]) {
            let kernel = lib.compile(name, arch).unwrap_or_else(|e| panic!("{name} {arch:?}: {e}"));
            let ptx = kernel.code.as_text().unwrap();
            assert!(ptx.contains(".entry") && !ptx.contains(".local"), "{name} {arch:?}");
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
mod live {
    use makepad_ai_cuda::ptx_driver::PtxDevice;
    use makepad_ai_cuda::splash_llm_csa2::*;
    use makepad_ai_cuda::splash_llm_qwen4::*;
    use makepad_ai_loader::quant::{f8_e4m3_to_f32, f16_to_f32, f32_to_f16};
    use std::ffi::c_void;
    use std::ptr::{null, null_mut};

    type Ptr = *mut c_void;
    struct Buffer<'a>(&'a PtxDevice, u64, usize);

    impl Buffer<'_> {
        fn alloc(device: &PtxDevice, bytes: usize) -> Buffer<'_> {
            Buffer(device, device.alloc(bytes).unwrap(), bytes)
        }

        fn upload<'a, T: Copy>(device: &'a PtxDevice, data: &[T], bytes: fn(T) -> [u8; 4]) -> Buffer<'a> {
            let buffer = Buffer::alloc(device, data.len() * 4);
            let host: Vec<_> = data.iter().copied().flat_map(bytes).collect();
            device.upload(buffer.1, &host, null_mut()).unwrap();
            buffer
        }

        fn ptr(&self) -> Ptr { self.1 as usize as Ptr }

        fn bytes(&self) -> Vec<u8> {
            let mut data = vec![0; self.2];
            self.0.download(&mut data, self.1, null_mut()).unwrap();
            data
        }

        fn floats(&self) -> Vec<f32> {
            self.bytes().chunks_exact(4).map(|v| f32::from_le_bytes(v.try_into().unwrap())).collect()
        }

        fn ints(&self) -> Vec<i32> {
            self.bytes().chunks_exact(4).map(|v| i32::from_le_bytes(v.try_into().unwrap())).collect()
        }
    }

    impl Drop for Buffer<'_> {
        fn drop(&mut self) { self.0.free(self.1).unwrap() }
    }

    fn values(n: usize, seed: u32) -> Vec<f32> {
        let mut state = seed;
        (0..n).map(|_| {
            state = state.wrapping_mul(1664525).wrapping_add(1013904223);
            (state >> 20) as f32 / 2048.0 - 1.0
        }).collect()
    }

    fn close(label: &str, got: &[f32], want: &[f32], eps: f32) {
        assert_eq!(got.len(), want.len());
        for (i, (&a, &b)) in got.iter().zip(want).enumerate() {
            assert!((a - b).abs() <= eps * (1.0 + b.abs()), "{label}[{i}] {a} != {b}");
        }
    }

    #[cfg(makepad_ai_cuda_kernels)]
    fn replay(run: impl FnOnce(Ptr)) {
        use makepad_ai_cuda::driver as cuda;
        let s = cuda::create_non_blocking_stream().unwrap();
        cuda::begin_stream_capture(s, cuda::CUDA_STREAM_CAPTURE_MODE_THREAD_LOCAL).unwrap();
        run(s);
        let exec = cuda::end_stream_capture(s).unwrap().instantiate().unwrap();
        exec.launch(s).unwrap();
        cuda::synchronize_stream(s).unwrap();
        drop(exec);
        cuda::destroy_stream(s).unwrap();
    }

    #[cfg(not(makepad_ai_cuda_kernels))]
    fn replay(run: impl FnOnce(Ptr)) { run(null_mut()) }

    #[cfg(makepad_ai_cuda_kernels)]
    #[test]
    fn graph_replay_reads_updated_causal_bounds() {
        use makepad_ai_cuda::driver as cuda;
        let device = PtxDevice::primary(0).unwrap();
        device.make_current().unwrap();
        preload_llm_csa2_kernels(0).unwrap();
        let pos = Buffer::alloc(&device, 8);
        let score = Buffer::upload(&device, &[0.0; 2 * 640], f32::to_le_bytes);
        let ids = Buffer::alloc(&device, 2 * 520 * 4);
        let counts = Buffer::alloc(&device, 8);
        let s = cuda::create_non_blocking_stream().unwrap();
        cuda::begin_stream_capture(s, cuda::CUDA_STREAM_CAPTURE_MODE_THREAD_LOCAL).unwrap();
        assert_eq!(try_csa2_select_topk_i32(score.ptr(), pos.ptr(),
            Csa2Candidates::Full { capacity: 640 }, ids.ptr(), counts.ptr(), 8, 2, s), 0);
        let exec = cuda::end_stream_capture(s).unwrap().instantiate().unwrap();
        for bounds in [[0i32, 521], [639, 127]] {
            let bytes: Vec<_> = bounds.into_iter().flat_map(i32::to_le_bytes).collect();
            device.upload(pos.1, &bytes, s).unwrap();
            exec.launch(s).unwrap();
            cuda::synchronize_stream(s).unwrap();
            let (got, lengths) = (ids.ints(), counts.ints());
            for (row, p) in bounds.into_iter().enumerate() {
                let expected: Vec<_> = (0..=p).filter(|&i| i < 512 || i > p - 8).collect();
                assert_eq!(lengths[row], expected.len() as i32);
                assert_eq!(&got[row * 520..][..expected.len()], expected);
            }
        }
        drop(exec);
        cuda::destroy_stream(s).unwrap();
    }

    fn nearest(x: f32, levels: &[f32]) -> usize {
        let hi = levels.partition_point(|&v| v < x);
        if hi == 0 { return 0 }
        if hi == levels.len() { return hi - 1 }
        let mid = (levels[hi] + levels[hi - 1]) * 0.5;
        if x > mid || (x == mid && hi % 2 == 0) { hi } else { hi - 1 }
    }

    fn check_cache(kv: &mut [f32], idx: &mut [f32], packed: &[u8], index: &[u8]) {
        let fp4 = [0.0, 0.5, 1.0, 1.5, 2.0, 3.0, 4.0, 6.0];
        let fp8: Vec<_> = (0..=126).map(f8_e4m3_to_f32).collect();
        for (t, row) in kv.chunks_exact_mut(512).enumerate() {
            let raw = &packed[t * CSA2_KV_BYTES..][..CSA2_KV_BYTES];
            for (g, group) in row.chunks_exact_mut(16).enumerate() {
                let peak = group.iter().map(|x| x.abs()).fold(0.0, f32::max);
                let code = nearest(peak / 6.0, &fp8);
                assert_eq!(raw[256 + g] as usize, code, "scale {t}/{g}");
                let d = fp8[code];
                let inv = if d == 0.0 { 0.0 } else { d.recip() };
                for (i, x) in group.iter_mut().enumerate() {
                    let nibble = (raw[g * 8 + i / 2] >> (4 * (i % 2))) & 15;
                    let mag = nearest(x.abs() * inv, &fp4);
                    let sign = u8::from(x.is_sign_negative()) << 3;
                    assert_eq!(nibble, mag as u8 | sign, "nibble {t}/{g}/{i}");
                    let y = (fp4[mag] * d).copysign(*x);
                    assert!((*x - y).abs() <= d.max((peak - 6.0 * d).abs()) + 1e-6);
                    *x = y;
                }
            }
        }
        for (t, row) in idx.chunks_exact_mut(128).enumerate() {
            let raw = &index[t * CSA2_INDEX_BYTES..][..CSA2_INDEX_BYTES];
            let peak = row.iter().map(|x| x.abs()).fold(0.0, f32::max);
            let d = if peak == 0.0 { 1.0 } else { peak / 448.0 };
            assert_eq!(f32::from_le_bytes(raw[128..].try_into().unwrap()), d);
            for (i, x) in row.iter_mut().enumerate() {
                let code = nearest(x.abs() / d, &fp8) as u8 | (u8::from(x.is_sign_negative()) << 7);
                assert_eq!(raw[i], code, "index {t}/{i}");
                *x = f8_e4m3_to_f32(code) * d;
            }
        }
    }

    fn dot(a: &[f32], b: &[f32]) -> f32 {
        a.iter().zip(b).fold(0.0, |s, (&x, &y)| x.mul_add(y, s))
    }

    fn score(q: &[f32], weights: &[f32], key: &[f32]) -> f32 {
        q.chunks_exact(128).zip(weights).fold(0.0, |s, (h, &w)| w.mul_add(dot(h, key).max(0.0), s))
    }

    fn attention(q: &[f32], kv: &[f32], ids: &[i32], scale: f32, pe: Option<(&[f32], &[f32])>) -> Vec<f32> {
        let mut out = vec![0.0; q.len()];
        for (h, query) in q.chunks_exact(512).enumerate() {
            let logits: Vec<_> = ids.iter().map(|&id| {
                let p = id as usize;
                let mut v = dot(query, &kv[p * 512..][..512]);
                if let Some((q_pe, k_pe)) = pe {
                    v += dot(&q_pe[h * 64..][..64], &k_pe[p * 64..][..64]);
                }
                v * scale
            }).collect();
            let m = logits.iter().copied().fold(f32::NEG_INFINITY, f32::max);
            let z: f32 = logits.iter().map(|x| (x - m).exp()).sum();
            let dst = &mut out[h * 512..][..512];
            for (&id, logit) in ids.iter().zip(logits) {
                let prob = (logit - m).exp() / z;
                for (v, &x) in dst.iter_mut().zip(&kv[id as usize * 512..]) {
                    *v = prob.mul_add(x, *v);
                }
            }
        }
        out
    }

    #[test]
    fn fp4_full_reindex_reuse_and_window() {
        let device = PtxDevice::primary(0).unwrap();
        device.make_current().unwrap();
        preload_llm_csa2_kernels(0).unwrap();
        let alloc = |bytes| Buffer::alloc(&device, bytes);
        let upload = |x: &[f32]| Buffer::upload(&device, x, f32::to_le_bytes);
        let ints = |x: &[i32]| Buffer::upload(&device, x, i32::to_le_bytes);
        let n = 1063usize;
        let window = 16;
        let stride = 512 + window;
        let mut kv = values(n * 512, 7);
        kv[..16].fill(0.0);
        kv[16..32].copy_from_slice(&[
            6.0, -6.0, 0.25, -0.75, 1.25, -1.75, 2.5, -3.5,
            5.0, -5.0, -0.0, 0.0, 1.0, 2.0, -3.0, 4.0,
        ]);
        kv[32..48].fill(6.0 / 512.0);
        let mut idx = values(n * 128, 57);
        // Force one window overlap and leave all other recent rows below the cutoff.
        idx[(n - window) * 128..].fill(0.0);
        idx[(n - 1) * 128] = 4.0;
        let mut qi = values(32 * 128, 17);
        for row in qi.chunks_exact_mut(128) { row[0] = 10.0 }
        let weights: Vec<_> = values(32, 3).iter().map(|x| (x + 0.8) / 32.0).collect();
        let q = values(64 * 512, 23);
        let qp = values(64 * 64, 77);
        let mut kp = values(n * 64, 55);
        let (x, k, pk) = (upload(&kv), upload(&idx), upload(&kp));
        let (dq, di, dw, dp) = (upload(&q), upload(&qi), upload(&weights), upload(&qp));
        let packed = alloc(n * CSA2_KV_BYTES);
        let index = alloc(n * CSA2_INDEX_BYTES);
        let rope = alloc(n * 128);
        let scores = alloc(n * 4);
        let ids = alloc(stride * 4);
        let count = alloc(4);
        let last = ints(&[n as i32 - 1]);
        let out = alloc(q.len() * 4);
        let scale = 512.0f32.sqrt().recip();
        let full = Csa2Candidates::Full { capacity: n as u32 };
        replay(|s| {
            assert_eq!(try_csa2_quantize_kv_fp4(x.ptr(), k.ptr(), packed.ptr(), index.ptr(),
                Some((pk.ptr(), rope.ptr())), n as u32, s), 0);
            assert_eq!(try_csa2_indexer_score_f32(di.ptr(), dw.ptr(), index.ptr(), last.ptr(),
                full, scores.ptr(), 1, s), 0);
            assert_eq!(try_csa2_select_topk_i32(scores.ptr(), last.ptr(), full, ids.ptr(),
                count.ptr(), window as u32, 1, s), 0);
            assert_eq!(try_csa2_sparse_attn_d512_fp4(dq.ptr(), packed.ptr(), None, ids.ptr(),
                count.ptr(), stride as u32, scale, out.ptr(), 1, s), 0);
        });
        check_cache(&mut kv, &mut idx, &packed.bytes(), &index.bytes());
        for (x, bytes) in kp.iter_mut().zip(rope.bytes().chunks_exact(2)) {
            let code = f32_to_f16(*x);
            assert_eq!(code.to_le_bytes(), bytes);
            *x = f16_to_f32(code);
        }
        let reference: Vec<_> = idx.chunks_exact(128).map(|key| score(&qi, &weights, key)).collect();
        close("full score", &scores.floats(), &reference, 3e-6);
        let select = |mut pool: Vec<i32>, sign: f32| {
            pool.sort_by(|&a, &b| (sign * reference[b as usize]).partial_cmp(
                &(sign * reference[a as usize])).unwrap().then(a.cmp(&b)));
            pool.truncate(512);
            for p in (n - window) as i32..n as i32 {
                if !pool.contains(&p) { pool.push(p) }
            }
            pool
        };
        let parent = select((0..n as i32).collect(), 1.0);
        assert_eq!(parent.len(), stride - 1);
        assert_eq!(count.ints(), [parent.len() as i32]);
        assert_eq!(&ids.ints()[..parent.len()], parent);
        close("full", &out.floats(), &attention(&q, &kv, &parent, scale, None), 2e-5);

        let child = Csa2Candidates::Reindex {
            indices: ids.ptr(), counts: count.ptr(), stride: stride as u32,
        };
        let negative = upload(&weights.iter().map(|x| -x).collect::<Vec<_>>());
        let next_ids = alloc(stride * 4);
        let next_count = alloc(4);
        let s = null_mut();
        assert_eq!(try_csa2_indexer_score_f32(di.ptr(), negative.ptr(), index.ptr(), last.ptr(),
            child, scores.ptr(), 1, s), 0);
        assert_eq!(try_csa2_select_topk_i32(scores.ptr(), last.ptr(), child, next_ids.ptr(),
            next_count.ptr(), window as u32, 1, s), 0);
        let want: Vec<_> = parent.iter().map(|&p| -reference[p as usize]).collect();
        close("child score", &scores.floats()[..want.len()], &want, 3e-6);
        let selected = select(parent, -1.0);
        assert_eq!(next_count.ints(), [selected.len() as i32]);
        assert_eq!(&next_ids.ints()[..selected.len()], selected);
        assert_eq!(try_csa2_sparse_attn_d512_fp4(dq.ptr(), packed.ptr(), Some((dp.ptr(), rope.ptr())),
            next_ids.ptr(), next_count.ptr(), stride as u32, scale, out.ptr(), 1, s), 0);
        close("reindex", &out.floats(), &attention(&q, &kv, &selected, scale, Some((&qp, &kp))), 2e-5);

        let external = [32, 7, 23, 411, 0, 2];
        let reused = ints(&external);
        let num = ints(&[external.len() as i32]);
        assert_eq!(try_csa2_sparse_attn_d512_fp4(dq.ptr(), packed.ptr(), None, reused.ptr(),
            num.ptr(), external.len() as u32, scale, out.ptr(), 1, s), 0);
        close("reuse", &out.floats(), &attention(&q, &kv, &external, scale, None), 2e-5);

        for end in [1, 17, 512, stride] {
            let pos = ints(&[end as i32 - 1]);
            assert_eq!(try_csa2_select_topk_i32(scores.ptr(), pos.ptr(), full, ids.ptr(),
                count.ptr(), window as u32, 1, s), 0);
            let dense: Vec<_> = (0..end as i32).collect();
            assert_eq!(count.ints(), [end as i32]);
            assert_eq!(&ids.ints()[..end], dense);
            assert_eq!(try_csa2_sparse_attn_d512_fp4(dq.ptr(), packed.ptr(), None, ids.ptr(),
                count.ptr(), stride as u32, scale, out.ptr(), 1, s), 0);
            close("dense", &out.floats(), &attention(&q, &kv, &dense, scale, None), 2e-5);
        }
    }

    #[test]
    fn million_position_ties_and_bounded_replay() {
        let device = PtxDevice::primary(0).unwrap();
        device.make_current().unwrap();
        let n = 1 << 20;
        let mut scores = vec![0.0; n];
        scores[n - 513] = 1.0;
        scores[n - 1] = 2.0;
        let input = Buffer::upload(&device, &scores, f32::to_le_bytes);
        let pos = Buffer::upload(&device, &[n as i32 - 1], i32::to_le_bytes);
        let ids = Buffer::alloc(&device, 1024 * 4);
        let count = Buffer::alloc(&device, 4);
        assert_eq!(try_csa2_select_topk_i32(input.ptr(), pos.ptr(),
            Csa2Candidates::Full { capacity: n as u32 }, ids.ptr(), count.ptr(), 512, 1, null_mut()), 0);
        let end = n as i32;
        let expected: Vec<_> = [end - 1, end - 513].into_iter().chain(0..510)
            .chain(end - 512..end - 1).collect();
        assert_eq!(count.ints(), [expected.len() as i32]);
        assert_eq!(&ids.ints()[..expected.len()], expected);
    }

    #[test]
    fn four_stream_fusion_and_engram() {
        let device = PtxDevice::primary(0).unwrap();
        device.make_current().unwrap();
        preload_llm_qwen4_kernels(0).unwrap();
        preload_llm_csa2_kernels(0).unwrap();
        let alloc = |n| Buffer::alloc(&device, n * 4);
        let upload = |x: &[f32]| Buffer::upload(&device, x, f32::to_le_bytes);
        let eps = 1e-20;
        let nt = 3;
        for d in [259, 5120] {
            let n = nt * d;
            let mut streams = values(4 * n, 137);
            let mut y = values(n, 177);
            let mut key = values(n, 188);
            for (t, factor) in [1.0, 1e-11, 0.0].into_iter().enumerate() {
                for x in &mut streams[t * 4 * d..][..4 * d] { *x *= factor }
                for x in &mut y[t * d..][..d] { *x *= factor }
                for x in &mut key[t * d..][..d] { *x *= factor }
            }
            let pre = values(nt * 4, 9);
            let post = values(nt * 4, 55);
            let mut res = vec![0.0; 16 * nt];
            for t in 0..nt {
                for i in 0..4 {
                    for j in 0..4 {
                        res[16 * t + i * 4 + j] = [0.125, 0.25, 0.125, 0.5][(i + 4 - j + t) % 4];
                    }
                }
            }
            let w = values(d, 56);
            let kw = values(d, 103);
            let value = values(n, 7);
            let gain = [0.5, 1.0, -0.75, 0.0];
            let (ds, dy, dr, dp, da) = (upload(&streams), upload(&y), upload(&res), upload(&post), upload(&pre));
            let (dw, dk, dv, dkw, dg) = (upload(&w), upload(&key), upload(&value), upload(&kw), upload(&gain));
            let (out, next, scattered) = (alloc(n), alloc(n), alloc(4 * n));
            let injected = upload(&streams);
            replay(|s| {
                assert_eq!(try_mhc_single_pass_pre_rms_f32(ds.ptr(), da.ptr(), dw.ptr(), out.ptr(),
                    d, nt, eps, s), 0);
                assert_eq!(try_mhc_single_pass_post_next_pre_f32(ds.ptr(), dy.ptr(), dr.ptr(), dp.ptr(),
                    da.ptr(), dw.ptr(), scattered.ptr(), next.ptr(), d, nt, eps, s), 0);
                assert_eq!(try_engram_gate_inject_f32(dy.ptr(), dk.ptr(), dv.ptr(), dw.ptr(), dkw.ptr(),
                    dg.ptr(), injected.ptr(), d as u32, nt as u32, eps, s), 0);
            });

            let inv = |row: &[f32]| (dot(row, row) / d as f32 + eps).sqrt().recip();
            let mut expected = streams.clone();
            let mut gated = streams.clone();
            for t in 0..nt {
                let h = &y[t * d..][..d];
                let k = &key[t * d..][..d];
                let (iq, ik) = (inv(h), inv(k));
                let logit = (0..d).map(|c| (h[c] * iq * w[c]) * (k[c] * ik * kw[c]))
                    .sum::<f32>() / (d as f32).sqrt();
                let gate = 1.0 / (1.0 + (-logit).exp());
                for i in 0..4 {
                    for c in 0..d {
                        let at = (4 * t + i) * d + c;
                        expected[at] = (0..4).fold(post[4 * t + i] * h[c], |a, j| {
                            res[16 * t + i * 4 + j].mul_add(streams[(4 * t + j) * d + c], a)
                        });
                        gated[at] += gate * gain[i] * value[t * d + c];
                    }
                }
            }
            close("engram", &injected.floats(), &gated, 3e-6);
            close("residual", &scattered.floats(), &expected, 1e-6);
            let old = alloc(4 * n);
            assert_eq!(try_mhc_post_scatter_f32(ds.ptr(), dy.ptr(), dr.ptr(), dp.ptr(), old.ptr(),
                d, 4, nt, true, null_mut()), 0);
            assert_eq!(old.floats(), scattered.floats());
            let (mixed, normalized) = (alloc(n), alloc(n));
            for (src, host, fused) in [(&ds, &streams, &out), (&old, &expected, &next)] {
                let mut want = vec![0.0; n];
                for (t, row) in want.chunks_exact_mut(d).enumerate() {
                    for (c, x) in row.iter_mut().enumerate() {
                        *x = (0..4).fold(0.0, |a, i| pre[4 * t + i].mul_add(host[(4 * t + i) * d + c], a));
                    }
                    let r = inv(row);
                    for (x, weight) in row.iter_mut().zip(&w) { *x *= r * weight }
                }
                close("fused", &fused.floats(), &want, 5e-6);
                assert_eq!(try_mhc_pre_mix_f32(src.ptr(), da.ptr(), mixed.ptr(), d, 4, nt, true, null_mut()), 0);
                let b = d * 4;
                assert_eq!(makepad_ai_cuda::splash_llm::try_rms_norm_mul(
                    mixed.ptr(), dw.ptr(), null(), normalized.ptr(), d as i32, nt as i32, 1, 1, eps,
                    b, b * nt, b * nt, b, b * nt, b * nt, b, b, b, d as i32, 1, 1, 1,
                    0, 0, 0, 0, 0, 0, 0, null_mut()), Some(0));
                close("two pass", &fused.floats(), &normalized.floats(), 3e-6);
            }
        }
    }
}
