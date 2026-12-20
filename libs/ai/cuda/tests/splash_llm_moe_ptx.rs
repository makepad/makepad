//! Graph-capturable Splash MoE kernels (`kernels/splash/llm_moe.splash`):
//! offline PTX emission checks for sm_89 and sm_120 (zero `.local` spills),
//! then (Linux/Windows with a CUDA driver) live GPU parity against CPU
//! references across m in {1, 2, 4, 8, 16, 64, 128} and full CUDA Graph capture
//! with zero host syncs.
use makepad_ai_cuda::ptx_library::Library;
use makepad_ai_cuda::splash_llm_moe::{moe_specs, MOE_SPLASH_SOURCES};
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
fn emit_all_moe_kernels_clean_ptx() {
    let mut lib = Library::new(MOE_SPLASH_SOURCES).unwrap();
    let names = lib.names();
    assert!(!names.is_empty());
    for arch in [PtxArch::Sm89, PtxArch::Sm120] {
        for name in &names {
            let ptx = ptx_of(&mut lib, name, arch, &[]);
            assert!(!has_local(&ptx), "{name} {arch:?} uses .local memory");
        }
        for key in moe_specs() {
            let ptx = ptx_of(&mut lib, key.name, arch, key.constants());
            let what = format!("{} {:?} {arch:?}", key.name, key.constants());
            assert!(!has_local(&ptx), "{what} uses .local memory");
            if key.name == "moe_grouped_gemm_mma_f8e4m3" {
                let ops = ptx.matches("mma.sync.aligned.m16n8k32.row.col.f32.e4m3.e4m3.f32").count();
                assert_eq!(ops, if key.constants().contains(&("fuse_swiglu", 1)) { 2 } else { 1 }, "{what}");
                assert!(ptx.contains("cvt.rn.satfinite.e4m3x2.f32"), "{what}");
                assert!(!ptx.contains("cvt.rn.f16x2.e4m3x2"), "{what}: unpacked scalar weights");
            }
            let is_quant_moe = (key.name.starts_with("mul_mat_id_mmvq_")
                || key.name.starts_with("moe_grouped_gemm_"))
                && !key.name.ends_with("_f8e4m3")
                && !key.name.ends_with("_bf16")
                && !key.name.ends_with("_f16")
                && !key.name.ends_with("_f32");
            if is_quant_moe {
                assert!(ptx.contains("dp4a.s32.s32"), "{what}: missing dp4a");
                if key.name.ends_with("_iq4xs") || key.name.ends_with("_iq4nl") {
                    assert!(ptx.contains("prmt.b32"), "{what}: missing prmt");
                }
            }
            if key.constants().contains(&("fuse_swiglu", 0)) {
                assert!(!ptx.contains("ex2.approx.f32"), "{what}: unfused kernel computes exp");
            }
        }
        let grp = ptx_of(&mut lib, "moe_group_tokens", arch, &[]);
        assert!(
            grp.contains("atom.shared.add.u32") || grp.contains("red.shared.add.u32"),
            "moe_group_tokens {arch:?}: missing shared histogram atomic"
        );
    }
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
mod live {
    use makepad_ai_cuda::ptx_driver::{CUdeviceptr, PtxDevice};
    use makepad_ai_cuda::splash_llm::decode::IQ3S_GRID;
    use makepad_ai_cuda::splash_llm_moe::{
        moe_q81_scratch_bytes, try_argsort_f32, try_moe_group_tokens, try_moe_grouped_gemm,
        try_moe_quantize_q81, try_moe_router_topk_f32, try_mul_mat_id_mmvq_fused, try_topk_f32,
        try_moe_grouped_gemm_with_limit, try_moe_router_topk_f32_with_bias, try_mul_mat_id_mmvq_fused_with_limit,
        MoeGatingMode, MoeGroupWorkspaceLayout, MoeWeightKind, DEFAULT_ROUTED_SCALING_FACTOR,
    };
    use makepad_ai_loader::quant::{self, f16_to_f32, f32_to_f16, f8_e4m3_to_f32};
    use makepad_ai_loader::quant_iq;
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
        fn bytes(&mut self, n: usize) -> Vec<u8> {
            (0..n).map(|_| self.next() as u8).collect()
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
            Self { device, _serial: guard }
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

    fn f32_to_bf16(v: f32) -> u16 {
        let b = v.to_bits();
        ((b + 0x7fff + ((b >> 16) & 1)) >> 16) as u16
    }

    fn put_half(b: &mut [u8], at: usize, v: f32) {
        b[at..at + 2].copy_from_slice(&f32_to_f16(v).to_le_bytes());
    }

    /// Generate random weights of `kind` for `total_rows` rows of length `k`,
    /// returning `(raw_bytes, dequantized_f32_rows)` so every format is verified
    /// directly against CPU dequantization.
    fn random_weights(rng: &mut Rng, kind: MoeWeightKind, total_rows: usize, k: usize) -> (Vec<u8>, Vec<f32>) {
        let (blk_bytes, blk_elems, _) = kind.layout();
        let row_bytes = (k / blk_elems) * blk_bytes;
        let mut raw = vec![0u8; total_rows * row_bytes];
        let mut deq = vec![0.0f32; total_rows * k];
        match kind {
            MoeWeightKind::F32 => {
                for i in 0..total_rows * k {
                    let v = rng.unit() * 0.5;
                    deq[i] = v;
                    raw[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
                }
            }
            MoeWeightKind::F16 => {
                for i in 0..total_rows * k {
                    let h = f32_to_f16(rng.unit() * 0.5);
                    deq[i] = f16_to_f32(h);
                    raw[i * 2..i * 2 + 2].copy_from_slice(&h.to_le_bytes());
                }
            }
            MoeWeightKind::Bf16 => {
                for i in 0..total_rows * k {
                    let h = f32_to_bf16(rng.unit() * 0.5);
                    deq[i] = f32::from_bits((h as u32) << 16);
                    raw[i * 2..i * 2 + 2].copy_from_slice(&h.to_le_bytes());
                }
            }
            MoeWeightKind::F8E4M3 => {
                for i in 0..total_rows * k {
                    // Finite signed E4M3FN byte in moderate magnitude range (avoid 0x7f/0xff NaN and 448 extremes).
                    let mag = (rng.next() % 0x48) as u8;
                    let sign = ((rng.next() & 1) as u8) << 7;
                    let b = sign | mag;
                    raw[i] = b;
                    deq[i] = f8_e4m3_to_f32(b);
                }
            }
            _ => {
                let nblocks = total_rows * (k / blk_elems);
                raw = rng.bytes(nblocks * blk_bytes);
                for (bi, blk) in raw.chunks_exact_mut(blk_bytes).enumerate() {
                    let d = 0.002 + 0.008 * (rng.next() % 1000) as f32 / 1000.0;
                    match kind {
                        MoeWeightKind::Q4K | MoeWeightKind::Q5K => {
                            put_half(blk, 0, d);
                            put_half(blk, 2, d * 0.5);
                        }
                        MoeWeightKind::Q6K => put_half(blk, 208, d),
                        MoeWeightKind::Q3K => put_half(blk, 108, d),
                        MoeWeightKind::Q80
                        | MoeWeightKind::Iq4Xs
                        | MoeWeightKind::Iq4Nl
                        | MoeWeightKind::Iq3S
                        | MoeWeightKind::Iq3Xxs
                        | MoeWeightKind::Iq2S
                        | MoeWeightKind::Iq2Xs => put_half(blk, 0, d),
                        _ => unreachable!(),
                    }
                    let dst = &mut deq[bi * blk_elems..(bi + 1) * blk_elems];
                    match kind {
                        MoeWeightKind::Q4K => quant::dequantize_q4_k(blk, dst),
                        MoeWeightKind::Q5K => quant::dequantize_q5_k(blk, dst),
                        MoeWeightKind::Q6K => quant::dequantize_q6_k(blk, dst),
                        MoeWeightKind::Q80 => quant::dequantize_q8_0(blk, dst),
                        MoeWeightKind::Q3K => quant_iq::dequantize_q3_k(blk, dst),
                        MoeWeightKind::Iq4Xs => quant_iq::dequantize_iq4_xs(blk, dst),
                        MoeWeightKind::Iq4Nl => quant_iq::dequantize_iq4_nl(blk, dst),
                        MoeWeightKind::Iq3S => quant_iq::dequantize_iq3_s(blk, dst),
                        MoeWeightKind::Iq3Xxs => quant_iq::dequantize_iq3_xxs(blk, dst),
                        MoeWeightKind::Iq2S => quant_iq::dequantize_iq2_s(blk, dst),
                        MoeWeightKind::Iq2Xs => quant_iq::dequantize_iq2_xs(blk, dst),
                        _ => unreachable!(),
                    }
                }
            }
        }
        (raw, deq)
    }

    fn cpu_router(
        logits: &[f32],
        n_experts: usize,
        top_k: usize,
        n_tokens: usize,
        gating: MoeGatingMode,
        normalize: bool,
        weight_scale: f32,
        bias: Option<&[f32]>,
    ) -> (Vec<i32>, Vec<f32>) {
        let mut out_ids = vec![0i32; n_tokens * top_k];
        let mut out_w = vec![0.0f32; n_tokens * top_k];
        for tok in 0..n_tokens {
            let row = &logits[tok * n_experts..(tok + 1) * n_experts];
            let scores: Vec<f32> = match gating {
                MoeGatingMode::SoftMax => {
                    let mx = row.iter().copied().fold(f32::NEG_INFINITY, f32::max);
                    let exps: Vec<f32> = row.iter().map(|&x| (x - mx).exp()).collect();
                    let sm: f32 = exps.iter().sum();
                    exps.into_iter().map(|e| e / sm).collect()
                }
                MoeGatingMode::Sigmoid => row.iter().map(|&x| 1.0 / (1.0 + (-x).exp())).collect(),
                MoeGatingMode::Identity => row.to_vec(),
                MoeGatingMode::SqrtSoftplus => row.iter().map(|&x| {
                    let x = f64::from(x);
                    (x.max(0.0) + (-x.abs()).exp().ln_1p()).sqrt() as f32
                }).collect(),
            };
            let mut idxs: Vec<usize> = (0..n_experts).collect();
            let rank = |i: usize| scores[i] + bias.map_or(0.0, |b| b[i]);
            idxs.sort_by(|&a, &b| {
                rank(b).total_cmp(&rank(a)).then_with(|| a.cmp(&b))
            });
            let mut vals: Vec<f32> = idxs[..top_k].iter().map(|&i| scores[i]).collect();
            if gating == MoeGatingMode::Identity {
                let mx = vals.iter().copied().fold(f32::NEG_INFINITY, f32::max);
                let exps: Vec<f32> = vals.iter().map(|&v| (v - mx).exp()).collect();
                let sm: f32 = exps.iter().sum();
                vals = exps.into_iter().map(|e| e / sm).collect();
            }
            if normalize {
                let sm: f32 = vals.iter().sum();
                let denom = sm.max(if gating == MoeGatingMode::SqrtSoftplus { 1e-20 } else { 6.103_515_6e-5 });
                for v in &mut vals {
                    *v /= denom;
                }
            }
            for k_i in 0..top_k {
                out_ids[tok * top_k + k_i] = idxs[k_i] as i32;
                out_w[tok * top_k + k_i] = vals[k_i] * weight_scale;
            }
        }
        (out_ids, out_w)
    }

    fn cpu_mul_mat_id(
        w_up: &[f32],
        w_gate: Option<&[f32]>,
        act: &[f32],
        ids: &[i32],
        k: usize,
        n: usize,
        ne11: usize,
        top_k: usize,
        m: usize,
        ids_row_elems: usize,
        swiglu_limit: f64,
    ) -> Vec<f32> {
        let mut out = vec![0.0f32; m * top_k * n];
        for tok in 0..m {
            for slot in 0..top_k {
                let e = ids[tok * ids_row_elems + slot] as usize;
                let b_slot = slot % ne11;
                let x = &act[(tok * ne11 + b_slot) * k..(tok * ne11 + b_slot + 1) * k];
                for row in 0..n {
                    let up_row = &w_up[(e * n + row) * k..(e * n + row + 1) * k];
                    let up_dot: f64 = up_row.iter().zip(x).map(|(&a, &b)| f64::from(a) * f64::from(b)).sum();
                    let val = if let Some(wg) = w_gate {
                        let g_row = &wg[(e * n + row) * k..(e * n + row + 1) * k];
                        let g_dot: f64 = g_row.iter().zip(x).map(|(&a, &b)| f64::from(a) * f64::from(b)).sum();
                        let limit = if swiglu_limit > 0.0 { swiglu_limit } else { f64::INFINITY };
                        let g_dot = g_dot.min(limit);
                        let up_dot = up_dot.clamp(-limit, limit);
                        let silu = g_dot / (1.0 + (-g_dot).exp());
                        (silu * up_dot) as f32
                    } else {
                        up_dot as f32
                    };
                    out[(tok * top_k + slot) * n + row] = val;
                }
            }
        }
        out
    }

    fn assert_close(label: &str, got: &[f32], want: &[f32], rel_tol: f32, abs_tol: f32) {
        assert_eq!(got.len(), want.len(), "{label}: length mismatch");
        let mut max_err = 0.0f32;
        let mut sum_sq_err = 0.0f64;
        let mut sum_sq_ref = 0.0f64;
        for (i, (&g, &w)) in got.iter().zip(want).enumerate() {
            assert!(g.is_finite(), "{label}[{i}]: non-finite output {g} (want {w})");
            let err = (g - w).abs();
            max_err = max_err.max(err);
            sum_sq_err += f64::from(err) * f64::from(err);
            sum_sq_ref += f64::from(w) * f64::from(w);
        }
        let nrms = if sum_sq_ref > 1e-12 { (sum_sq_err / sum_sq_ref).sqrt() as f32 } else { max_err };
        assert!(
            nrms <= rel_tol || max_err <= abs_tol,
            "{label}: nrms={nrms:.5} max_err={max_err:.5} (tol rel={rel_tol} abs={abs_tol})"
        );
    }

    #[test]
    fn verify_iq3s_grid_has_no_zero_bytes() {
        for (i, &w) in IQ3S_GRID.iter().enumerate() {
            for b in w.to_le_bytes() {
                assert_ne!(b, 0, "IQ3S_GRID[{i}] has a zero byte");
            }
        }
    }

    #[test]
    fn live_moe_router_topk_f32_parity() {
        let f = Fixture::new();
        let mut rng = Rng(0xA1B2_C3D4_E5F6_0718);
        for &(n_experts, top_k, m, gating, normalize, scale) in &[
            (8usize, 2usize, 1usize, MoeGatingMode::SoftMax, true, 1.0f32),
            (128, 4, 2, MoeGatingMode::Sigmoid, true, 1.5),
            (256, 8, 4, MoeGatingMode::SoftMax, true, 1.0),
            (256, 8, 8, MoeGatingMode::Identity, false, 1.0),
            (128, 4, 16, MoeGatingMode::SoftMax, false, 2.0),
            (256, 8, 128, MoeGatingMode::Sigmoid, true, 1.0),
            (512, 8, 3, MoeGatingMode::SoftMax, true, 1.0),
            (384, 6, 8, MoeGatingMode::SqrtSoftplus, true, DEFAULT_ROUTED_SCALING_FACTOR),
        ] {
            let mut logits: Vec<f32> = (0..m * n_experts).map(|_| rng.unit() * 4.0).collect();
            // Inject deliberate ties on token 0 to prove deterministic lower-index tie-breaking.
            if n_experts >= 8 {
                logits[2] = 3.5;
                logits[5] = 3.5;
                logits[1] = 3.5;
            }
            let (want_ids, want_w) =
                cpu_router(&logits, n_experts, top_k, m, gating, normalize, scale, None);
            let d_logits = f.upload_f32(&logits);
            let ids_stride = n_experts; // test non-contiguous view stride!
            let d_ids = f.alloc(m * ids_stride * 4);
            let d_w = f.alloc(m * top_k * 4);
            let status = unsafe {
                try_moe_router_topk_f32(
                    d_logits.ptr() as *const f32,
                    d_ids.ptr() as *mut i32,
                    d_w.ptr() as *mut f32,
                    n_experts as i32,
                    top_k as i32,
                    m as i32,
                    gating,
                    normalize,
                    scale,
                    n_experts,
                    ids_stride,
                    top_k,
                    null_mut(),
                )
            };
            assert_eq!(status, 0);
            f.device.sync_stream(null_mut()).unwrap();
            let got_ids_full = d_ids.read_i32(m * ids_stride);
            let mut got_ids = Vec::with_capacity(m * top_k);
            for tok in 0..m {
                got_ids.extend_from_slice(&got_ids_full[tok * ids_stride..tok * ids_stride + top_k]);
            }
            let got_w = d_w.read_f32(m * top_k);
            assert_eq!(
                got_ids, want_ids,
                "router ids mismatch E={n_experts} k={top_k} m={m} gating={gating:?}"
            );
            assert_close(
                &format!("router weights E={n_experts} k={top_k} m={m} gating={gating:?}"),
                &got_w,
                &want_w,
                1e-5,
                1e-5,
            );
        }
    }

    #[test]
    fn live_noaux_tc_extremes_and_ties() {
        let f = Fixture::new();
        let mode = MoeGatingMode::SqrtSoftplus;
        for e in [384usize, 512, 1025] {
            let mut logits = vec![-1000.0; e * 3];
            let mut bias = vec![0.0; e];
            for i in 0..16 {
                // Bias displaces the highest raw score, including across warps.
                let j = e - 1 - i * 19;
                bias[j] = 50.0;
                logits[j] = [-30.0, -20.0, -17.0, -14.0][i % 4];
                logits[e + j] = [-10.0, 0.0, 20.0, 21.0][i % 4];
                logits[2 * e + j] = 1000.0;
            }
            logits[0] = 900.0;
            let x = f.upload_f32(&logits);
            let b = f.upload_f32(&bias);
            let ids = f.alloc(3 * 16 * 4);
            let w = f.alloc(3 * 16 * 4);
            for k in 1..=16 {
                let (want_ids, want_w) = cpu_router(&logits, e, k, 3, mode, true, 0.75, Some(&bias));
                assert_eq!(unsafe {
                    try_moe_router_topk_f32_with_bias(
                        x.ptr().cast(), ids.ptr().cast(), w.ptr().cast(), e as i32, k as i32,
                        3, mode, true, 0.75, e, k, k, b.ptr().cast(), null_mut(),
                    )
                }, 0);
                assert_eq!(ids.read_i32(3 * k), want_ids, "E={e} k={k}");
                let got_w = w.read_f32(3 * k);
                for (i, (&got, &want)) in got_w.iter().zip(&want_w).enumerate() {
                    assert!((got - want).abs() <= 2e-6, "E={e} k={k} weight {i}: got {got} want {want}");
                }
            }
        }
    }

    #[test]
    fn live_iq_noaux_tc_and_swiglu() {
        #[cfg(makepad_ai_cuda_kernels)]
        use makepad_ai_cuda::{driver as cuda, splash_llm_moe::preload_llm_moe_kernels};
        let f = Fixture::new();
        #[cfg(makepad_ai_cuda_kernels)]
        preload_llm_moe_kernels(0).unwrap();
        let mut rng = Rng(0x1213_2233);
        let (e, top, k, n) = (384usize, 6usize, 512usize, 5usize);
        let scale = DEFAULT_ROUTED_SCALING_FACTOR;
        let mode = MoeGatingMode::SqrtSoftplus;
        let bias: Vec<_> = (0..e).map(|i| if i % 67 == 0 { 1.25 } else { 0.0 }).collect();
        let b = f.upload_f32(&bias);
        for kind in [MoeWeightKind::Iq3Xxs, MoeWeightKind::Iq2S, MoeWeightKind::Iq2Xs] {
            let row = kind.layout().0 * (k / 256);
            let (up, du) = random_weights(&mut rng, kind, e * n, k);
            let (gate, dg) = random_weights(&mut rng, kind, e * n, k);
            let up = f.upload_bytes(&up);
            let gate = f.upload_bytes(&gate);
            for m in [1usize, 2, 4, 8, 16, 64] {
                let logits: Vec<_> = (0..m * e).map(|i| ((i * 43 + i / e * 23) % e) as f32 / 32.0 - 6.0).collect();
                let (want_ids, want_w) = cpu_router(&logits, e, top, m, mode, true, scale, Some(&bias));
                let logits = f.upload_f32(&logits);
                let ids = f.alloc(m * top * 4);
                let w = f.alloc(m * top * 4);
                // Exactly representable q8_1 blocks keep activation error out of the oracle.
                let act: Vec<_> = (0..m * k).map(|i| {
                    let v = if i % 32 == 0 { 127 } else { (rng.next() % 255) as i32 - 127 };
                    v as f32 / 64.0
                }).collect();
                let x = f.upload_f32(&act);
                let q = f.alloc(moe_q81_scratch_bytes(k, 1, m));
                let layout = MoeGroupWorkspaceLayout::for_shape(e, m * top);
                let ws = f.alloc(layout.total_bytes);
                let pairs = ws.ptr().wrapping_byte_add(layout.sorted_pairs_offset).cast();
                let offsets = ws.ptr().wrapping_byte_add(layout.expert_offsets_offset).cast();
                let tiles = ws.ptr().wrapping_byte_add(layout.expert_tile_offsets_offset).cast();
                let len = m * top * n;
                let cases = [
                    (std::ptr::null(), 0.0f32), (gate.ptr().cast_const(), -1.0),
                    (gate.ptr().cast_const(), f32::INFINITY), (gate.ptr().cast_const(), 10.0),
                ];
                let outputs = cases.map(|_| (f.alloc(len * 4), f.alloc(len * 4)));
                let step = |stream| unsafe {
                    assert_eq!(try_moe_router_topk_f32_with_bias(
                        logits.ptr().cast(), ids.ptr().cast(), w.ptr().cast(), e as i32, top as i32, m as i32,
                        mode, true, scale, e, top, top, b.ptr().cast(), stream,
                    ), 0);
                    assert_eq!(try_moe_quantize_q81(
                        x.ptr().cast(), q.ptr(), k as i32, 1, m as i32, k * 4, k * 4, stream,
                    ), 0);
                    assert_eq!(try_moe_group_tokens(
                        ids.ptr().cast(), pairs, offsets, tiles, e as i32, top as i32, m as i32, top, stream,
                    ), 0);
                    for ((gate_ptr, limit), (decode, grouped)) in cases.into_iter().zip(&outputs) {
                        assert_eq!(try_mul_mat_id_mmvq_fused_with_limit(
                            kind, up.ptr(), gate_ptr, q.ptr(), ids.ptr().cast(), decode.ptr().cast(),
                            k as i32, n as i32, 1, top as i32, m as i32, row, n * row, k * 4, k * 4,
                            top * 4, n * 4, n * top * 4, limit, stream,
                        ), 0);
                        assert_eq!(try_moe_grouped_gemm_with_limit(
                            kind, up.ptr(), gate_ptr, q.ptr(), pairs, offsets, tiles, grouped.ptr().cast(),
                            k as i32, n as i32, e as i32, 1, top as i32, f.device.sm_count.max(1) * 2,
                            row, n * row, k * 4, k * 4, n * 4, n * top * 4, limit, stream,
                        ), 0);
                    }
                };
                #[cfg(not(makepad_ai_cuda_kernels))]
                step(null_mut());
                #[cfg(makepad_ai_cuda_kernels)]
                {
                    let stream = cuda::create_non_blocking_stream().unwrap();
                    cuda::begin_stream_capture(stream, cuda::CUDA_STREAM_CAPTURE_MODE_THREAD_LOCAL).unwrap();
                    step(stream);
                    let graph = cuda::end_stream_capture(stream).unwrap().instantiate().unwrap();
                    graph.launch(stream).unwrap();
                    cuda::synchronize_stream(stream).unwrap();
                    drop(graph);
                    cuda::destroy_stream(stream).unwrap();
                }
                assert_eq!(ids.read_i32(m * top), want_ids);
                assert_close("noaux_tc weights", &w.read_f32(m * top), &want_w, 2e-6, 2e-6);
                for ((gate_ptr, limit), (decode, grouped)) in cases.into_iter().zip(outputs) {
                    let want = cpu_mul_mat_id(
                        &du, (!gate_ptr.is_null()).then_some(&dg), &act, &want_ids, k, n,
                        1, top, m, top, f64::from(limit),
                    );
                    let label = format!("{kind:?} m={m} limit={limit}");
                    assert_close(&format!("indexed {label}"), &decode.read_f32(len), &want, 2e-6, 2e-5);
                    assert_close(&format!("grouped {label}"), &grouped.read_f32(len), &want, 2e-6, 2e-5);
                }
            }
        }
    }

    #[test]
    fn live_argsort_and_topk_f32_parity() {
        let f = Fixture::new();
        let mut rng = Rng(0x1122_3344_5566_7788);
        for &(ne0, rows, desc) in &[
            (7usize, 3usize, true),
            (7, 3, false),
            (128, 4, true),
            (256, 8, true),
            (300, 2, false),
            (1024, 2, true),
        ] {
            let mut x: Vec<f32> = (0..rows * ne0).map(|_| rng.unit() * 5.0).collect();
            if ne0 >= 6 {
                x[1] = 2.0;
                x[4] = 2.0;
                x[2] = -1.5;
                x[5] = -1.5;
            }
            let d_x = f.upload_f32(&x);
            let d_out = f.alloc(rows * ne0 * 4);
            let status = unsafe {
                try_argsort_f32(
                    d_x.ptr() as *const f32,
                    d_out.ptr() as *mut i32,
                    ne0 as i32,
                    rows as i32,
                    1,
                    1,
                    desc,
                    ne0 * 4,
                    rows * ne0 * 4,
                    rows * ne0 * 4,
                    ne0 * 4,
                    rows * ne0 * 4,
                    rows * ne0 * 4,
                    null_mut(),
                )
            };
            assert_eq!(status, 0);
            f.device.sync_stream(null_mut()).unwrap();
            let got = d_out.read_i32(rows * ne0);
            for r in 0..rows {
                let row = &x[r * ne0..(r + 1) * ne0];
                let mut want: Vec<i32> = (0..ne0 as i32).collect();
                want.sort_by(|&a, &b| {
                    let ord = if desc {
                        row[b as usize].total_cmp(&row[a as usize])
                    } else {
                        row[a as usize].total_cmp(&row[b as usize])
                    };
                    ord.then_with(|| a.cmp(&b))
                });
                assert_eq!(&got[r * ne0..(r + 1) * ne0], &want[..], "argsort ne0={ne0} row={r} desc={desc}");
            }
        }
        // TopK across both <= 1024 and > 1024 rows.
        for &(ne0, top_k, rows) in &[(16usize, 4usize, 4usize), (256, 8, 4), (1500, 8, 2)] {
            let x: Vec<f32> = (0..rows * ne0).map(|_| rng.unit() * 10.0).collect();
            let d_x = f.upload_f32(&x);
            let d_out = f.alloc(rows * top_k * 4);
            let status = unsafe {
                try_topk_f32(
                    d_x.ptr() as *const f32,
                    d_out.ptr() as *mut i32,
                    ne0 as i32,
                    top_k as i32,
                    rows as i32,
                    1,
                    1,
                    ne0 * 4,
                    rows * ne0 * 4,
                    rows * ne0 * 4,
                    top_k * 4,
                    rows * top_k * 4,
                    rows * top_k * 4,
                    null_mut(),
                )
            };
            assert_eq!(status, 0);
            f.device.sync_stream(null_mut()).unwrap();
            let got = d_out.read_i32(rows * top_k);
            for r in 0..rows {
                let row = &x[r * ne0..(r + 1) * ne0];
                let mut want: Vec<i32> = (0..ne0 as i32).collect();
                want.sort_by(|&a, &b| row[b as usize].total_cmp(&row[a as usize]).then_with(|| a.cmp(&b)));
                assert_eq!(&got[r * top_k..(r + 1) * top_k], &want[..top_k], "topk ne0={ne0} k={top_k} r={r}");
            }
        }
    }

    #[test]
    fn live_mul_mat_id_mmvq_fused_parity() {
        let f = Fixture::new();
        let mut rng = Rng(0xDEAD_BEEF_CAFE_0001);
        let k = 512usize;
        let n = 64usize;
        let n_experts = 16usize;
        let top_k = 4usize;

        for kind in [
            MoeWeightKind::Q4K,
            MoeWeightKind::Q5K,
            MoeWeightKind::Q6K,
            MoeWeightKind::Q80,
            MoeWeightKind::Q3K,
            MoeWeightKind::Iq4Xs,
            MoeWeightKind::Iq4Nl,
            MoeWeightKind::Iq3S,
            MoeWeightKind::F8E4M3,
            MoeWeightKind::Bf16,
            MoeWeightKind::F16,
            MoeWeightKind::F32,
        ] {
            let (blk_bytes, blk_elems, _) = kind.layout();
            let row_bytes = (k / blk_elems) * blk_bytes;
            let expert_bytes = n * row_bytes;
            let (up_raw, up_deq) = random_weights(&mut rng, kind, n_experts * n, k);
            let (gate_raw, gate_deq) = random_weights(&mut rng, kind, n_experts * n, k);
            let d_up = f.upload_bytes(&up_raw);
            let d_gate = f.upload_bytes(&gate_raw);

            for &m in &[1usize, 2, 4, 8] {
                for &(ne11, fuse) in &[(1usize, false), (1, true), (top_k, false)] {
                    let act: Vec<f32> = (0..m * ne11 * k).map(|_| rng.unit()).collect();
                    let ids_stride = top_k + 2; // non-contiguous stride like view of argsort
                    let mut ids = vec![0i32; m * ids_stride];
                    for tok in 0..m {
                        for s in 0..top_k {
                            ids[tok * ids_stride + s] = ((tok * 5 + s * 3 + 1) % n_experts) as i32;
                        }
                    }
                    let d_act = f.upload_f32(&act);
                    let d_ids = f.upload_i32(&ids);
                    let d_dst = f.alloc(m * top_k * n * 4);
                    let d_q8 = if kind.is_quantized() {
                        let q = f.alloc(moe_q81_scratch_bytes(k, ne11, m));
                        let st = unsafe {
                            try_moe_quantize_q81(
                                d_act.ptr() as *const f32,
                                q.ptr(),
                                k as i32,
                                ne11 as i32,
                                m as i32,
                                k * 4,
                                ne11 * k * 4,
                                null_mut(),
                            )
                        };
                        assert_eq!(st, 0);
                        Some(q)
                    } else {
                        None
                    };
                    let act_ptr = d_q8.as_ref().map_or(d_act.ptr(), |q| q.ptr());
                    let gate_ptr = if fuse { d_gate.ptr() as *const c_void } else { std::ptr::null() };
                    let st = unsafe {
                        try_mul_mat_id_mmvq_fused(
                            kind,
                            d_up.ptr(),
                            gate_ptr,
                            act_ptr,
                            d_ids.ptr() as *const i32,
                            d_dst.ptr() as *mut f32,
                            k as i32,
                            n as i32,
                            ne11 as i32,
                            top_k as i32,
                            m as i32,
                            row_bytes,
                            expert_bytes,
                            k * 4,
                            ne11 * k * 4,
                            ids_stride * 4,
                            n * 4,
                            top_k * n * 4,
                            null_mut(),
                        )
                    };
                    assert_eq!(st, 0, "mmvq failed kind={kind:?} m={m} ne11={ne11} fuse={fuse}");
                    f.device.sync_stream(null_mut()).unwrap();
                    let got = d_dst.read_f32(m * top_k * n);
                    let want = cpu_mul_mat_id(
                        &up_deq,
                        if fuse { Some(&gate_deq) } else { None },
                        &act,
                        &ids,
                        k,
                        n,
                        ne11,
                        top_k,
                        m,
                        ids_stride,
                        0.0,
                    );
                    let (rel_tol, abs_tol) = if kind.is_quantized() { (1.5e-2, 2e-2) } else { (1e-4, 1e-4) };
                    assert_close(
                        &format!("mmvq {kind:?} m={m} ne11={ne11} fuse={fuse}"),
                        &got,
                        &want,
                        rel_tol,
                        abs_tol,
                    );
                }
            }
        }
    }

    #[test]
    fn live_moe_group_tokens_and_grouped_gemm_parity() {
        let f = Fixture::new();
        let mut rng = Rng(0x0123_4567_89AB_CDEF);
        let k = 256usize;
        let n = 64usize;
        let n_experts = 64usize;
        let top_k = 4usize;
        let grid_x = (f.device.sm_count.max(1) * 2).min(256);

        for kind in [
            MoeWeightKind::Q4K,
            MoeWeightKind::Q5K,
            MoeWeightKind::Q6K,
            MoeWeightKind::Q80,
            MoeWeightKind::Iq4Xs,
            MoeWeightKind::Iq3S,
            MoeWeightKind::F8E4M3,
            MoeWeightKind::Bf16,
            MoeWeightKind::F16,
            MoeWeightKind::F32,
        ] {
            let (blk_bytes, blk_elems, _) = kind.layout();
            let row_bytes = (k / blk_elems) * blk_bytes;
            let expert_bytes = n * row_bytes;
            let (up_raw, up_deq) = random_weights(&mut rng, kind, n_experts * n, k);
            let (gate_raw, gate_deq) = random_weights(&mut rng, kind, n_experts * n, k);
            let d_up = f.upload_bytes(&up_raw);
            let d_gate = f.upload_bytes(&gate_raw);

            for &m in &[1usize, 2, 4, 8, 16, 128] {
                for &(ne11, fuse) in &[(1usize, false), (1, true), (top_k, false)] {
                    let act: Vec<f32> = (0..m * ne11 * k).map(|_| rng.unit()).collect();
                    let ids_stride = top_k + 3;
                    let mut ids = vec![0i32; m * ids_stride];
                    // Skewed routing: mix of hot experts (>8 tokens) and empty experts (0 tokens).
                    for tok in 0..m {
                        ids[tok * ids_stride] = (tok % 3) as i32; // hot experts 0, 1, 2
                        for s in 1..top_k {
                            let e = 3 + ((tok * 7 + s * 13) % (n_experts - 10));
                            ids[tok * ids_stride + s] = e as i32;
                        }
                    }
                    let total_pairs = m * top_k;
                    let ws_layout = MoeGroupWorkspaceLayout::for_shape(n_experts, total_pairs);
                    let d_ws = f.alloc(ws_layout.total_bytes);
                    let sorted_pairs = unsafe { (d_ws.ptr() as *mut u8).add(ws_layout.sorted_pairs_offset) as *mut u32 };
                    let expert_offsets = unsafe { (d_ws.ptr() as *mut u8).add(ws_layout.expert_offsets_offset) as *mut u32 };
                    let expert_tile_offsets = unsafe { (d_ws.ptr() as *mut u8).add(ws_layout.expert_tile_offsets_offset) as *mut u32 };

                    let d_act = f.upload_f32(&act);
                    let d_ids = f.upload_i32(&ids);
                    let d_dst = f.alloc(m * top_k * n * 4);

                    let st_grp = unsafe {
                        try_moe_group_tokens(
                            d_ids.ptr() as *const i32,
                            sorted_pairs,
                            expert_offsets,
                            expert_tile_offsets,
                            n_experts as i32,
                            top_k as i32,
                            m as i32,
                            ids_stride,
                            null_mut(),
                        )
                    };
                    assert_eq!(st_grp, 0);

                    let d_q8 = if kind.is_quantized() {
                        let q = f.alloc(moe_q81_scratch_bytes(k, ne11, m));
                        let st = unsafe {
                            try_moe_quantize_q81(
                                d_act.ptr() as *const f32,
                                q.ptr(),
                                k as i32,
                                ne11 as i32,
                                m as i32,
                                k * 4,
                                ne11 * k * 4,
                                null_mut(),
                            )
                        };
                        assert_eq!(st, 0);
                        Some(q)
                    } else {
                        None
                    };
                    let act_ptr = d_q8.as_ref().map_or(d_act.ptr(), |q| q.ptr());
                    let gate_ptr = if fuse { d_gate.ptr() as *const c_void } else { std::ptr::null() };
                    let st_gemm = unsafe {
                        try_moe_grouped_gemm(
                            kind,
                            d_up.ptr(),
                            gate_ptr,
                            act_ptr,
                            sorted_pairs,
                            expert_offsets,
                            expert_tile_offsets,
                            d_dst.ptr() as *mut f32,
                            k as i32,
                            n as i32,
                            n_experts as i32,
                            ne11 as i32,
                            top_k as i32,
                            grid_x,
                            row_bytes,
                            expert_bytes,
                            k * 4,
                            ne11 * k * 4,
                            n * 4,
                            top_k * n * 4,
                            null_mut(),
                        )
                    };
                    assert_eq!(st_gemm, 0, "grouped_gemm failed kind={kind:?} m={m} ne11={ne11} fuse={fuse}");
                    f.device.sync_stream(null_mut()).unwrap();

                    // Check grouping invariants on the first pass for each m.
                    if kind == MoeWeightKind::Q4K && ne11 == 1 && !fuse {
                        let ws_u32 = d_ws.read_u32(ws_layout.total_bytes / 4);
                        let off_at = ws_layout.expert_offsets_offset / 4;
                        let tile_at = ws_layout.expert_tile_offsets_offset / 4;
                        let offsets = &ws_u32[off_at..off_at + n_experts + 1];
                        let tile_offsets = &ws_u32[tile_at..tile_at + n_experts + 1];
                        assert_eq!(offsets[n_experts] as usize, total_pairs);
                        // Experts (n_experts - 7)..n_experts were never selected: must have 0 tiles!
                        for e in (n_experts - 7)..n_experts {
                            assert_eq!(offsets[e], offsets[e + 1]);
                            assert_eq!(tile_offsets[e], tile_offsets[e + 1]);
                        }
                    }

                    let got = d_dst.read_f32(m * top_k * n);
                    let want = cpu_mul_mat_id(
                        &up_deq,
                        if fuse { Some(&gate_deq) } else { None },
                        &act,
                        &ids,
                        k,
                        n,
                        ne11,
                        top_k,
                        m,
                        ids_stride,
                        0.0,
                    );
                    let (rel_tol, abs_tol) = if kind.is_quantized() { (1.5e-2, 2e-2) } else { (1e-4, 1e-4) };
                    assert_close(
                        &format!("grouped_gemm {kind:?} m={m} ne11={ne11} fuse={fuse}"),
                        &got,
                        &want,
                        rel_tol,
                        abs_tol,
                    );
                }
            }
        }
    }

    #[test]
    fn live_moe_grouped_fp8() {
        use makepad_ai_cuda::splash_llm_moe::try_moe_grouped_gemm_with_options;
        #[cfg(makepad_ai_cuda_kernels)]
        use makepad_ai_cuda::{driver as cuda, splash_llm_moe::preload_llm_moe_kernels};

        let f = Fixture::new();
        #[cfg(makepad_ai_cuda_kernels)]
        preload_llm_moe_kernels(0).unwrap();
        let mut rng = Rng(0x24b1_7184);
        let (e, top, m) = (7usize, 2usize, 19usize);
        let ids: Vec<_> = (0..m).flat_map(|t| [0, (2 + t % 3) as i32]).collect();
        let d_ids = f.upload_i32(&ids);
        let layout = MoeGroupWorkspaceLayout::for_shape(e, top * m);
        let ws = f.alloc(layout.total_bytes);
        let pairs = ws.ptr().wrapping_byte_add(layout.sorted_pairs_offset).cast();
        let offsets = ws.ptr().wrapping_byte_add(layout.expert_offsets_offset).cast();
        let tiles = ws.ptr().wrapping_byte_add(layout.expert_tile_offsets_offset).cast();
        // Full and partial groups, unused final warp, strided merged gate/up
        // with gate preceding up, and scalar fallbacks for N and K tails.
        for (n, k, pad, ne11, fused, native) in [
            (48usize, 96usize, 0usize, 1usize, false, true),
            (48, 96, 3, 2, true, true),
            (48, 96, 3, 2, true, false),
            (17, 64, 1, 1, false, true),
            (32, 63, 1, 2, false, true),
        ] {
            let row = k + pad;
            let expert = 2 * n * row + pad;
            let mma = native && f.device.arch.supports_fp8_mma() && n % 16 == 0 && k % 32 == 0;
            let mut weights = || {
                let (mut raw, mut deq) = random_weights(&mut rng, MoeWeightKind::F8E4M3, e * n, k);
                if mma {
                    // Magnitudes (8..=15)/256 times multiples of 32 give
                    // eighths. Every K32 sum fits even Ada's alignment precision.
                    for (code, value) in raw.iter_mut().zip(&mut deq) {
                        *code = (*code & 0x87) | 0x10;
                        *value = f8_e4m3_to_f32(*code);
                    }
                }
                (raw, deq)
            };
            let (up, du) = weights();
            let (gate, dg) = weights();
            let mut merged = vec![0x7f; e * expert];
            for i in 0..e * n {
                let at = i / n * expert + i % n * row;
                merged[at..at + k].copy_from_slice(&gate[i * k..i * k + k]);
                let at = at + n * row;
                merged[at..at + k].copy_from_slice(&up[i * k..i * k + k]);
            }
            let w = f.upload_bytes(&merged);
            let x_stride = k + 5;
            let mut x = vec![0.0; m * ne11 * x_stride];
            let mut act = Vec::new();
            let mut quantized = Vec::new();
            for t in 0..m * ne11 {
                for i in 0..k {
                    // Set each peak to 448 times a power of two. Perturb all
                    // other E4M3 values by less than half an ULP before packing.
                    let block = t * 5 + i / 32;
                    let scale = if block % 7 == 0 { 0.0 } else { 2.0f32.powi((block % 4) as i32 - 9) };
                    let code = if i % 32 == 0 {
                        126
                    } else if mma {
                        120 + (rng.next() % 6) as u8
                    } else {
                        64 + (rng.next() % 60) as u8
                    };
                    let q = f8_e4m3_to_f32(code | ((rng.next() as u8) & 128)) * scale;
                    let v = if i % 32 == 0 { q } else { q * (65.0 / 64.0) };
                    x[t * x_stride + i] = v;
                    act.push(v);
                    quantized.push(q);
                }
            }
            let d_x = f.upload_f32(&x);
            let stride = n + 3;
            let dst = f.upload_f32(&vec![-12345.0; m * top * stride]);
            let step = |stream| unsafe {
                assert_eq!(try_moe_group_tokens(
                    d_ids.ptr().cast(), pairs, offsets, tiles, e as i32, top as i32, m as i32, top, stream,
                ), 0);
                assert_eq!(try_moe_grouped_gemm_with_options(
                    MoeWeightKind::F8E4M3, w.ptr().wrapping_byte_add(n * row),
                    if fused { w.ptr() } else { null_mut() }, d_x.ptr(), pairs, offsets, tiles, dst.ptr().cast(),
                    k as i32, n as i32, e as i32, ne11 as i32, top as i32, 3, row, expert,
                    x_stride * 4, ne11 * x_stride * 4, stride * 4, top * stride * 4, 1.25, native, stream,
                ), 0);
            };
            #[cfg(makepad_ai_cuda_kernels)]
            {
                f.device.sync_stream(null_mut()).unwrap();
                let stream = cuda::create_non_blocking_stream().unwrap();
                cuda::begin_stream_capture(stream, cuda::CUDA_STREAM_CAPTURE_MODE_THREAD_LOCAL).unwrap();
                step(stream);
                let graph = cuda::end_stream_capture(stream).unwrap().instantiate().unwrap();
                graph.launch(stream).unwrap();
                cuda::synchronize_stream(stream).unwrap();
                drop(graph);
                cuda::destroy_stream(stream).unwrap();
            }
            #[cfg(not(makepad_ai_cuda_kernels))]
            step(null_mut());
            let want = cpu_mul_mat_id(
                &du, fused.then_some(dg.as_slice()), if mma { &quantized } else { &act },
                &ids, k, n, ne11, top, m, top, 1.25,
            );
            if mma {
                let unrounded = cpu_mul_mat_id(
                    &du, fused.then_some(dg.as_slice()), &act, &ids, k, n, ne11, top, m, top, 1.25,
                );
                assert!(want.iter().zip(unrounded).any(|(q, v)| (q - v).abs() > 0.01));
            }
            let got = dst.read_f32(m * top * stride);
            for (p, values) in got.chunks_exact(stride).enumerate() {
                assert_eq!(&values[n..], &[-12345.0; 3]);
                if mma && !fused {
                    assert_eq!(&values[..n], &want[p * n..p * n + n], "FP8 K32 pair {p}");
                }
                assert_close(&format!("grouped FP8 n={n} k={k} mma={mma} pair={p}"),
                    &values[..n], &want[p * n..p * n + n], 1e-4, 1e-4);
            }
        }
    }

    #[cfg(makepad_ai_cuda_kernels)]
    #[test]
    fn live_moe_cuda_graph_capture_zero_host_syncs() {
        use makepad_ai_cuda::driver as cuda;
        use makepad_ai_cuda::splash_llm_moe::preload_llm_moe_kernels;
        let f = Fixture::new();
        preload_llm_moe_kernels(0).expect("preload MoE kernels");

        let mut rng = Rng(0x55AA_1234_9988_7766);
        let k = 256usize;
        let n_ff = 64usize;
        let n_experts = 32usize;
        let top_k = 4usize;
        let m = 16usize;
        let grid_x = (f.device.sm_count.max(1) * 2).min(128);

        let kind = MoeWeightKind::Iq4Xs;
        let (blk_bytes, blk_elems, _) = kind.layout();
        let row_bytes = (k / blk_elems) * blk_bytes;
        let expert_bytes = n_ff * row_bytes;
        let (up_raw, up_deq) = random_weights(&mut rng, kind, n_experts * n_ff, k);
        let (gate_raw, gate_deq) = random_weights(&mut rng, kind, n_experts * n_ff, k);

        let d_up = f.upload_bytes(&up_raw);
        let d_gate = f.upload_bytes(&gate_raw);
        let d_logits = f.alloc(m * n_experts * 4);
        let d_ids = f.alloc(m * top_k * 4);
        let d_w = f.alloc(m * top_k * 4);
        let d_act = f.alloc(m * k * 4);
        let d_q8 = f.alloc(moe_q81_scratch_bytes(k, 1, m));
        let ws_layout = MoeGroupWorkspaceLayout::for_shape(n_experts, m * top_k);
        let d_ws = f.alloc(ws_layout.total_bytes);
        let d_dst = f.alloc(m * top_k * n_ff * 4);

        let sorted_pairs = unsafe { (d_ws.ptr() as *mut u8).add(ws_layout.sorted_pairs_offset) as *mut u32 };
        let expert_offsets = unsafe { (d_ws.ptr() as *mut u8).add(ws_layout.expert_offsets_offset) as *mut u32 };
        let expert_tile_offsets = unsafe { (d_ws.ptr() as *mut u8).add(ws_layout.expert_tile_offsets_offset) as *mut u32 };

        let stream = cuda::create_non_blocking_stream().expect("create non-blocking stream");

        // Capture: router -> quantize -> group_tokens -> persistent grouped fused SwiGLU GEMM.
        // Zero host syncs, zero host readbacks!
        cuda::begin_stream_capture(stream, cuda::CUDA_STREAM_CAPTURE_MODE_THREAD_LOCAL)
            .expect("begin capture");
        assert_eq!(
            unsafe {
                try_moe_router_topk_f32(
                    d_logits.ptr() as *const f32,
                    d_ids.ptr() as *mut i32,
                    d_w.ptr() as *mut f32,
                    n_experts as i32,
                    top_k as i32,
                    m as i32,
                    MoeGatingMode::SoftMax,
                    true,
                    1.0,
                    n_experts,
                    top_k,
                    top_k,
                    stream,
                )
            },
            0
        );
        assert_eq!(
            unsafe {
                try_moe_quantize_q81(
                    d_act.ptr() as *const f32,
                    d_q8.ptr(),
                    k as i32,
                    1,
                    m as i32,
                    k * 4,
                    k * 4,
                    stream,
                )
            },
            0
        );
        assert_eq!(
            unsafe {
                try_moe_group_tokens(
                    d_ids.ptr() as *const i32,
                    sorted_pairs,
                    expert_offsets,
                    expert_tile_offsets,
                    n_experts as i32,
                    top_k as i32,
                    m as i32,
                    top_k,
                    stream,
                )
            },
            0
        );
        assert_eq!(
            unsafe {
                try_moe_grouped_gemm(
                    kind,
                    d_up.ptr(),
                    d_gate.ptr(),
                    d_q8.ptr(),
                    sorted_pairs,
                    expert_offsets,
                    expert_tile_offsets,
                    d_dst.ptr() as *mut f32,
                    k as i32,
                    n_ff as i32,
                    n_experts as i32,
                    1,
                    top_k as i32,
                    grid_x,
                    row_bytes,
                    expert_bytes,
                    k * 4,
                    k * 4,
                    n_ff * 4,
                    top_k * n_ff * 4,
                    stream,
                )
            },
            0
        );
        let graph_exec = cuda::end_stream_capture(stream)
            .expect("end capture")
            .instantiate()
            .expect("instantiate graph");

        // Replay TWICE with completely different router logits (different dynamic experts!)
        // and verify both replays match the CPU reference.
        for replay in 0..2 {
            let logits: Vec<f32> = (0..m * n_experts).map(|_| rng.unit() * 3.0).collect();
            let act: Vec<f32> = (0..m * k).map(|_| rng.unit()).collect();
            let lbytes: Vec<u8> = logits.iter().flat_map(|x| x.to_le_bytes()).collect();
            let abytes: Vec<u8> = act.iter().flat_map(|x| x.to_le_bytes()).collect();
            f.device.upload(d_logits.addr, &lbytes, stream).unwrap();
            f.device.upload(d_act.addr, &abytes, stream).unwrap();
            graph_exec.launch(stream).expect("graph replay");
            cuda::synchronize_stream(stream).expect("sync stream");

            let (want_ids, want_w) =
                cpu_router(&logits, n_experts, top_k, m, MoeGatingMode::SoftMax, true, 1.0, None);
            let want_out = cpu_mul_mat_id(
                &up_deq,
                Some(&gate_deq),
                &act,
                &want_ids,
                k,
                n_ff,
                1,
                top_k,
                m,
                top_k,
                0.0,
            );
            assert_eq!(d_ids.read_i32(m * top_k), want_ids, "replay {replay} ids");
            assert_close(&format!("replay {replay} weights"), &d_w.read_f32(m * top_k), &want_w, 1e-5, 1e-5);
            assert_close(
                &format!("replay {replay} fused iq4_xs grouped gemm"),
                &d_dst.read_f32(m * top_k * n_ff),
                &want_out,
                1.5e-2,
                2e-2,
            );
        }
        drop(graph_exec);
        cuda::destroy_stream(stream).expect("destroy stream");
    }
}
