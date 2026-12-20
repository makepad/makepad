//! Graph-capturable MiniMax Sparse Attention (MSA) kernels (`kernels/splash/llm_msa.splash`):
//! offline PTX emission checks for sm_89 and sm_120 (zero `.local` spills),
//! plus (Linux/Windows with a CUDA driver) live GPU parity against CPU
//! references for 64Q/4KV GQA, partial RoPE 0.5 + YaRN, F32 & F16 KV caches,
//! dense-vs-sparse block selection, and CUDA Graph capture with zero host syncs.
use makepad_ai_cuda::ptx_library::Library;
use makepad_ai_cuda::splash_llm_msa::{
    msa_max_selected_blocks, msa_specs, msa_yarn_corr_dims, MSA_SPLASH_SOURCES,
};
use makepad_script::shader_ir_compute::PtxArch;

fn ptx_of(lib: &mut Library, name: &str, arch: PtxArch, consts: &[(&'static str, u32)]) -> String {
    let compiled = lib
        .compile_constants(name, arch, consts)
        .unwrap_or_else(|e| panic!("{name} {consts:?} {arch:?}: {e}"));
    compiled.code.as_text().unwrap().to_string()
}

fn has_local(ptx: &str) -> bool {
    ptx.contains(".local ") || ptx.contains("ld.local") || ptx.contains("st.local")
}

#[test]
fn emit_all_msa_kernels_clean_ptx() {
    let mut lib = Library::new(MSA_SPLASH_SOURCES).unwrap();
    let names = lib.names();
    assert_eq!(names.len(), 5, "expected 5 MSA kernels, got {names:?}");
    for arch in [PtxArch::Sm89, PtxArch::Sm120] {
        for name in &names {
            let ptx = ptx_of(&mut lib, name, arch, &[]);
            assert!(!has_local(&ptx), "{name} {arch:?} uses .local memory");
        }
        for key in msa_specs() {
            let ptx = ptx_of(&mut lib, key.name, arch, key.constants());
            let what = format!("{} {:?} {arch:?}", key.name, key.constants());
            assert!(!has_local(&ptx), "{what} uses .local memory");
            assert!(ptx.contains(".entry "), "{what}: missing PTX entry");
        }
    }
}

#[test]
fn msa_helper_bounds_and_yarn_dims_are_sane() {
    assert_eq!(msa_max_selected_blocks(0, 4, 64, 2048, 4096), 0);
    // 4 sink + 64 top-k + (2048/64 + 1 = 33) local = 101 >= ceil(4096/64) = 64.
    assert_eq!(msa_max_selected_blocks(64, 4, 64, 2048, 4096), 101);
    let (c0, c1) = msa_yarn_corr_dims(64, 32768, 10_000_000.0, 32.0, 1.0);
    assert!(c0 >= 0.0 && c1 >= c0 && c1 <= 63.0, "c0={c0} c1={c1}");
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
mod live {
    use makepad_ai_cuda::ptx_driver::{CUdeviceptr, PtxDevice};
    use makepad_ai_cuda::splash_llm_msa::{
        msa_max_selected_blocks, msa_yarn_corr_dims, preload_llm_msa_kernels,
        try_msa_block_scores_f32, try_msa_partial_rope_f32, try_msa_pool_k_blocks,
        try_msa_select_blocks_topk_f32, try_msa_sparse_attn,
    };
    use makepad_ai_loader::quant::{f16_to_f32, f32_to_f16};
    use std::ffi::c_void;
    use std::ptr::null_mut;
    use std::sync::{Arc, Mutex, MutexGuard};

    static SERIAL: Mutex<()> = Mutex::new(());

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u32 {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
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
        fn try_new() -> Option<Self> {
            let guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
            let device = match PtxDevice::primary(0) {
                Ok(dev) => dev,
                Err(err) => {
                    if cfg!(feature = "cuda") {
                        panic!("CUDA driver required when --features cuda is enabled: {err}");
                    }
                    return None;
                }
            };
            device.make_current().unwrap();
            Some(Self { device, _serial: guard })
        }

        fn alloc(&self, bytes: usize) -> DevBuf {
            let size = bytes.max(16);
            let addr = self.device.alloc(size).unwrap();
            self.device.memset_u8(addr, 0, size, null_mut()).unwrap();
            DevBuf { device: self.device.clone(), addr }
        }

        fn upload_bytes(&self, bytes: &[u8]) -> DevBuf {
            let size = bytes.len().max(16);
            let addr = self.device.alloc(size).unwrap();
            if !bytes.is_empty() {
                self.device.upload(addr, bytes, null_mut()).unwrap();
            }
            DevBuf { device: self.device.clone(), addr }
        }

        fn upload_f32(&self, v: &[f32]) -> DevBuf {
            let bytes: Vec<u8> = v.iter().flat_map(|x| x.to_le_bytes()).collect();
            self.upload_bytes(&bytes)
        }

        fn upload_f16(&self, v: &[f32]) -> (DevBuf, Vec<f32>) {
            let mut halfs = Vec::with_capacity(v.len() * 2);
            let mut rounded = Vec::with_capacity(v.len());
            for &x in v {
                let h = f32_to_f16(x);
                halfs.extend_from_slice(&h.to_le_bytes());
                rounded.push(f16_to_f32(h));
            }
            (self.upload_bytes(&halfs), rounded)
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
            self.device.download(&mut bytes, self.addr, null_mut()).unwrap();
            bytes.chunks_exact(4).map(|c| f32::from_le_bytes(c.try_into().unwrap())).collect()
        }

        fn read_i32(&self, n: usize) -> Vec<i32> {
            let mut bytes = vec![0u8; n * 4];
            self.device.download(&mut bytes, self.addr, null_mut()).unwrap();
            bytes.chunks_exact(4).map(|c| i32::from_le_bytes(c.try_into().unwrap())).collect()
        }

        fn read_u32(&self, n: usize) -> Vec<u32> {
            let mut bytes = vec![0u8; n * 4];
            self.device.download(&mut bytes, self.addr, null_mut()).unwrap();
            bytes.chunks_exact(4).map(|c| u32::from_le_bytes(c.try_into().unwrap())).collect()
        }
    }

    impl Drop for DevBuf {
        fn drop(&mut self) {
            let _ = self.device.free(self.addr);
        }
    }

    fn assert_close(label: &str, got: &[f32], want: &[f32], tol: f32) {
        assert_eq!(got.len(), want.len(), "{label}: len mismatch");
        let mut max_err = 0.0f32;
        for (i, (&g, &w)) in got.iter().zip(want).enumerate() {
            assert!(g.is_finite(), "{label}[{i}]: non-finite {g} (want {w})");
            max_err = max_err.max((g - w).abs());
        }
        assert!(max_err <= tol, "{label}: max_err={max_err:.6} > tol={tol:.6}");
    }

    fn cpu_partial_rope(
        src: &[f32],
        positions: &[i32],
        n_head: usize,
        head_dim: usize,
        rope_dim: usize,
        n_ctx_orig: u32,
        freq_base: f32,
        freq_scale: f32,
        ext_factor: f32,
        attn_factor: f32,
        beta_fast: f32,
        beta_slow: f32,
    ) -> Vec<f32> {
        let n_q = positions.len();
        let half = rope_dim / 2;
        let (corr0, corr1) = if ext_factor != 0.0 {
            msa_yarn_corr_dims(rope_dim as u32, n_ctx_orig, freq_base, beta_fast, beta_slow)
        } else {
            (0.0, 0.0)
        };
        let mut dst = src.to_vec();
        for tok in 0..n_q {
            let theta_base = positions[tok] as f32;
            for h in 0..n_head {
                let base = (tok * n_head + h) * head_dim;
                for ic in 0..half {
                    let i0 = (ic * 2) as f32;
                    let theta_extrap = theta_base * freq_base.powf(-i0 / rope_dim as f32);
                    let mut mscale = attn_factor;
                    let mut theta = freq_scale * theta_extrap;
                    if ext_factor != 0.0 {
                        let y = (ic as f32 - corr0) / (corr1 - corr0).max(0.001);
                        let ramp = (1.0 - y.clamp(0.0, 1.0)) * ext_factor;
                        theta = theta * (1.0 - ramp) + theta_extrap * ramp;
                        mscale *= 1.0 + 0.1 * (1.0 / freq_scale).ln();
                    }
                    let cos_t = theta.cos() * mscale;
                    let sin_t = theta.sin() * mscale;
                    let x0 = src[base + ic];
                    let x1 = src[base + ic + half];
                    dst[base + ic] = x0 * cos_t - x1 * sin_t;
                    dst[base + ic + half] = x0 * sin_t + x1 * cos_t;
                }
            }
        }
        dst
    }

    fn cpu_pool_k(
        k: &[f32],
        n_head_kv: usize,
        seq_len: usize,
        head_dim: usize,
        block_size: usize,
    ) -> Vec<f32> {
        let n_blocks = seq_len.div_ceil(block_size);
        let mut out = vec![0.0f32; n_head_kv * n_blocks * head_dim];
        for kvh in 0..n_head_kv {
            for b in 0..n_blocks {
                let t0 = b * block_size;
                let t1 = (t0 + block_size).min(seq_len);
                let inv = 1.0 / (t1 - t0) as f32;
                for d in 0..head_dim {
                    let mut sum = 0.0f32;
                    for t in t0..t1 {
                        sum += k[(kvh * seq_len + t) * head_dim + d];
                    }
                    out[(kvh * n_blocks + b) * head_dim + d] = sum * inv;
                }
            }
        }
        out
    }

    #[allow(clippy::too_many_arguments)]
    fn cpu_msa_select_and_attend(
        q: &[f32],
        k: &[f32],
        v: &[f32],
        k_sum: &[f32],
        q_pos: &[i32],
        n_head: usize,
        n_head_kv: usize,
        head_dim: usize,
        seq_len: usize,
        block_size: usize,
        sink_blocks: usize,
        top_k_blocks: usize,
        local_window: usize,
        dense_threshold: usize,
        max_sel: usize,
        attn_scale: f32,
    ) -> (Vec<f32>, Vec<i32>, Vec<u32>, Vec<f32>) {
        let n_q = q_pos.len();
        let gqa = n_head / n_head_kv;
        let n_blocks = seq_len.div_ceil(block_size);
        let mut scores = vec![f32::NEG_INFINITY; n_q * n_head_kv * n_blocks];
        let mut sel = vec![-1i32; n_q * n_head_kv * max_sel];
        let mut cnt = vec![0u32; n_q * n_head_kv];
        let mut out = vec![0.0f32; n_q * n_head * head_dim];

        for tok in 0..n_q {
            let pos = q_pos[tok].max(0) as usize;
            let n_valid = ((pos / block_size) + 1).min(n_blocks);
            for kvh in 0..n_head_kv {
                let mut q_mean = vec![0.0f32; head_dim];
                for g in 0..gqa {
                    let q_base = (tok * n_head + kvh * gqa + g) * head_dim;
                    for d in 0..head_dim {
                        q_mean[d] += q[q_base + d];
                    }
                }
                for qm in &mut q_mean {
                    *qm /= gqa as f32;
                }
                let sc_base = (tok * n_head_kv + kvh) * n_blocks;
                for b in 0..n_valid {
                    let s_base = (kvh * n_blocks + b) * head_dim;
                    let mut dot = 0.0f32;
                    for d in 0..head_dim {
                        dot += q_mean[d] * k_sum[s_base + d];
                    }
                    scores[sc_base + b] = dot * attn_scale;
                }

                let sink_end = sink_blocks.min(n_valid);
                let local_tok_start = if local_window > 0 && pos + 1 > local_window {
                    pos + 1 - local_window
                } else {
                    0
                };
                let mut local_start = if local_window == 0 {
                    n_valid
                } else {
                    local_tok_start / block_size
                };
                local_start = local_start.clamp(sink_end, n_valid);
                let middle_count = local_start - sink_end;
                let local_count = n_valid - local_start;

                let sel_base = (tok * n_head_kv + kvh) * max_sel;
                let chosen: Vec<usize> = if ((pos + 1) <= dense_threshold || middle_count <= top_k_blocks)
                    && n_valid <= max_sel
                {
                    (0..n_valid).collect()
                } else {
                    let eff_sink = sink_end.min(max_sel);
                    let rem = max_sel - eff_sink;
                    let eff_local = local_count.min(rem);
                    let k_budget = top_k_blocks.min(middle_count).min(rem - eff_local);
                    let mut mid: Vec<usize> = (sink_end..local_start).collect();
                    mid.sort_by(|&a, &b| {
                        scores[sc_base + b]
                            .total_cmp(&scores[sc_base + a])
                            .then_with(|| a.cmp(&b))
                    });
                    let mut blocks = Vec::with_capacity(eff_sink + k_budget + eff_local);
                    blocks.extend(0..eff_sink);
                    blocks.extend(mid.into_iter().take(k_budget));
                    blocks.extend((n_valid - eff_local)..n_valid);
                    blocks
                };
                for (i, &b) in chosen.iter().enumerate() {
                    sel[sel_base + i] = b as i32;
                }
                cnt[tok * n_head_kv + kvh] = chosen.len() as u32;

                let max_tok_excl = (pos + 1).min(seq_len);
                for g in 0..gqa {
                    let h = kvh * gqa + g;
                    let q_base = (tok * n_head + h) * head_dim;
                    let mut mx = f32::NEG_INFINITY;
                    let mut sm = 0.0f32;
                    let mut acc = vec![0.0f32; head_dim];
                    for &b in &chosen {
                        let t0 = b * block_size;
                        let t1 = (t0 + block_size).min(max_tok_excl);
                        for t in t0..t1 {
                            let k_base = (kvh * seq_len + t) * head_dim;
                            let mut dot = 0.0f32;
                            for d in 0..head_dim {
                                dot += q[q_base + d] * k[k_base + d];
                            }
                            let s = dot * attn_scale;
                            let m_new = mx.max(s);
                            let alpha = (mx - m_new).exp();
                            let w = (s - m_new).exp();
                            sm = sm * alpha + w;
                            mx = m_new;
                            let v_base = (kvh * seq_len + t) * head_dim;
                            for d in 0..head_dim {
                                acc[d] = acc[d] * alpha + w * v[v_base + d];
                            }
                        }
                    }
                    let inv = if sm > 0.0 { 1.0 / sm } else { 0.0 };
                    let o_base = (tok * n_head + h) * head_dim;
                    for d in 0..head_dim {
                        out[o_base + d] = acc[d] * inv;
                    }
                }
            }
        }
        (scores, sel, cnt, out)
    }

    #[test]
    fn live_msa_partial_rope_and_gqa_64q_4kv_parity() {
        let Some(f) = Fixture::try_new() else {
            return;
        };
        preload_llm_msa_kernels(0).expect("preload MSA kernels");

        let mut rng = Rng(0x2026_1213_0007_CAFE);
        let n_head = 64usize;
        let n_head_kv = 4usize;
        let head_dim = 128usize;
        let rope_dim = 64usize; // 0.5 partial rotary factor
        let block_size = 16usize;
        let seq_len = 256usize;
        let n_blocks = seq_len.div_ceil(block_size);
        let n_q = 2usize;
        let q_pos = vec![120i32, 255i32];
        let attn_scale = 1.0 / (head_dim as f32).sqrt();

        // 1. Partial RoPE 0.5 + YaRN 1M scaling parity (standard positions + 1M context).
        let rope_pos = vec![120i32, 4096i32];
        let q_in: Vec<f32> = (0..n_q * n_head * head_dim).map(|_| rng.unit()).collect();
        let d_q = f.upload_f32(&q_in);
        let d_rpos = f.upload_i32(&rope_pos);
        assert_eq!(
            unsafe {
                try_msa_partial_rope_f32(
                    d_q.ptr() as *const f32,
                    d_rpos.ptr() as *const i32,
                    d_q.ptr() as *mut f32, // in-place check!
                    head_dim as i32,
                    rope_dim as i32,
                    n_head as i32,
                    n_q as i32,
                    32768,
                    10_000_000.0,
                    0.03125, // 1/32 YaRN 1M scale
                    1.0,
                    1.0,
                    32.0,
                    1.0,
                    head_dim * 4,
                    n_head * head_dim * 4,
                    head_dim * 4,
                    n_head * head_dim * 4,
                    null_mut(),
                )
            },
            0
        );
        let q_roped_gpu = d_q.read_f32(q_in.len());
        let q_roped_cpu = cpu_partial_rope(
            &q_in,
            &rope_pos,
            n_head,
            head_dim,
            rope_dim,
            32768,
            10_000_000.0,
            0.03125,
            1.0,
            1.0,
            32.0,
            1.0,
        );
        // At pos = 120 (tok 0): < 2e-5; at pos = 4096 (tok 1): < 5e-4 (f32 powf ULP * 4096).
        assert_close(
            "partial_rope_0.5_yarn_pos120",
            &q_roped_gpu[..n_head * head_dim],
            &q_roped_cpu[..n_head * head_dim],
            2e-5,
        );
        assert_close(
            "partial_rope_0.5_yarn_pos4096",
            &q_roped_gpu[n_head * head_dim..],
            &q_roped_cpu[n_head * head_dim..],
            5e-4,
        );
        // Unrotated tail [64..128) must be bit-identical!
        for tok in 0..n_q {
            for h in 0..n_head {
                let base = (tok * n_head + h) * head_dim;
                assert_eq!(
                    &q_roped_gpu[base + rope_dim..base + head_dim],
                    &q_in[base + rope_dim..base + head_dim]
                );
            }
        }
        // Verify 1M-context position (pos = 1_048_500): Cody-Waite 2*pi reduction keeps
        // ic = 0 exact to < 1e-4, preserves rotation norm, and leaves tail untouched.
        let d_q_1m = f.upload_f32(&q_in[..n_head * head_dim]);
        let d_pos_1m = f.upload_i32(&[1_048_500i32]);
        assert_eq!(
            unsafe {
                try_msa_partial_rope_f32(
                    d_q_1m.ptr() as *const f32,
                    d_pos_1m.ptr() as *const i32,
                    d_q_1m.ptr() as *mut f32,
                    head_dim as i32,
                    rope_dim as i32,
                    n_head as i32,
                    1,
                    32768,
                    10_000_000.0,
                    0.03125,
                    1.0,
                    1.0,
                    32.0,
                    1.0,
                    head_dim * 4,
                    n_head * head_dim * 4,
                    head_dim * 4,
                    n_head * head_dim * 4,
                    null_mut(),
                )
            },
            0
        );
        let q_1m_gpu = d_q_1m.read_f32(n_head * head_dim);
        let mscale = 1.0 + 0.1 * (32.0f32).ln();
        let (s0, c0) = (1_048_500.0f64).sin_cos();
        for h in 0..n_head {
            let base = h * head_dim;
            let x0 = q_in[base];
            let x1 = q_in[base + rope_dim / 2];
            let want0 = (f64::from(x0) * c0 - f64::from(x1) * s0) as f32 * mscale;
            let want1 = (f64::from(x0) * s0 + f64::from(x1) * c0) as f32 * mscale;
            assert!(
                (q_1m_gpu[base] - want0).abs() < 2e-4 && (q_1m_gpu[base + rope_dim / 2] - want1).abs() < 2e-4,
                "1M-context Cody-Waite RoPE ic=0 mismatch on head {h}"
            );
            // Every rotated pair must preserve L2 norm scaled by mscale.
            for ic in 0..(rope_dim / 2) {
                let a = q_in[base + ic];
                let b = q_in[base + ic + rope_dim / 2];
                let ga = q_1m_gpu[base + ic];
                let gb = q_1m_gpu[base + ic + rope_dim / 2];
                let want_n = (a * a + b * b).sqrt() * mscale;
                let got_n = (ga * ga + gb * gb).sqrt();
                assert!((got_n - want_n).abs() < 2e-4, "1M norm drift h={h} ic={ic}");
            }
            assert_eq!(
                &q_1m_gpu[base + rope_dim..base + head_dim],
                &q_in[base + rope_dim..base + head_dim]
            );
        }

        // 2. End-to-end MSA pipeline parity (both F32 & F16 KV, both dense bypass & sparse top-k).
        let k_raw: Vec<f32> = (0..n_head_kv * seq_len * head_dim).map(|_| rng.unit() * 0.5).collect();
        let v_raw: Vec<f32> = (0..n_head_kv * seq_len * head_dim).map(|_| rng.unit() * 0.5).collect();
        let d_q_attn = f.upload_f32(&q_roped_cpu);
        let d_pos = f.upload_i32(&q_pos);

        for (kv_f16, dense_threshold, top_k_blocks) in [
            (false, 512usize, 4usize), // dense bypass (all 16 blocks)
            (false, 64usize, 3usize),  // sparse: 2 sink + 3 top-k + local window
            (true, 64usize, 3usize),   // F16 KV sparse
        ] {
            let sink_blocks = 2usize;
            let local_window = 32usize;
            let max_sel =
                msa_max_selected_blocks(block_size, sink_blocks, top_k_blocks, local_window, dense_threshold);

            let (d_k, k_ref) = if kv_f16 {
                f.upload_f16(&k_raw)
            } else {
                (f.upload_f32(&k_raw), k_raw.clone())
            };
            let (d_v, v_ref) = if kv_f16 {
                f.upload_f16(&v_raw)
            } else {
                (f.upload_f32(&v_raw), v_raw.clone())
            };
            let kv_elem = if kv_f16 { 2 } else { 4 };

            let d_sum = f.alloc(n_head_kv * n_blocks * head_dim * 4);
            let d_scores = f.alloc(n_q * n_head_kv * n_blocks * 4);
            let d_sel = f.alloc(n_q * n_head_kv * max_sel * 4);
            let d_cnt = f.alloc(n_q * n_head_kv * 4);
            let d_out = f.alloc(n_q * n_head * head_dim * 4);

            assert_eq!(
                unsafe {
                    try_msa_pool_k_blocks(
                        d_k.ptr(),
                        d_sum.ptr() as *mut f32,
                        head_dim as i32,
                        n_head_kv as i32,
                        block_size as i32,
                        seq_len as i32,
                        0,
                        n_blocks as i32,
                        kv_f16,
                        head_dim * kv_elem,
                        seq_len * head_dim * kv_elem,
                        head_dim * 4,
                        n_blocks * head_dim * 4,
                        null_mut(),
                    )
                },
                0
            );
            assert_eq!(
                unsafe {
                    try_msa_block_scores_f32(
                        d_q_attn.ptr() as *const f32,
                        d_sum.ptr() as *const f32,
                        d_pos.ptr() as *const i32,
                        d_scores.ptr() as *mut f32,
                        head_dim as i32,
                        n_head as i32,
                        n_head_kv as i32,
                        n_q as i32,
                        n_blocks as i32,
                        block_size as i32,
                        attn_scale,
                        head_dim * 4,
                        n_head * head_dim * 4,
                        head_dim * 4,
                        n_blocks * head_dim * 4,
                        n_blocks * 4,
                        n_head_kv * n_blocks * 4,
                        null_mut(),
                    )
                },
                0
            );
            assert_eq!(
                unsafe {
                    try_msa_select_blocks_topk_f32(
                        d_scores.ptr() as *const f32,
                        d_pos.ptr() as *const i32,
                        d_sel.ptr() as *mut i32,
                        d_cnt.ptr() as *mut u32,
                        n_head_kv as i32,
                        n_q as i32,
                        n_blocks as i32,
                        block_size as i32,
                        sink_blocks as i32,
                        top_k_blocks as i32,
                        local_window as i32,
                        dense_threshold as i32,
                        max_sel as i32,
                        n_blocks * 4,
                        n_head_kv * n_blocks * 4,
                        max_sel * 4,
                        n_head_kv * max_sel * 4,
                        n_head_kv * 4,
                        null_mut(),
                    )
                },
                0
            );
            assert_eq!(
                unsafe {
                    try_msa_sparse_attn(
                        d_q_attn.ptr() as *const f32,
                        d_k.ptr(),
                        d_v.ptr(),
                        d_pos.ptr() as *const i32,
                        d_sel.ptr() as *const i32,
                        d_cnt.ptr() as *const u32,
                        d_out.ptr() as *mut f32,
                        head_dim as i32,
                        n_head as i32,
                        n_head_kv as i32,
                        n_q as i32,
                        block_size as i32,
                        seq_len as i32,
                        attn_scale,
                        kv_f16,
                        head_dim * 4,
                        n_head * head_dim * 4,
                        head_dim * kv_elem,
                        seq_len * head_dim * kv_elem,
                        head_dim * kv_elem,
                        seq_len * head_dim * kv_elem,
                        max_sel * 4,
                        n_head_kv * max_sel * 4,
                        n_head_kv * 4,
                        head_dim * 4,
                        n_head * head_dim * 4,
                        null_mut(),
                    )
                },
                0
            );

            let want_sum = cpu_pool_k(&k_ref, n_head_kv, seq_len, head_dim, block_size);
            let (_want_scores, want_sel, want_cnt, want_out) = cpu_msa_select_and_attend(
                &q_roped_cpu,
                &k_ref,
                &v_ref,
                &want_sum,
                &q_pos,
                n_head,
                n_head_kv,
                head_dim,
                seq_len,
                block_size,
                sink_blocks,
                top_k_blocks,
                local_window,
                dense_threshold,
                max_sel,
                attn_scale,
            );
            assert_close("msa_pool_k", &d_sum.read_f32(want_sum.len()), &want_sum, 1e-5);
            assert_eq!(d_cnt.read_u32(want_cnt.len()), want_cnt, "selected counts");
            assert_eq!(d_sel.read_i32(want_sel.len()), want_sel, "selected blocks");
            assert_close(
                &format!("msa_sparse_attn kv_f16={kv_f16} dense_thr={dense_threshold}"),
                &d_out.read_f32(want_out.len()),
                &want_out,
                1e-4,
            );
        }
    }

    #[cfg(makepad_ai_cuda_kernels)]
    #[test]
    fn live_msa_cuda_graph_capture_zero_host_syncs() {
        use makepad_ai_cuda::driver as cuda;
        let Some(f) = Fixture::try_new() else {
            return;
        };
        preload_llm_msa_kernels(0).expect("preload MSA kernels");

        let mut rng = Rng(0xABCD_EF01_2345_6789);
        let n_head = 16usize;
        let n_head_kv = 2usize;
        let head_dim = 128usize;
        let block_size = 16usize;
        let seq_len = 192usize;
        let n_blocks = seq_len / block_size;
        let sink_blocks = 1usize;
        let top_k_blocks = 3usize;
        let local_window = 32usize;
        let dense_threshold = 64usize;
        let max_sel =
            msa_max_selected_blocks(block_size, sink_blocks, top_k_blocks, local_window, dense_threshold);
        let attn_scale = 1.0 / (head_dim as f32).sqrt();

        let d_q = f.alloc(n_head * head_dim * 4);
        let d_k = f.alloc(n_head_kv * seq_len * head_dim * 4);
        let d_v = f.alloc(n_head_kv * seq_len * head_dim * 4);
        let d_pos = f.upload_i32(&[(seq_len - 1) as i32]);
        let d_sum = f.alloc(n_head_kv * n_blocks * head_dim * 4);
        let d_scores = f.alloc(n_head_kv * n_blocks * 4);
        let d_sel = f.alloc(n_head_kv * max_sel * 4);
        let d_cnt = f.alloc(n_head_kv * 4);
        let d_out = f.alloc(n_head * head_dim * 4);

        let stream = cuda::create_non_blocking_stream().expect("create stream");
        cuda::begin_stream_capture(stream, cuda::CUDA_STREAM_CAPTURE_MODE_THREAD_LOCAL)
            .expect("begin capture");
        assert_eq!(
            unsafe {
                try_msa_pool_k_blocks(
                    d_k.ptr(),
                    d_sum.ptr() as *mut f32,
                    head_dim as i32,
                    n_head_kv as i32,
                    block_size as i32,
                    seq_len as i32,
                    0,
                    n_blocks as i32,
                    false,
                    head_dim * 4,
                    seq_len * head_dim * 4,
                    head_dim * 4,
                    n_blocks * head_dim * 4,
                    stream,
                )
            },
            0
        );
        assert_eq!(
            unsafe {
                try_msa_block_scores_f32(
                    d_q.ptr() as *const f32,
                    d_sum.ptr() as *const f32,
                    d_pos.ptr() as *const i32,
                    d_scores.ptr() as *mut f32,
                    head_dim as i32,
                    n_head as i32,
                    n_head_kv as i32,
                    1,
                    n_blocks as i32,
                    block_size as i32,
                    attn_scale,
                    head_dim * 4,
                    n_head * head_dim * 4,
                    head_dim * 4,
                    n_blocks * head_dim * 4,
                    n_blocks * 4,
                    n_head_kv * n_blocks * 4,
                    stream,
                )
            },
            0
        );
        assert_eq!(
            unsafe {
                try_msa_select_blocks_topk_f32(
                    d_scores.ptr() as *const f32,
                    d_pos.ptr() as *const i32,
                    d_sel.ptr() as *mut i32,
                    d_cnt.ptr() as *mut u32,
                    n_head_kv as i32,
                    1,
                    n_blocks as i32,
                    block_size as i32,
                    sink_blocks as i32,
                    top_k_blocks as i32,
                    local_window as i32,
                    dense_threshold as i32,
                    max_sel as i32,
                    n_blocks * 4,
                    n_head_kv * n_blocks * 4,
                    max_sel * 4,
                    n_head_kv * max_sel * 4,
                    n_head_kv * 4,
                    stream,
                )
            },
            0
        );
        assert_eq!(
            unsafe {
                try_msa_sparse_attn(
                    d_q.ptr() as *const f32,
                    d_k.ptr(),
                    d_v.ptr(),
                    d_pos.ptr() as *const i32,
                    d_sel.ptr() as *const i32,
                    d_cnt.ptr() as *const u32,
                    d_out.ptr() as *mut f32,
                    head_dim as i32,
                    n_head as i32,
                    n_head_kv as i32,
                    1,
                    block_size as i32,
                    seq_len as i32,
                    attn_scale,
                    false,
                    head_dim * 4,
                    n_head * head_dim * 4,
                    head_dim * 4,
                    seq_len * head_dim * 4,
                    head_dim * 4,
                    seq_len * head_dim * 4,
                    max_sel * 4,
                    n_head_kv * max_sel * 4,
                    n_head_kv * 4,
                    head_dim * 4,
                    n_head * head_dim * 4,
                    stream,
                )
            },
            0
        );
        let graph_exec = cuda::end_stream_capture(stream)
            .expect("end capture")
            .instantiate()
            .expect("instantiate graph");

        for replay in 0..2 {
            let q: Vec<f32> = (0..n_head * head_dim).map(|_| rng.unit()).collect();
            let k: Vec<f32> = (0..n_head_kv * seq_len * head_dim).map(|_| rng.unit() * 0.5).collect();
            let v: Vec<f32> = (0..n_head_kv * seq_len * head_dim).map(|_| rng.unit() * 0.5).collect();
            let q_bytes: Vec<u8> = q.iter().flat_map(|x| x.to_le_bytes()).collect();
            let k_bytes: Vec<u8> = k.iter().flat_map(|x| x.to_le_bytes()).collect();
            let v_bytes: Vec<u8> = v.iter().flat_map(|x| x.to_le_bytes()).collect();
            f.device.upload(d_q.addr, &q_bytes, stream).unwrap();
            f.device.upload(d_k.addr, &k_bytes, stream).unwrap();
            f.device.upload(d_v.addr, &v_bytes, stream).unwrap();
            graph_exec.launch(stream).expect("graph replay");
            cuda::synchronize_stream(stream).expect("sync");

            let want_sum = cpu_pool_k(&k, n_head_kv, seq_len, head_dim, block_size);
            let (_, _, _, want_out) = cpu_msa_select_and_attend(
                &q,
                &k,
                &v,
                &want_sum,
                &[(seq_len - 1) as i32],
                n_head,
                n_head_kv,
                head_dim,
                seq_len,
                block_size,
                sink_blocks,
                top_k_blocks,
                local_window,
                dense_threshold,
                max_sel,
                attn_scale,
            );
            assert_close(
                &format!("msa graph replay {replay}"),
                &d_out.read_f32(want_out.len()),
                &want_out,
                1e-4,
            );
        }
        drop(graph_exec);
        cuda::destroy_stream(stream).expect("destroy stream");
    }
}
