use makepad_ai_cuda::{
    ptx_library::Library,
    splash_llm::{decode::{decode_specs, DECODE_SPLASH_SOURCES}, KernelKey},
    splash_llm_moe::{moe_specs, MOE_SPLASH_SOURCES},
    splash_llm_nemochonk::{nemochonk_specs, NEMOCHONK_SPLASH_SOURCES},
};
use makepad_script::shader_ir_compute::PtxArch;

#[test]
fn nemochonk_ptx() {
    fn quant(key: &KernelKey) -> bool {
        ["_mxfp4", "_q2k", "_iq2xxs"].iter().any(|suffix| key.name.ends_with(suffix))
    }
    for (sources, keys) in [
        (NEMOCHONK_SPLASH_SOURCES, nemochonk_specs()),
        (DECODE_SPLASH_SOURCES, decode_specs().into_iter().filter(quant).collect()),
        (MOE_SPLASH_SOURCES, moe_specs().into_iter().filter(|k| quant(k)
            || matches!(k.name, "moe_router_topk_f32" | "relu_sqr_clamp_f32")).collect()),
    ] {
        let mut lib = Library::new(sources).unwrap();
        for arch in [PtxArch::Sm89, PtxArch::Sm120] {
            for key in &keys {
                let kernel = lib.compile_constants(key.name, arch, key.constants())
                    .unwrap_or_else(|e| panic!("{arch:?} {key:?}: {e}"));
                let ptx = kernel.code.as_text().unwrap();
                assert!(ptx.contains(".entry ") && !ptx.contains(".local"), "{arch:?} {key:?}");
                if quant(key) && (key.name.contains("mmvq") || key.name.contains("gemm")) {
                    assert!(ptx.contains("dp4a.s32.s32"), "{key:?}");
                    if key.name.ends_with("_mxfp4") { assert!(ptx.contains("prmt.b32")); }
                }
                if key.name == "gdp_recurrence_r3_d128_v64" {
                    assert!(ptx.contains(".reqntid 32, 8, 1"));
                    assert_eq!(ptx.matches("st.global.v4.f32").count(), 8);
                }
            }
        }
    }
}

#[test]
fn quant_metadata_matches_expert_layouts() {
    use makepad_ai_cuda::{llm_ops::*, splash_llm_moe::MoeWeightKind};
    for (id, kind, expected) in [
        (QUANT_MXFP4, MoeWeightKind::Mxfp4, (11, 17, 136)),
        (QUANT_Q2K, MoeWeightKind::Q2K, (12, 84, 84)),
        (QUANT_IQ2XXS, MoeWeightKind::Iq2Xxs, (13, 66, 66)),
    ] {
        let (bytes, width, _) = kind.layout();
        assert_eq!((id, bytes, bytes * (256 / width)), expected);
        // SAFETY: these metadata queries are pure integer lookups.
        unsafe {
            assert_eq!(quant_kind_routes(id), ROUTE_MMVQ);
            assert_eq!(quant_kind_block_bytes(id), expected.1 as i32);
            assert_eq!(quant_kind_bytes_per_256(id), expected.2 as i32);
            assert_eq!(quant_kind_mmq_ds4(id), 0);
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
mod live {
    use makepad_ai_cuda::{
        llm_ops as ops,
        ptx_driver::PtxDevice,
        splash_llm_moe::*,
        splash_llm_nemochonk::*,
    };
    use makepad_ai_loader::{quant::{f32_to_f16, f8_e4m3_to_f32}, quant_iq::dequantize_iq2_xxs};
    use std::{ptr::null_mut, sync::{Arc, Mutex}};

    static SERIAL: Mutex<()> = Mutex::new(());

    struct Gpu(Arc<PtxDevice>);
    struct Buf<'a>(&'a PtxDevice, u64);

    impl Gpu {
        fn bytes(&self, data: &[u8]) -> Buf<'_> {
            let ptr = self.0.alloc(data.len()).unwrap();
            self.0.upload(ptr, data, null_mut()).unwrap();
            Buf(&self.0, ptr)
        }
        fn zeros(&self, n: usize) -> Buf<'_> {
            self.bytes(&vec![0; n * 4])
        }
        fn floats(&self, values: &[f32]) -> Buf<'_> {
            self.bytes(&values.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<_>>())
        }
        fn ints(&self, values: &[i32]) -> Buf<'_> {
            self.bytes(&values.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<_>>())
        }
    }

    impl Buf<'_> {
        fn ptr<T>(&self) -> *mut T { self.1 as usize as *mut T }
        fn read(&self, n: usize) -> Vec<u8> {
            let mut data = vec![0; n];
            self.0.download(&mut data, self.1, null_mut()).unwrap();
            data
        }
        fn floats(&self, n: usize) -> Vec<f32> {
            self.read(4 * n).chunks_exact(4).map(|c| f32::from_le_bytes(c.try_into().unwrap())).collect()
        }
        fn ints(&self, n: usize) -> Vec<i32> {
            self.read(4 * n).chunks_exact(4).map(|c| i32::from_le_bytes(c.try_into().unwrap())).collect()
        }
    }

    impl Drop for Buf<'_> {
        fn drop(&mut self) { self.0.free(self.1).unwrap() }
    }

    fn gpu(test: impl FnOnce(&Gpu)) {
        let _lock = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        match PtxDevice::primary(0) {
            Ok(dev) => {
                dev.make_current().unwrap();
                test(&Gpu(dev));
            }
            Err(e) if cfg!(feature = "cuda") => panic!("CUDA required: {e}"),
            Err(_) => {}
        }
    }

    fn samples(n: usize, seed: u32) -> Vec<f32> {
        let mut x = seed;
        (0..n).map(|_| {
            x = x.wrapping_mul(1664525).wrapping_add(1013904223);
            (x >> 24) as f32 / 128.0 - 1.0
        }).collect()
    }

    fn close(label: &str, got: &[f32], want: &[f32], tol: f32) {
        assert_eq!(got.len(), want.len());
        for (i, (&a, &b)) in got.iter().zip(want).enumerate() {
            assert!((a - b).abs() < tol, "{label}[{i}] {a} vs {b}, tolerance {tol}");
        }
    }

    fn dot(a: &[f32], b: &[f32]) -> f32 {
        assert_eq!(a.len(), b.len());
        a.iter().zip(b).map(|(x, y)| x * y).sum()
    }

    fn activation(x: f32) -> f32 {
        (16.0 * (x / 16.0).tanh().max(0.0)).powi(2)
    }

    fn weights(kind: MoeWeightKind, blocks: usize) -> (Vec<u8>, Vec<f32>) {
        let (bytes, width, _) = kind.layout();
        let mut data: Vec<u8> = samples(blocks * bytes, 42).iter().map(|x| (x * 128.0 + 128.0) as u8).collect();
        let mut out = vec![0.0; blocks * width];
        for (i, (b, row)) in data.chunks_exact_mut(bytes).zip(out.chunks_exact_mut(width)).enumerate() {
            match kind {
                MoeWeightKind::Mxfp4 => {
                    b[0] = 121 + (i % 5) as u8;
                    for (j, x) in row.iter_mut().enumerate() {
                        let code = b[1 + j % 16] >> (4 * (j / 16)) & 15;
                        let mag = [0.0, 0.5, 1.0, 1.5, 2.0, 3.0, 4.0, 6.0][(code & 7) as usize];
                        *x = 2.0f32.powi(b[0] as i32 - 127) * if code < 8 { mag } else { -mag };
                    }
                }
                MoeWeightKind::Q2K => {
                    b[80..82].copy_from_slice(&f32_to_f16(1.0 / 128.0).to_le_bytes());
                    b[82..84].copy_from_slice(&f32_to_f16(1.0 / 64.0).to_le_bytes());
                    for (j, x) in row.iter_mut().enumerate() {
                        let sc = b[j / 16];
                        let q = b[16 + 32 * (j / 128) + j % 32] >> (2 * (j / 32 % 4)) & 3;
                        *x = f32::from(q * (sc & 15)) / 128.0 - f32::from(sc >> 4) / 64.0;
                    }
                }
                MoeWeightKind::Iq2Xxs => {
                    b[..2].copy_from_slice(&f32_to_f16(1.0 / 512.0).to_le_bytes());
                    dequantize_iq2_xxs(b, row);
                }
                _ => unreachable!(),
            }
        }
        (data, out)
    }

    #[test]
    fn quant_rows_mmvq_and_experts() {
        gpu(|gpu| unsafe {
            for (kind, id, k) in [
                (MoeWeightKind::Mxfp4, ops::QUANT_MXFP4, 96usize),
                (MoeWeightKind::Mxfp4, ops::QUANT_MXFP4, 512),
                (MoeWeightKind::Q2K, ops::QUANT_Q2K, 512),
                (MoeWeightKind::Iq2Xxs, ops::QUANT_IQ2XXS, 512),
            ] {
                let (n, m, e) = (5usize, 3usize, 2usize);
                let (bytes, width, _) = kind.layout();
                let row = k / width * bytes;
                let (raw, w) = weights(kind, n * e * k / width);
                let dw = gpu.bytes(&raw);
                let bf = gpu.zeros(w.len() / 2);
                assert_eq!(ops::dequant_rows_bf16(id, dw.ptr(), bf.ptr(), (n * e) as i32, k as i32, row, null_mut()), 0);
                let got: Vec<_> = bf.read(w.len() * 2).chunks_exact(2)
                    .map(|b| f32::from_bits(u32::from(u16::from_le_bytes([b[0], b[1]])) << 16)).collect();
                let rounded: Vec<_> = w.iter().map(|x| {
                    let bits = x.to_bits();
                    f32::from_bits((bits + 0x7fff + ((bits >> 16) & 1)) & 0xffff0000)
                }).collect();
                close("bf16", &got, &rounded, 1e-7);
                let indices = gpu.ints(&[9, 0, 4]);
                let gathered = gpu.zeros(3 * k);
                assert_eq!(ops::get_rows_quant(id, dw.ptr(), indices.ptr(), gathered.ptr(), k as i32,
                    3, row, 4 * k, null_mut()), 0);
                close("gather", &gathered.floats(3 * k), &[&w[9*k..], &w[..k], &w[4*k..5*k]].concat(), 1e-6);

                // Exact q8_1 activations, including the signed sum field.
                let x = samples(k * m, 844);
                let mut packed = Vec::new();
                for b in x.chunks_exact(32) {
                    packed.extend(f32_to_f16(1.0 / 128.0).to_le_bytes());
                    packed.extend(f32_to_f16(b.iter().sum()).to_le_bytes());
                    packed.extend(b.iter().map(|v| (v * 128.0) as i8 as u8));
                }
                let act = gpu.bytes(&packed);
                let mut dense = Vec::new();
                for col in x.chunks_exact(k) {
                    for r in w.chunks_exact(k) { dense.push(dot(col, r)) }
                }
                let out = gpu.zeros(dense.len());
                for batch in [1, m] {
                    assert_eq!(ops::mmv_quant_q81(id, dw.ptr(), act.ptr(), out.ptr(), k as i32,
                        (n * e) as i32, batch as i32, row, n * e, null_mut()), 0);
                    close("mmvq", &out.floats(batch * n * e), &dense[..batch * n * e], 2e-3);
                }
                let ids = [1, 0, 0, 1, 1, 0];
                let di = gpu.ints(&ids);
                let pairs = gpu.zeros(ids.len());
                let offsets = gpu.zeros(e + 1);
                let tiles = gpu.zeros(e + 1);
                assert_eq!(try_moe_group_tokens(di.ptr(), pairs.ptr(), offsets.ptr(), tiles.ptr(),
                    e as i32, 2, m as i32, 2, null_mut()), 0);
                let mut want = Vec::new();
                for (i, expert) in ids.iter().enumerate() {
                    let base = ((i / 2) * e + *expert as usize) * n;
                    want.extend_from_slice(&dense[base..base + n]);
                }
                for mode in [MoeActivation::Linear, MoeActivation::ReluSqrClamp] {
                    if matches!(mode, MoeActivation::ReluSqrClamp) {
                        want.iter_mut().for_each(|x| *x = activation(*x));
                    }
                    let indexed = gpu.zeros(want.len());
                    let grouped = gpu.zeros(want.len());
                    assert_eq!(try_mul_mat_id_mmvq_with_activation(kind, dw.ptr(), mode, act.ptr(),
                        di.ptr(), indexed.ptr(), k as i32, n as i32, 1, 2, m as i32, row, row * n,
                        k * 4, k * 4, 8, 4 * n, 8 * n, null_mut()), 0);
                    assert_eq!(try_moe_grouped_gemm_with_activation(kind, dw.ptr(), mode, act.ptr(),
                        pairs.ptr(), offsets.ptr(), tiles.ptr(), grouped.ptr(), k as i32, n as i32,
                        e as i32, 1, 2, 3, row, row * n, k * 4, k * 4, 4 * n, 8 * n, false, null_mut()), 0);
                    close("indexed", &indexed.floats(want.len()), &want, 2e-3);
                    close("grouped", &grouped.floats(want.len()), &want, 2e-3);
                }
            }
        })
    }

    #[test]
    fn routing_and_activation() {
        gpu(|gpu| unsafe {
            let z = [-32.0, -0.5, 0.0, 0.2, 3.0, 16.0, 1000.0];
            let dz = gpu.floats(&z);
            assert_eq!(try_relu_sqr_clamp_f32(dz.ptr(), dz.ptr(), z.len() as u32, null_mut()), 0);
            close("activation", &dz.floats(z.len()), &z.map(activation), 2e-4);
            let mut logits: Vec<_> = (0..512).map(|i| (i % 64) as f32 * 0.125 - 4.0).collect();
            let mut bias = vec![0.0; 512];
            // Expert 0 enters only in score space. Expert 1 needs its
            // correction in both spaces and must retain its low weight.
            bias[0] = 1.2;
            bias[1] = 9.0;
            logits[0] = 0.0;
            let dl = gpu.floats(&logits);
            let db = gpu.floats(&bias);
            let ids = gpu.zeros(10);
            let weights = gpu.zeros(10);
            for space in [MoeBiasSpace::Score, MoeBiasSpace::Logit] {
                assert_eq!(try_moe_router_topk_f32_with_bias_space(dl.ptr(), ids.ptr(), weights.ptr(),
                    512, 10, 1, true, 3.16, 512, 10, 10, db.ptr(), space, null_mut()), 0);
                let prob = |i: usize| 1.0 / (1.0 + (-logits[i]).exp());
                let rank = |i: usize| bias[i] + if space == MoeBiasSpace::Score { prob(i) } else { logits[i] };
                let mut order: Vec<_> = (0..512).collect();
                order.sort_by(|&a, &b| rank(b).total_cmp(&rank(a)));
                let expected: Vec<_> = order[..10].iter().map(|&i| i as i32).collect();
                assert_eq!(ids.ints(10), expected);
                let sum: f32 = order[..10].iter().copied().map(prob).sum();
                let want: Vec<_> = order[..10].iter().map(|&i| prob(i) / sum * 3.16).collect();
                close("router", &weights.floats(10), &want, 1e-6);
            }
        })
    }

    fn rms(x: &mut [f32], norm: &[f32]) {
        let denom = (dot(x, x) / x.len() as f32 + 1e-5).sqrt();
        for (v, w) in x.iter_mut().zip(norm) { *v = *v / denom * w }
    }

    #[test]
    fn residuals() {
        gpu(|gpu| unsafe {
            for d in [3072usize, 5632, 5639] {
                let w = [0.125, -0.5, 1.25];
                let dw = gpu.floats(&w);
                let norm = samples(d, 1);
                let dn = gpu.floats(&norm);
                let s = samples(6 * d, 7);
                let ds = gpu.floats(&s);
                let out = gpu.zeros(2 * d);
                let mut want = vec![0.0; 2 * d];
                for (row, x) in s.chunks_exact(3 * d).zip(want.chunks_exact_mut(d)) {
                    for i in 0..d { x[i] = w[0]*row[i] + w[1]*row[d+i] + w[2]*row[2*d+i] }
                    rms(x, &norm);
                }
                assert_eq!(try_wide_res_read_rms_f32(ds.ptr(), dw.ptr(), dn.ptr(), out.ptr(), d as u32, 2, null_mut()), 0);
                close("read", &out.floats(2 * d), &want, 2e-5);
                let mut mix = [0.93f32, 0.1, 0.04, -0.3, 0.91, 0.45, 0.27, 0.6, 0.87];
                for kind in [MixKind::F32, MixKind::Bf16] {
                    let dm = if kind == MixKind::F32 {
                        gpu.floats(&mix)
                    } else {
                        mix = mix.map(|v| f32::from_bits(v.to_bits() & 0xffff0000));
                        gpu.bytes(&mix.iter().flat_map(|x| ((x.to_bits() >> 16) as u16).to_le_bytes()).collect::<Vec<_>>())
                    };
                    let ds = gpu.floats(&s);
                    assert_eq!(try_wide_res_write_f32(ds.ptr(), dw.ptr(), dm.ptr(), kind, out.ptr(), d as u32, 2, null_mut()), 0);
                    let mut updated = Vec::new();
                    for (row, y) in s.chunks_exact(3 * d).zip(want.chunks_exact(d)) {
                        for r in 0..3 {
                            for i in 0..d {
                                let v: f32 = (0..3).map(|j| mix[r*3+j] * row[j*d+i]).sum();
                                updated.push(v + w[r] * y[i]);
                            }
                        }
                    }
                    close("write", &ds.floats(s.len()), &updated, 3e-5);
                }
            }
        })
    }

    #[test]
    fn gdp_decode_prefill_and_gate() {
        gpu(|gpu| unsafe {
            let (seqs, heads) = (2usize, 3usize);
            for tokens in [1usize, 5] {
                let count = seqs * tokens * heads;
                let mut q = samples(128 * count, 3);
                let mut k = samples(3 * 128 * count, 9);
                for x in q.chunks_exact_mut(128).chain(k.chunks_exact_mut(128)) {
                    let norm = dot(x, x).sqrt();
                    for v in x { *v /= norm }
                }
                let v = samples(3 * 64 * count, 8);
                let beta: Vec<_> = samples(3 * count, 10).iter().map(|x| 0.5 + 0.5 * x).collect();
                let g: Vec<_> = (0..count).map(|i| [-0.2, -25.0, -0.05][i % heads]).collect();
                let gate = samples(64 * count, 19);
                let norm = samples(64 * heads, 17);
                let (dq, dk, dv) = (gpu.floats(&q), gpu.floats(&k), gpu.floats(&v));
                let (db, dg) = (gpu.floats(&beta), gpu.floats(&g));
                let (dgate, dn) = (gpu.floats(&gate), gpu.floats(&norm));
                for floor in [0.0f32, -20.0, -0.5] {
                    let mut state = samples(seqs * heads * 64 * 128, 18);
                    let ds = gpu.floats(&state);
                    let dst = gpu.zeros(count * 64);
                    let mut want = vec![0.0; 64 * count];
                    for t in 0..tokens * seqs {
                        for h in 0..heads {
                            let idx = t * heads + h;
                            let decay = if floor < 0.0 { g[idx].clamp(floor, 0.0) } else { g[idx] }.exp();
                            for c in 0..64 {
                                let base = ((t / tokens * heads + h) * 64 + c) * 128;
                                let x = &mut state[base..base+128];
                                for a in &mut *x { *a *= decay }
                                for j in 0..3 {
                                    let step = (t * 3 + j) * heads + h;
                                    let key = &k[step*128..step*128+128];
                                    let delta = beta[step] * (v[step*64+c] - dot(x, key));
                                    for (a, b) in x.iter_mut().zip(key) { *a += b * delta }
                                }
                                want[idx*64+c] = dot(x, &q[idx*128..idx*128+128]) / 128.0f32.sqrt();
                            }
                        }
                    }
                    assert_eq!(try_gdp_recurrence_r3_d128_v64(ds.ptr(), dq.ptr(), dk.ptr(), dv.ptr(),
                        db.ptr(), dg.ptr(), dst.ptr(), heads as u32, tokens as u32, seqs as u32, floor, null_mut()), 0);
                    close("state", &ds.floats(state.len()), &state, 3e-6);
                    close("readout", &dst.floats(want.len()), &want, 2e-6);
                    for (x, z) in want.iter_mut().zip(&gate) { *x *= z / (1.0 + (-z).exp()) }
                    for (i, row) in want.chunks_exact_mut(64).enumerate() {
                        let j = (i % heads) * 64;
                        rms(row, &norm[j..j+64]);
                    }
                    assert_eq!(try_gdp_gate_norm_f32(dst.ptr(), dgate.ptr(), dn.ptr(), dst.ptr(),
                        heads as u32, (seqs * tokens) as u32, null_mut()), 0);
                    close("gate", &dst.floats(want.len()), &want, 2e-5);
                }
            }
        })
    }

    fn cache(gpu: &Gpu, kind: CacheKind, rows: usize, d: usize, seed: u32) -> (Buf<'_>, Buf<'_>, Vec<f32>) {
        let scale: Vec<_> = (0..rows).map(|p| if p % 2 == 0 { 0.5 } else { 1.0 }).collect();
        let data = samples(rows * d, seed);
        if kind == CacheKind::F16 {
            let bytes: Vec<_> = data.iter().flat_map(|x| f32_to_f16(*x).to_le_bytes()).collect();
            return (gpu.bytes(&bytes), gpu.floats(&scale), data);
        }
        let bytes: Vec<_> = data.iter().map(|x| {
            let mag = 32 + (x.abs() * 24.0) as u8;
            if *x < 0.0 { mag | 128 } else { mag }
        }).collect();
        let values = bytes.iter().enumerate().map(|(i, b)| {
            let x = f8_e4m3_to_f32(*b);
            if kind == CacheKind::Fp8Scaled { x * scale[i / d] } else { x }
        }).collect();
        (gpu.bytes(&bytes), gpu.floats(&scale), values)
    }

    fn attention(q: &[f32], k: &[f32], v: &[f32], ids: &[usize]) -> Vec<f32> {
        let mut out = vec![0.0; q.len()];
        for (query, dst) in q.chunks_exact(256).zip(out.chunks_exact_mut(256)) {
            let logits: Vec<_> = ids.iter().map(|&i| dot(query, &k[i*256..i*256+256]) / 16.0).collect();
            let max = logits.iter().copied().fold(f32::NEG_INFINITY, f32::max);
            let mut sum = 0.0;
            for (logit, &i) in logits.iter().zip(ids) {
                let w = (logit - max).exp();
                sum += w;
                for (y, x) in dst.iter_mut().zip(&v[i*256..i*256+256]) { *y += w * x }
            }
            for y in dst { *y /= sum }
        }
        out
    }

    #[test]
    fn causal_indexer_selection_and_mqa() {
        gpu(|gpu| unsafe {
            let stride = 4127usize;
            let positions = [0, 76, 2047, 2048, stride as i32 - 1];
            let tokens = positions.len();
            let pos = gpu.ints(&positions);
            for (kind, idx, heads) in [(CacheKind::F16, 4usize, 16usize), (CacheKind::Fp8, 8, 32),
                (CacheKind::Fp8Scaled, 4, 16)] {
                let (ki, si, keys) = cache(gpu, kind, stride, 128, 99);
                let mut qi = samples(tokens * idx * 128, 77);
                // Quantized inputs make ties exact even across reduction trees.
                for x in &mut qi { *x = (*x * 8.0).round() / 8.0 }
                let weights: Vec<_> = (0..idx*tokens).map(|i| [0.125, -0.5, 0.25, 0.5][i % 4]).collect();
                let (dqi, dw) = (gpu.floats(&qi), gpu.floats(&weights));
                let scores = gpu.zeros(tokens * stride);
                let selected = gpu.zeros(tokens * 2048);
                assert_eq!(try_nemochonk_indexer_score_f32(dqi.ptr(), dw.ptr(), ki.ptr(), si.ptr(), kind,
                    pos.ptr(), scores.ptr(), idx as u32, stride as u32, tokens as u32, null_mut()), 0);
                assert_eq!(try_nemochonk_select_topk_2048_i32(scores.ptr(), pos.ptr(), selected.ptr(),
                    stride as u32, tokens as u32, null_mut()), 0);
                let got_scores = scores.floats(tokens * stride);
                let got_ids = selected.ints(tokens * 2048);
                let (dk, sk, k) = cache(gpu, kind, stride, 256, 52);
                let (dv, sv, v) = cache(gpu, kind, stride, 256, 29);
                let q = samples(tokens * heads * 256, 23);
                let dq = gpu.floats(&q);
                let dst = gpu.zeros(q.len());
                assert_eq!(try_nemochonk_sparse_mqa_d256(dq.ptr(), dk.ptr(), dv.ptr(), sk.ptr(), sv.ptr(), kind,
                    pos.ptr(), selected.ptr(), dst.ptr(), heads as u32, tokens as u32, null_mut()), 0);
                let got = dst.floats(q.len());
                for (t, &p) in positions.iter().enumerate() {
                    let end = p as usize + 1;
                    let mut ids: Vec<_> = (0..end).collect();
                    if end > 2048 {
                        let mut want = vec![0.0; end];
                        for (i, key) in keys.chunks_exact(128).take(end).enumerate() {
                            for h in t*idx..(t+1)*idx {
                                want[i] += weights[h] * dot(&qi[h*128..h*128+128], key).max(0.0);
                            }
                        }
                        close("indexer", &got_scores[t*stride..t*stride+end], &want, 1e-6);
                        ids.sort_by(|&a, &b| want[b].partial_cmp(&want[a]).unwrap());
                        ids.truncate(2048);
                    }
                    for (i, &id) in ids.iter().enumerate() {
                        assert_eq!(got_ids[t*2048+i], id as i32, "{kind:?} row {t} rank {i}");
                    }
                    let row = t*heads*256..(t+1)*heads*256;
                    let want = attention(&q[row.clone()], &k, &v, &ids);
                    close("NoPE MQA", &got[row], &want, 1e-5);
                }
            }
        })
    }

    #[cfg(makepad_ai_cuda_kernels)]
    #[test]
    fn graph_replay_across_dense_boundary() {
        use makepad_ai_cuda::driver as cuda;
        use std::ptr::null;
        gpu(|gpu| unsafe {
            preload_llm_nemochonk_kernels(0).unwrap();
            preload_llm_moe_kernels(0).unwrap();
            // Set the low two bytes of the last position in one asynchronous memset.
            let n = 0x0808usize + 1;
            let pos = gpu.ints(&[0]);
            let (k, _, _) = cache(gpu, CacheKind::F16, n, 256, 80);
            let (v, _, values) = cache(gpu, CacheKind::F16, n, 256, 81);
            let q = gpu.zeros(16 * 256);
            let weights = gpu.floats(&[1.0; 4]);
            let scores = gpu.zeros(n);
            let ids = gpu.zeros(2048);
            let out = gpu.zeros(16 * 256);
            let state = gpu.floats(&vec![1.0; 128 * 64]);
            let decay = gpu.floats(&[-0.5]);
            let readout = gpu.zeros(64);
            let stream = cuda::create_non_blocking_stream().unwrap();
            cuda::begin_stream_capture(stream, cuda::CUDA_STREAM_CAPTURE_MODE_THREAD_LOCAL).unwrap();
            assert_eq!(try_nemochonk_indexer_score_f32(q.ptr(), weights.ptr(), k.ptr(), null(), CacheKind::F16,
                pos.ptr(), scores.ptr(), 4, n as u32, 1, stream), 0);
            assert_eq!(try_nemochonk_select_topk_2048_i32(scores.ptr(), pos.ptr(), ids.ptr(), n as u32, 1, stream), 0);
            assert_eq!(try_nemochonk_sparse_mqa_d256(q.ptr(), k.ptr(), v.ptr(), null(), null(), CacheKind::F16,
                pos.ptr(), ids.ptr(), out.ptr(), 16, 1, stream), 0);
            assert_eq!(try_relu_sqr_clamp_f32(out.ptr(), out.ptr(), 16 * 256, stream), 0);
            // Zero keys and beta isolate exactly one decay per replay.
            assert_eq!(try_gdp_recurrence_r3_d128_v64(state.ptr(), q.ptr(), q.ptr(), q.ptr(),
                q.ptr(), decay.ptr(), readout.ptr(), 1, 1, 1, 0.0, stream), 0);
            let graph = cuda::end_stream_capture(stream).unwrap().instantiate().unwrap();
            // The position changes on the same stream. No readback or host
            // synchronization occurs between launches.
            graph.launch(stream).unwrap();
            gpu.0.memset_u8(pos.1, 8, 2, stream).unwrap();
            graph.launch(stream).unwrap();
            cuda::synchronize_stream(stream).unwrap();
            close("two decays", &state.floats(128 * 64), &vec![(-1.0f32).exp(); 128 * 64], 1e-6);
            assert_eq!(ids.ints(2048), (0..2048).collect::<Vec<i32>>());
            let mut avg = vec![0.0; 256];
            for row in values.chunks_exact(256).take(2048) {
                for (s, v) in avg.iter_mut().zip(row) { *s += v / 2048.0 }
            }
            let want: Vec<_> = avg.into_iter().map(activation).collect();
            close("replay", &out.floats(16 * 256), &want.repeat(16), 1e-6);
            drop(graph);
            cuda::destroy_stream(stream).unwrap();
        })
    }
}
