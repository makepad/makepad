//! Graph-capturable Splash Qwen4 kernels (`llm_mhc.splash` & `llm_qsa.splash`):
//! offline PTX emission checks for sm_89 and sm_120 (zero `.local` spills),
//! then (Linux/Windows with a CUDA driver) live GPU parity against CPU
//! references for mHC 4-stream Sinkhorn/pre-mix/post-scatter/collapse, QSA
//! sparse indexer + O(K) sparse FlashAttention across F32/F16/Q8_0/E4M3, and full
//! CUDA Graph capture with zero host syncs.
use makepad_ai_cuda::ptx_library::Library;
use makepad_ai_cuda::splash_llm_qwen4::{
    qwen4_specs, MHC_SPLASH_SOURCES, QSA_SPLASH_SOURCES, QWEN4_SPLASH_SOURCES,
};
use makepad_script::shader_ir_compute::PtxArch;

fn ptx_of(
    lib: &mut Library,
    name: &str,
    arch: PtxArch,
    consts: &[(&'static str, u32)],
) -> String {
    let compiled = lib
        .compile_constants(name, arch, consts)
        .unwrap_or_else(|e| panic!("{name} {consts:?} {arch:?}: {e}"));
    compiled.code.as_text().unwrap().to_string()
}

fn has_local(ptx: &str) -> bool {
    ptx.contains(".local ") || ptx.contains("ld.local") || ptx.contains("st.local")
}

#[test]
fn emit_all_qwen4_mhc_and_qsa_kernels_clean_ptx() {
    let mut mhc_lib = Library::new(MHC_SPLASH_SOURCES).expect("parse llm_mhc.splash");
    let mut qsa_lib = Library::new(QSA_SPLASH_SOURCES).expect("parse llm_qsa.splash");
    let mut all_lib = Library::new(QWEN4_SPLASH_SOURCES).expect("parse combined qwen4 splash");

    let mhc_names = mhc_lib.names();
    let qsa_names = qsa_lib.names();
    assert!(!mhc_names.is_empty());
    assert!(!qsa_names.is_empty());

    for arch in [PtxArch::Sm89, PtxArch::Sm120] {
        for name in &mhc_names {
            let ptx = ptx_of(&mut mhc_lib, name, arch, &[]);
            assert!(!has_local(&ptx), "llm_mhc {name} {arch:?} uses .local memory");
        }
        for name in &qsa_names {
            let ptx = ptx_of(&mut qsa_lib, name, arch, &[]);
            assert!(!has_local(&ptx), "llm_qsa {name} {arch:?} uses .local memory");
        }
        for key in qwen4_specs() {
            let ptx = ptx_of(&mut all_lib, key.name, arch, key.constants());
            assert!(
                !has_local(&ptx),
                "{} {:?} {arch:?} uses .local memory",
                key.name,
                key.constants()
            );
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
mod live {
    use makepad_ai_cuda::ptx_driver::{CUdeviceptr, PtxDevice};
    #[cfg(makepad_ai_cuda_kernels)]
    use makepad_ai_cuda::splash_llm_qwen4::preload_llm_qwen4_kernels;
    use makepad_ai_cuda::splash_llm_qwen4::{
        try_mhc_coeffs_f32, try_mhc_collapse_f32, try_mhc_post_scatter_f32, try_mhc_pre_mix_f32,
        try_mhc_sinkhorn_f32, try_qsa_fattn_sparse, try_qsa_score_blocks_f32,
        try_qsa_select_blocks_i32, try_qsa_update_block_keys_f32, QsaKvFormat,
    };
    use makepad_ai_loader::quant::{dequantize_q8_0, f16_to_f32, f32_to_f16, quantize_f32_to_q8_0};
    use std::ffi::c_void;
    use std::ptr::{null, null_mut};
    use std::sync::{Arc, Mutex, MutexGuard};

    static SERIAL: Mutex<()> = Mutex::new(());

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u32 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (self.0 >> 33) as u32
        }
        fn unit(&mut self) -> f32 {
            (self.next() % 2_000_001) as f32 / 1_000_000.0 - 1.0
        }
    }

    struct Fixture {
        device: Arc<PtxDevice>,
        _serial: MutexGuard<'static, ()>,
    }

    impl Fixture {
        fn new() -> Self {
            let guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
            let device = PtxDevice::primary(0).expect("CUDA PTX driver");
            device.make_current().unwrap();
            Self {
                device,
                _serial: guard,
            }
        }

        fn alloc(&self, bytes: usize) -> DevBuf {
            let size = bytes.max(16);
            let addr = self.device.alloc(size).unwrap();
            self.device.memset_u8(addr, 0, size, null_mut()).unwrap();
            DevBuf {
                device: self.device.clone(),
                addr,
            }
        }

        fn upload_bytes(&self, bytes: &[u8]) -> DevBuf {
            let size = bytes.len().max(16);
            let addr = self.device.alloc(size).unwrap();
            if !bytes.is_empty() {
                self.device.upload(addr, bytes, null_mut()).unwrap();
            }
            DevBuf {
                device: self.device.clone(),
                addr,
            }
        }

        fn upload_f32(&self, v: &[f32]) -> DevBuf {
            let bytes: Vec<u8> = v.iter().flat_map(|x| x.to_le_bytes()).collect();
            self.upload_bytes(&bytes)
        }

        fn upload_i32(&self, v: &[i32]) -> DevBuf {
            let bytes: Vec<u8> = v.iter().flat_map(|x| x.to_le_bytes()).collect();
            self.upload_bytes(&bytes)
        }
    }

    struct DevBuf {
        device: Arc<PtxDevice>,
        addr: CUdeviceptr,
    }

    impl DevBuf {
        fn ptr(&self) -> *mut c_void {
            self.addr as usize as *mut c_void
        }

        fn read_f32(&self, n: usize) -> Vec<f32> {
            let mut bytes = vec![0u8; n * 4];
            self.device
                .download(&mut bytes, self.addr, null_mut())
                .unwrap();
            bytes
                .chunks_exact(4)
                .map(|c| f32::from_le_bytes(c.try_into().unwrap()))
                .collect()
        }

        fn read_i32(&self, n: usize) -> Vec<i32> {
            let mut bytes = vec![0u8; n * 4];
            self.device
                .download(&mut bytes, self.addr, null_mut())
                .unwrap();
            bytes
                .chunks_exact(4)
                .map(|c| i32::from_le_bytes(c.try_into().unwrap()))
                .collect()
        }
    }

    impl Drop for DevBuf {
        fn drop(&mut self) {
            let _ = self.device.free(self.addr);
        }
    }

    fn assert_close(label: &str, got: &[f32], want: &[f32], atol: f32, rtol: f32) {
        assert_eq!(got.len(), want.len(), "{label}: length mismatch");
        let mut max_abs = 0.0f32;
        let mut worst = 0usize;
        for i in 0..got.len() {
            let g = got[i];
            let w = want[i];
            assert!(
                g.is_finite() && w.is_finite(),
                "{label}[{i}]: non-finite got={g} want={w}"
            );
            let diff = (g - w).abs();
            if diff > max_abs {
                max_abs = diff;
                worst = i;
            }
            let tol = atol + rtol * w.abs();
            assert!(
                diff <= tol,
                "{label}[{i}]: got={g} want={w} diff={diff} tol={tol}"
            );
        }
        let _ = (max_abs, worst);
    }

    fn cpu_sinkhorn(logits: &[f32], n: usize, n_tokens: usize, iters: usize, eps: f32) -> Vec<f32> {
        let nn = n * n;
        let mut out = vec![0.0f32; n_tokens * nn];
        for t in 0..n_tokens {
            let src = &logits[t * nn..(t + 1) * nn];
            let mx = src.iter().copied().fold(f32::NEG_INFINITY, f32::max);
            let mut m: Vec<f32> = src.iter().map(|&v| (v - mx).exp()).collect();
            for _ in 0..iters {
                for r in 0..n {
                    let s: f32 = (0..n).map(|c| m[r * n + c]).sum();
                    let inv = 1.0 / s.max(eps);
                    for c in 0..n {
                        m[r * n + c] *= inv;
                    }
                }
                for c in 0..n {
                    let s: f32 = (0..n).map(|r| m[r * n + c]).sum();
                    let inv = 1.0 / s.max(eps);
                    for r in 0..n {
                        m[r * n + c] *= inv;
                    }
                }
            }
            out[t * nn..(t + 1) * nn].copy_from_slice(&m);
        }
        out
    }

    fn cpu_dense_attn(
        q: &[f32],
        k: &[f32],
        v: &[f32],
        q_pos: &[i32],
        q_lower: Option<&[i32]>,
        d: usize,
        h_q: usize,
        h_kv: usize,
        n_q: usize,
        n_kv: usize,
        scale: f32,
        selected: Option<(&[i32], &[i32], usize, usize)>,
    ) -> Vec<f32> {
        let gqa = h_q / h_kv;
        let mut out = vec![0.0f32; n_q * h_q * d];
        for tok in 0..n_q {
            let upper = q_pos[tok];
            let lower = q_lower.map(|l| l[tok]).unwrap_or(0);
            let mut allowed = vec![false; n_kv];
            if let Some((sel_blocks, sel_counts, block_size, max_sel)) = selected {
                let cnt = sel_counts[tok].max(0) as usize;
                for bi in 0..cnt {
                    let blk = sel_blocks[tok * max_sel + bi];
                    if blk >= 0 {
                        let start = (blk as usize) * block_size;
                        for off in 0..block_size {
                            let p = start + off;
                            if p < n_kv && (p as i32) >= lower && (p as i32) <= upper {
                                allowed[p] = true;
                            }
                        }
                    }
                }
            } else {
                for p in 0..n_kv {
                    if (p as i32) >= lower && (p as i32) <= upper {
                        allowed[p] = true;
                    }
                }
            }
            for hq in 0..h_q {
                let hkv = hq / gqa;
                let q_row = &q[(tok * h_q + hq) * d..(tok * h_q + hq + 1) * d];
                let mut scores = Vec::new();
                let mut positions = Vec::new();
                let mut mx = f32::NEG_INFINITY;
                for p in 0..n_kv {
                    if !allowed[p] {
                        continue;
                    }
                    let k_row = &k[(p * h_kv + hkv) * d..(p * h_kv + hkv + 1) * d];
                    let dot: f32 = q_row.iter().zip(k_row).map(|(a, b)| a * b).sum();
                    let s = dot * scale;
                    mx = mx.max(s);
                    scores.push(s);
                    positions.push(p);
                }
                let mut l = 0.0f32;
                let mut acc = vec![0.0f32; d];
                for (&s, &p) in scores.iter().zip(&positions) {
                    let w = (s - mx).exp();
                    l += w;
                    let v_row = &v[(p * h_kv + hkv) * d..(p * h_kv + hkv + 1) * d];
                    for c in 0..d {
                        acc[c] += w * v_row[c];
                    }
                }
                let dst = &mut out[(tok * h_q + hq) * d..(tok * h_q + hq + 1) * d];
                if l > 0.0 {
                    for c in 0..d {
                        dst[c] = acc[c] / l;
                    }
                }
            }
        }
        out
    }

    #[test]
    fn live_mhc_sinkhorn_and_stream_ops_parity() {
        let f = Fixture::new();
        let mut rng = Rng(0x4d48_435f_3432);
        let n = 4usize;
        let d = 512usize;
        let iters = 20usize;
        let eps = 1e-6f32;

        for &n_tokens in &[1usize, 8, 17] {
            let logits: Vec<f32> = (0..n_tokens * n * n).map(|_| rng.unit() * 1.5).collect();
            let d_logits = f.upload_f32(&logits);
            let d_hres = f.alloc(n_tokens * n * n * 4);
            assert_eq!(
                try_mhc_sinkhorn_f32(
                    d_logits.ptr(),
                    d_hres.ptr(),
                    n,
                    n_tokens,
                    iters,
                    eps,
                    null_mut(),
                ),
                0
            );
            f.device.sync_stream(null_mut()).unwrap();
            let got_hres = d_hres.read_f32(n_tokens * n * n);
            let want_hres = cpu_sinkhorn(&logits, n, n_tokens, iters, eps);
            assert_close("mhc_sinkhorn", &got_hres, &want_hres, 1e-5, 1e-5);

            // Verify Birkhoff polytope doubly-stochastic row & column sums == 1.0 +/- 1e-4.
            for t in 0..n_tokens {
                let m = &got_hres[t * n * n..(t + 1) * n * n];
                for r in 0..n {
                    let rsum: f32 = (0..n).map(|c| m[r * n + c]).sum();
                    assert!((rsum - 1.0).abs() < 1e-4, "tok {t} row {r} sum {rsum}");
                }
                for c in 0..n {
                    let csum: f32 = (0..n).map(|r| m[r * n + c]).sum();
                    assert!((csum - 1.0).abs() < 1e-4, "tok {t} col {c} sum {csum}");
                }
            }

            // Full coeffs + pre_mix + post_scatter + collapse parity.
            let dyn_len = 2 * n + n * n;
            let dyn_logits: Vec<f32> = (0..n_tokens * dyn_len).map(|_| rng.unit() * 1.5).collect();
            let b_pre: Vec<f32> = (0..n).map(|_| rng.unit() * 0.5).collect();
            let b_post: Vec<f32> = (0..n).map(|_| rng.unit() * 0.5).collect();
            let b_res: Vec<f32> = (0..n * n).map(|_| rng.unit() * 0.5).collect();
            let streams: Vec<f32> = (0..n_tokens * n * d).map(|_| rng.unit()).collect();
            let block_out: Vec<f32> = (0..n_tokens * d).map(|_| rng.unit()).collect();

            let d_dyn = f.upload_f32(&dyn_logits);
            let d_bpre = f.upload_f32(&b_pre);
            let d_bpost = f.upload_f32(&b_post);
            let d_bres = f.upload_f32(&b_res);
            let d_hpre = f.alloc(n_tokens * n * 4);
            let d_hpost = f.alloc(n_tokens * n * 4);
            let d_hr = f.alloc(n_tokens * n * n * 4);
            let d_streams = f.upload_f32(&streams);
            let d_xin = f.alloc(n_tokens * d * 4);
            let d_bout = f.upload_f32(&block_out);
            let d_sout = f.alloc(n_tokens * n * d * 4);
            let d_coll = f.alloc(n_tokens * d * 4);

            assert_eq!(
                try_mhc_coeffs_f32(
                    d_dyn.ptr(),
                    d_bpre.ptr(),
                    d_bpost.ptr(),
                    d_bres.ptr(),
                    d_hpre.ptr(),
                    d_hpost.ptr(),
                    d_hr.ptr(),
                    n,
                    n_tokens,
                    iters,
                    true,
                    0.5,
                    0.75,
                    0.6,
                    eps,
                    null_mut(),
                ),
                0
            );
            assert_eq!(
                try_mhc_pre_mix_f32(
                    d_streams.ptr(),
                    d_hpre.ptr(),
                    d_xin.ptr(),
                    d,
                    n,
                    n_tokens,
                    true,
                    null_mut(),
                ),
                0
            );
            assert_eq!(
                try_mhc_post_scatter_f32(
                    d_streams.ptr(),
                    d_bout.ptr(),
                    d_hr.ptr(),
                    d_hpost.ptr(),
                    d_sout.ptr(),
                    d,
                    n,
                    n_tokens,
                    true,
                    null_mut(),
                ),
                0
            );
            assert_eq!(
                try_mhc_collapse_f32(
                    d_sout.ptr(),
                    d_coll.ptr(),
                    d,
                    n,
                    n_tokens,
                    1.0 / n as f32,
                    null_mut(),
                ),
                0
            );
            f.device.sync_stream(null_mut()).unwrap();

            // CPU reference
            let mut want_hpre = vec![0.0f32; n_tokens * n];
            let mut want_hpost = vec![0.0f32; n_tokens * n];
            let mut res_in = vec![0.0f32; n_tokens * n * n];
            for t in 0..n_tokens {
                for i in 0..n {
                    let lp = 0.5 * dyn_logits[t * dyn_len + i] + b_pre[i];
                    let lq = 0.75 * dyn_logits[t * dyn_len + n + i] + b_post[i];
                    want_hpre[t * n + i] = 1.0 / (1.0 + (-lp).exp());
                    want_hpost[t * n + i] = 2.0 / (1.0 + (-lq).exp());
                }
                for idx in 0..n * n {
                    res_in[t * n * n + idx] =
                        0.6 * dyn_logits[t * dyn_len + 2 * n + idx] + b_res[idx];
                }
            }
            let want_hr = cpu_sinkhorn(&res_in, n, n_tokens, iters, eps);
            let mut want_xin = vec![0.0f32; n_tokens * d];
            let mut want_sout = vec![0.0f32; n_tokens * n * d];
            let mut want_coll = vec![0.0f32; n_tokens * d];
            for t in 0..n_tokens {
                for col in 0..d {
                    let mut acc = 0.0f32;
                    for i in 0..n {
                        acc += want_hpre[t * n + i] * streams[(t * n + i) * d + col];
                    }
                    want_xin[t * d + col] = acc;
                    let y = block_out[t * d + col];
                    let mut csum = 0.0f32;
                    for i in 0..n {
                        let mut v = want_hpost[t * n + i] * y;
                        for j in 0..n {
                            v += want_hr[t * n * n + i * n + j]
                                * streams[(t * n + j) * d + col];
                        }
                        want_sout[(t * n + i) * d + col] = v;
                        csum += v;
                    }
                    want_coll[t * d + col] = csum / n as f32;
                }
            }

            assert_close("mhc_pre_mix", &d_xin.read_f32(n_tokens * d), &want_xin, 1e-5, 1e-5);
            assert_close(
                "mhc_post_scatter",
                &d_sout.read_f32(n_tokens * n * d),
                &want_sout,
                1e-5,
                1e-5,
            );
            assert_close(
                "mhc_collapse",
                &d_coll.read_f32(n_tokens * d),
                &want_coll,
                1e-5,
                1e-5,
            );
        }
    }

    #[test]
    fn live_qsa_dense_parity_and_sparse_selection_across_kv_formats() {
        let f = Fixture::new();
        let mut rng = Rng(0x5153_415f_314d);

        // 1. Dense equivalence across F32, F16, Q8_0 when all causal blocks fit in budget.
        let d = 128usize;
        let h_q = 8usize;
        let h_kv = 2usize;
        let n_kv = 64usize;
        let n_q = 4usize;
        let block_size = 4usize;
        let n_blocks = n_kv / block_size;
        let max_sel = n_blocks;
        let scale = 1.0 / (d as f32).sqrt();

        let q: Vec<f32> = (0..n_q * h_q * d).map(|_| rng.unit() * 0.5).collect();
        let k_f32: Vec<f32> = (0..n_kv * h_kv * d).map(|_| rng.unit() * 0.5).collect();
        let v_f32: Vec<f32> = (0..n_kv * h_kv * d).map(|_| rng.unit() * 0.5).collect();
        let q_pos: Vec<i32> = vec![15, 31, 47, 63];

        for fmt in QsaKvFormat::ALL {
            let (k_buf, v_buf, k_deq, v_deq, k_s1, k_s2) = match fmt {
                QsaKvFormat::F32 => (
                    f.upload_f32(&k_f32),
                    f.upload_f32(&v_f32),
                    k_f32.clone(),
                    v_f32.clone(),
                    h_kv * d * 4,
                    d * 4,
                ),
                QsaKvFormat::F16 => {
                    let k_h: Vec<u16> = k_f32.iter().map(|&x| f32_to_f16(x)).collect();
                    let v_h: Vec<u16> = v_f32.iter().map(|&x| f32_to_f16(x)).collect();
                    let kb: Vec<u8> = k_h.iter().flat_map(|x| x.to_le_bytes()).collect();
                    let vb: Vec<u8> = v_h.iter().flat_map(|x| x.to_le_bytes()).collect();
                    let kd: Vec<f32> = k_h.iter().map(|&h| f16_to_f32(h)).collect();
                    let vd: Vec<f32> = v_h.iter().map(|&h| f16_to_f32(h)).collect();
                    (f.upload_bytes(&kb), f.upload_bytes(&vb), kd, vd, h_kv * d * 2, d * 2)
                }
                QsaKvFormat::F8E4M3 => {
                    let rows = f.upload_i32(&(0..n_kv as i32).collect::<Vec<_>>());
                    let pack = |x: &[f32]| {
                        let src = f.upload_f32(x);
                        let mut bytes = vec![0; n_kv * h_kv * (d + 4)];
                        let cache = f.alloc(bytes.len());
                        // SAFETY: the scatter is the identity on the allocated rows.
                        let status = unsafe {
                            makepad_ai_cuda::splash_llm::decode::set_rows_fp8(
                                src.ptr(), rows.ptr().cast(), cache.ptr(), d, h_kv, n_kv, h_kv * d * 4, null_mut(),
                            )
                        };
                        assert_eq!(status, 0);
                        f.device.download(&mut bytes, cache.addr, null_mut()).unwrap();
                        let mut decoded = Vec::with_capacity(x.len());
                        for head in bytes.chunks_exact(d + 4) {
                            let scale = f32::from_le_bytes(head[..4].try_into().unwrap());
                            decoded.extend(head[4..].iter().map(|&b| makepad_ai_loader::quant::f8_e4m3_to_f32(b) * scale));
                        }
                        (cache, decoded)
                    };
                    let (kb, kd) = pack(&k_f32);
                    let (vb, vd) = pack(&v_f32);
                    (kb, vb, kd, vd, h_kv * (d + 4), d + 4)
                }
                QsaKvFormat::Q80 => {
                    let kb = quantize_f32_to_q8_0(&k_f32);
                    let vb = quantize_f32_to_q8_0(&v_f32);
                    let mut kd = vec![0.0f32; k_f32.len()];
                    let mut vd = vec![0.0f32; v_f32.len()];
                    for (bi, blk) in kb.chunks_exact(34).enumerate() {
                        dequantize_q8_0(blk, &mut kd[bi * 32..(bi + 1) * 32]);
                    }
                    for (bi, blk) in vb.chunks_exact(34).enumerate() {
                        dequantize_q8_0(blk, &mut vd[bi * 32..(bi + 1) * 32]);
                    }
                    let head_bytes = (d / 32) * 34;
                    (
                        f.upload_bytes(&kb),
                        f.upload_bytes(&vb),
                        kd,
                        vd,
                        h_kv * head_bytes,
                        head_bytes,
                    )
                }
            };
            let d_q = f.upload_f32(&q);
            let d_qpos = f.upload_i32(&q_pos);
            let d_kblk = f.alloc(n_blocks * d * 4);
            let d_scores = f.alloc(n_q * n_blocks * 4);
            let d_sel = f.alloc(n_q * max_sel * 4);
            let d_cnt = f.alloc(n_q * 4);
            let d_dst = f.alloc(n_q * h_q * d * 4);

            // Use head 0 of q as MQA indexer query for this dense-fallback check.
            let mut q_idx = vec![0.0f32; n_q * d];
            for t in 0..n_q {
                q_idx[t * d..(t + 1) * d].copy_from_slice(&q[t * h_q * d..t * h_q * d + d]);
            }
            let d_qidx = f.upload_f32(&q_idx);

            assert_eq!(
                try_qsa_update_block_keys_f32(
                    fmt,
                    k_buf.ptr(),
                    d_kblk.ptr(),
                    d,
                    h_kv,
                    n_kv,
                    block_size,
                    0,
                    n_blocks,
                    k_s1,
                    k_s2,
                    null_mut(),
                ),
                0
            );
            assert_eq!(
                try_qsa_score_blocks_f32(
                    d_qidx.ptr(),
                    d_kblk.ptr(),
                    d_qpos.ptr(),
                    null(),
                    d_scores.ptr(),
                    d,
                    n_q,
                    n_blocks,
                    block_size,
                    scale,
                    null_mut(),
                ),
                0
            );
            assert_eq!(
                try_qsa_select_blocks_i32(
                    d_scores.ptr(),
                    d_qpos.ptr(),
                    null(),
                    d_sel.ptr(),
                    d_cnt.ptr(),
                    n_q,
                    n_blocks,
                    block_size,
                    2,
                    n_blocks,
                    2,
                    max_sel,
                    null_mut(),
                ),
                0
            );
            assert_eq!(
                try_qsa_fattn_sparse(
                    fmt,
                    d_q.ptr(),
                    k_buf.ptr(),
                    v_buf.ptr(),
                    d_sel.ptr(),
                    d_cnt.ptr(),
                    d_qpos.ptr(),
                    null(),
                    d_dst.ptr(),
                    d,
                    h_q,
                    h_kv,
                    n_q,
                    n_kv,
                    block_size,
                    max_sel,
                    scale,
                    d * 4,
                    h_q * d * 4,
                    k_s1,
                    k_s2,
                    k_s1,
                    k_s2,
                    null_mut(),
                ),
                0
            );
            f.device.sync_stream(null_mut()).unwrap();

            let want = cpu_dense_attn(
                &q, &k_deq, &v_deq, &q_pos, None, d, h_q, h_kv, n_q, n_kv, scale, None,
            );
            assert_close(
                &format!("qsa_dense_{fmt:?}"),
                &d_dst.read_f32(n_q * h_q * d),
                &want,
                1e-4,
                1e-4,
            );
        }

        // 2. Long-context sparse selection: plant 5 high-score middle blocks in a 1024-block KV
        //    cache (4096 tokens) and verify all 5 planted blocks + sinks + local window are selected.
        let n_kv_long = 4096usize;
        let n_blocks_long = n_kv_long / block_size; // 1024
        let sink_blocks = 4usize;
        let top_blocks = 16usize;
        let local_blocks = 8usize;
        let max_sel_long = sink_blocks + top_blocks + local_blocks;
        let planted = [17usize, 133, 412, 777, 901];

        let mut k_long = vec![0.0f32; n_kv_long * h_kv * d];
        let mut v_long = vec![0.0f32; n_kv_long * h_kv * d];
        for i in 0..k_long.len() {
            k_long[i] = rng.unit() * 0.05;
            v_long[i] = rng.unit() * 0.5;
        }
        let mut q_long = vec![0.0f32; h_q * d];
        for h in 0..h_q {
            for c in 0..d {
                q_long[h * d + c] = if c == 0 { 1.0 } else { 0.0 };
            }
        }
        let mut q_idx_long = vec![0.0f32; d];
        q_idx_long[0] = 1.0;
        for &blk in &planted {
            for off in 0..block_size {
                let p = blk * block_size + off;
                for h in 0..h_kv {
                    k_long[(p * h_kv + h) * d] = 10.0;
                }
            }
        }

        let d_ql = f.upload_f32(&q_long);
        let d_qil = f.upload_f32(&q_idx_long);
        let d_kl = f.upload_f32(&k_long);
        let d_vl = f.upload_f32(&v_long);
        let d_posl = f.upload_i32(&[(n_kv_long - 1) as i32]);
        let d_kblkl = f.alloc(n_blocks_long * d * 4);
        let d_scoresl = f.alloc(n_blocks_long * 4);
        let d_sell = f.alloc(max_sel_long * 4);
        let d_cntl = f.alloc(4);
        let d_dstl = f.alloc(h_q * d * 4);

        assert_eq!(
            try_qsa_update_block_keys_f32(
                QsaKvFormat::F32,
                d_kl.ptr(),
                d_kblkl.ptr(),
                d,
                h_kv,
                n_kv_long,
                block_size,
                0,
                n_blocks_long,
                h_kv * d * 4,
                d * 4,
                null_mut(),
            ),
            0
        );
        assert_eq!(
            try_qsa_score_blocks_f32(
                d_qil.ptr(),
                d_kblkl.ptr(),
                d_posl.ptr(),
                null(),
                d_scoresl.ptr(),
                d,
                1,
                n_blocks_long,
                block_size,
                scale,
                null_mut(),
            ),
            0
        );
        assert_eq!(
            try_qsa_select_blocks_i32(
                d_scoresl.ptr(),
                d_posl.ptr(),
                null(),
                d_sell.ptr(),
                d_cntl.ptr(),
                1,
                n_blocks_long,
                block_size,
                sink_blocks,
                top_blocks,
                local_blocks,
                max_sel_long,
                null_mut(),
            ),
            0
        );
        assert_eq!(
            try_qsa_fattn_sparse(
                QsaKvFormat::F32,
                d_ql.ptr(),
                d_kl.ptr(),
                d_vl.ptr(),
                d_sell.ptr(),
                d_cntl.ptr(),
                d_posl.ptr(),
                null(),
                d_dstl.ptr(),
                d,
                h_q,
                h_kv,
                1,
                n_kv_long,
                block_size,
                max_sel_long,
                scale,
                d * 4,
                h_q * d * 4,
                h_kv * d * 4,
                d * 4,
                h_kv * d * 4,
                d * 4,
                null_mut(),
            ),
            0
        );
        f.device.sync_stream(null_mut()).unwrap();

        let sel = d_sell.read_i32(max_sel_long);
        let cnt = d_cntl.read_i32(1);
        assert_eq!(cnt[0] as usize, max_sel_long);
        for s in 0..sink_blocks {
            assert_eq!(sel[s], s as i32, "sink block {s} missing");
        }
        for &blk in &planted {
            assert!(sel.contains(&(blk as i32)), "planted high-score block {blk} not selected: {sel:?}");
        }
        for l in 0..local_blocks {
            let expected_blk = (n_blocks_long - local_blocks + l) as i32;
            assert_eq!(sel[sink_blocks + top_blocks + l], expected_blk);
        }
        let want_sparse = cpu_dense_attn(
            &q_long,
            &k_long,
            &v_long,
            &[(n_kv_long - 1) as i32],
            None,
            d,
            h_q,
            h_kv,
            1,
            n_kv_long,
            scale,
            Some((&sel, &cnt, block_size, max_sel_long)),
        );
        assert_close("qsa_sparse_long", &d_dstl.read_f32(h_q * d), &want_sparse, 1e-4, 1e-4);
    }

    #[cfg(makepad_ai_cuda_kernels)]
    #[test]
    fn live_qwen4_mhc_and_qsa_cuda_graph_capture_zero_host_syncs() {
        use makepad_ai_cuda::driver as cuda;
        let f = Fixture::new();
        preload_llm_qwen4_kernels(0).expect("preload qwen4 kernels");

        let n = 4usize;
        let d = 128usize;
        let h_q = 4usize;
        let h_kv = 2usize;
        let n_kv = 128usize;
        let block_size = 4usize;
        let n_blocks = n_kv / block_size;
        let max_sel = 16usize;

        let d_logits = f.upload_f32(&vec![0.1f32; n * n]);
        let d_hres = f.alloc(n * n * 4);
        let d_hpre = f.upload_f32(&[0.25f32; 4]);
        let d_hpost = f.upload_f32(&[1.0f32; 4]);
        let d_streams_in = f.upload_f32(&vec![0.5f32; n * d]);
        let d_xin = f.alloc(d * 4);
        let d_streams_out = f.alloc(n * d * 4);

        let d_q = f.upload_f32(&vec![0.25f32; h_q * d]);
        let d_qidx = f.upload_f32(&vec![0.25f32; d]);
        let d_k = f.upload_f32(&vec![0.25f32; n_kv * h_kv * d]);
        let d_v = f.upload_f32(&vec![0.5f32; n_kv * h_kv * d]);
        let d_kblk = f.alloc(n_blocks * d * 4);
        let d_qpos = f.upload_i32(&[(n_kv - 1) as i32]);
        let d_scores = f.alloc(n_blocks * 4);
        let d_sel = f.alloc(max_sel * 4);
        let d_cnt = f.alloc(4);
        let d_attn = f.alloc(h_q * d * 4);

        let stream = cuda::create_non_blocking_stream().expect("create stream");
        cuda::begin_stream_capture(stream, cuda::CUDA_STREAM_CAPTURE_MODE_THREAD_LOCAL)
            .expect("begin capture");
        assert_eq!(try_mhc_sinkhorn_f32(d_logits.ptr(), d_hres.ptr(), n, 1, 20, 1e-6, stream), 0);
        assert_eq!(try_mhc_pre_mix_f32(d_streams_in.ptr(), d_hpre.ptr(), d_xin.ptr(), d, n, 1, false, stream), 0);
        assert_eq!(
            try_qsa_update_block_keys_f32(
                QsaKvFormat::F32,
                d_k.ptr(),
                d_kblk.ptr(),
                d,
                h_kv,
                n_kv,
                block_size,
                0,
                n_blocks,
                h_kv * d * 4,
                d * 4,
                stream,
            ),
            0
        );
        assert_eq!(
            try_qsa_score_blocks_f32(
                d_qidx.ptr(),
                d_kblk.ptr(),
                d_qpos.ptr(),
                null(),
                d_scores.ptr(),
                d,
                1,
                n_blocks,
                block_size,
                1.0 / (d as f32).sqrt(),
                stream,
            ),
            0
        );
        assert_eq!(
            try_qsa_select_blocks_i32(
                d_scores.ptr(),
                d_qpos.ptr(),
                null(),
                d_sel.ptr(),
                d_cnt.ptr(),
                1,
                n_blocks,
                block_size,
                2,
                8,
                6,
                max_sel,
                stream,
            ),
            0
        );
        assert_eq!(
            try_qsa_fattn_sparse(
                QsaKvFormat::F32,
                d_q.ptr(),
                d_k.ptr(),
                d_v.ptr(),
                d_sel.ptr(),
                d_cnt.ptr(),
                d_qpos.ptr(),
                null(),
                d_attn.ptr(),
                d,
                h_q,
                h_kv,
                1,
                n_kv,
                block_size,
                max_sel,
                1.0 / (d as f32).sqrt(),
                d * 4,
                h_q * d * 4,
                h_kv * d * 4,
                d * 4,
                h_kv * d * 4,
                d * 4,
                stream,
            ),
            0
        );
        assert_eq!(
            try_mhc_post_scatter_f32(
                d_streams_in.ptr(),
                d_xin.ptr(),
                d_hres.ptr(),
                d_hpost.ptr(),
                d_streams_out.ptr(),
                d,
                n,
                1,
                false,
                stream,
            ),
            0
        );
        let graph_exec = cuda::end_stream_capture(stream)
            .expect("end capture")
            .instantiate()
            .expect("instantiate graph");
        graph_exec.launch(stream).expect("replay graph");
        cuda::synchronize_stream(stream).expect("sync stream");
        let attn_out = d_attn.read_f32(h_q * d);
        assert!(attn_out.iter().all(|&v| (v - 0.5).abs() < 1e-4));
        drop(graph_exec);
        cuda::destroy_stream(stream).expect("destroy stream");
    }
}
