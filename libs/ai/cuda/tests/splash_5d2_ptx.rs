//! Slice 5d2 prefill MMQ (`kernels/splash/llm_mmq.splash`): offline PTX emission checks
//! for every launched specialization, then (Linux/Windows with a driver) parity of the
//! q8_1_mmq quantizers and the six MMQ kinds against CPU references.
use makepad_ai_cuda::ptx_library::Library;
use makepad_ai_cuda::splash_llm_mmq::{mmq_specs, MMQ_SPLASH_SOURCES};
use makepad_script::shader_ir_compute::PtxArch;

#[test]
fn emit_all_5d2_kernels_clean_ptx() {
    let mut lib = Library::new(MMQ_SPLASH_SOURCES).unwrap();
    let specs = mmq_specs();
    assert_eq!(specs.len(), 16, "2 quantizers + 2 x (6 kinds + fixup)");
    for arch in [PtxArch::Sm80, PtxArch::Sm120] {
        for key in &specs {
            let what = format!("{} {:?} {arch:?}", key.name, key.constants());
            let kernel = lib.compile_constants(key.name, arch, key.constants()).unwrap_or_else(|e| panic!("{what}: {e}"));
            let ptx = kernel.code.as_text().unwrap();
            assert!(!ptx.contains(".local ") && !ptx.contains("ld.local") && !ptx.contains("st.local"), "{what}: .local memory");
            if key.name.starts_with("quantize_mmq_") {
                assert!(ptx.contains(".reqntid 128, 1, 1"), "{what}: workgroup");
                assert!(ptx.contains("div.rn.f32") && !ptx.contains("activemask"), "{what}: scale division, full warps");
                assert!(!ptx.contains("ld.global.v4"), "{what}: x is only 4-byte aligned");
                assert_eq!(ptx.contains("cvt.rn.f16x2.f32"), key.name.ends_with("ds4"), "{what}: half2 (d, sum)");
            } else if key.name == "mmq_fixup" {
                assert!(!ptx.contains("mma.sync") && !ptx.contains("bar.sync"), "{what}: fixup is a plain reduction");
            } else {
                let k32 = !matches!(key.name, "mmq_q6k" | "mmq_q3k");
                let mma = if k32 {
                    "mma.sync.aligned.m16n8k32.row.col.s32.s8.s8.s32"
                } else {
                    "mma.sync.aligned.m16n8k16.row.col.s32.s8.s8.s32"
                };
                // B pairs two 8-column blocks per ldmatrix: .x4 for K = 32, .x2 for K = 16.
                let b_load = if k32 { "ldmatrix.sync.aligned.m8n8.x4.shared.b16" } else { "ldmatrix.sync.aligned.m8n8.x2.shared.b16" };
                for op in [mma, b_load, "cp.async.cg.shared.global", "cp.async.wait_all;", ".minnctapersm 1"] {
                    assert!(ptx.contains(op), "{what}: missing {op}");
                }
                // 128 rows x (76 | 84) words of weights + two planes of 128 columns x 36 words of activations.
                let shared = if key.name == "mmq_q3k" { 79_872 } else { 75_776 };
                assert_eq!((kernel.layout.shared_bytes, kernel.layout.dynamic_shared_bytes), (shared, shared), "{what}: shared");
                assert!(ptx.contains(".extern .shared .align 16 .b8 _mp_dyn_smem[]"), "{what}: dynamic shared");
                if key.name.starts_with("mmq_iq4") {
                    assert!(ptx.contains("prmt.b32"), "{what}: inline iq4_nl codebook");
                }
                // A matrix load whose 16-byte alignment is not proven tests (base | stride) & 15.
                let lines: Vec<&str> = ptx.lines().map(str::trim).collect();
                for (line, pair) in lines.windows(2).enumerate() {
                    let or_dst = pair[0].strip_prefix("or.b32 ").or_else(|| pair[0].strip_prefix("or.b64 "))
                        .and_then(|rest| rest.split(',').next());
                    let tests_or = or_dst.is_some_and(|dst| {
                        (pair[1].starts_with("and.b32 ") || pair[1].starts_with("and.b64 "))
                            && pair[1].ends_with(&format!(", {dst}, 15;"))
                    });
                    if tests_or {
                        let context = ptx.lines().skip(line.saturating_sub(2)).take(20).collect::<Vec<_>>();
                        panic!("{what}: runtime alignment check\n{}", context.join("\n"));
                    }
                }
            }
        }
    }
}

/// Arguments the Splash ops reject before touching a device: answered everywhere.
#[test]
fn mmq_validation_rejects_bad_arguments() {
    use makepad_ai_cuda::llm_ops::{QUANT_IQ3S, QUANT_IQ4NL, QUANT_Q4K, QUANT_Q80};
    use makepad_ai_cuda::splash_llm_mmq::{try_mmq_kind_j128, try_quantize_mmq_d4, try_quantize_mmq_ds4};
    use std::ptr::null_mut;
    let (x, y, dst) = (8usize as *const std::ffi::c_void, 16usize as *const std::ffi::c_void, 32usize as *mut f32);
    // (kind, k, n, m, stride_row_x, stride_col_dst)
    for (kind, k, n, m, srx, scd, why) in [
        (QUANT_Q4K, 256, 128, 100, 1, 128, "m % 128 != 0"),
        (QUANT_Q4K, 256, 128, 0, 1, 128, "m == 0"),
        (QUANT_Q4K, 128, 128, 128, 1, 128, "k % 256 != 0"),
        (QUANT_Q4K, 0, 128, 128, 1, 128, "k == 0"),
        (QUANT_Q4K, 256, 0, 128, 1, 128, "n == 0"),
        (QUANT_Q4K, 512, 128, 128, 1, 128, "stride_row_x below k / 256"),
        (QUANT_IQ4NL, 256, 128, 128, 7, 128, "iq4_nl stride_row_x below k / 32"),
        (QUANT_Q4K, 256, 130, 128, 1, 129, "stride_col_dst < n"),
        (QUANT_IQ3S, 256, 128, 128, 1, 128, "iq3_s has no MMQ route"),
        (QUANT_Q80, 256, 128, 128, 8, 128, "q8_0 has no MMQ route"),
        (99, 256, 128, 128, 1, 128, "unknown kind"),
    ] {
        let status = unsafe { try_mmq_kind_j128(kind, x, y, dst, k, n, m, srx, scd, 0, null_mut(), null_mut()) };
        assert_eq!(status, 1, "mmq_kind_j128: {why}");
    }
    // Base alignment: `x` in 32-bit words (q4_K, q5_K, iq4_xs) or 16-bit halves, `y`
    // in 32-bit words.
    for (kind, x, y, why) in [
        (QUANT_Q4K, 10usize, 16usize, "x % 4 for a word kind"),
        (QUANT_IQ4NL, 9, 16, "x % 2 for a halfword kind"),
        (QUANT_IQ4NL, 10, 18, "y % 4"),
    ] {
        let (x, y) = (x as *const std::ffi::c_void, y as *const std::ffi::c_void);
        let status = unsafe { try_mmq_kind_j128(kind, x, y, dst, 256, 128, 128, 8, 128, 0, null_mut(), null_mut()) };
        assert_eq!(status, 1, "mmq_kind_j128: {why}");
    }
    for (k, m, stride_col, why) in
        [(0, 1, 128, "k == 0"), (100, 1, 128, "k % 128"), (128, 0, 128, "m == 0"), (256, 1, 128, "stride_col < k"), (128, 1, 130, "stride_col % 4")]
    {
        let (x, y) = (8usize as *const f32, 16usize as *mut std::ffi::c_void);
        assert_eq!(unsafe { try_quantize_mmq_ds4(x, y, k, m, stride_col, null_mut()) }, 1, "quantize_mmq_ds4: {why}");
        assert_eq!(unsafe { try_quantize_mmq_d4(x, y, k, m, stride_col, null_mut()) }, 1, "quantize_mmq_d4: {why}");
    }
    let (x, y) = (8usize as *const f32, 18usize as *mut std::ffi::c_void);
    assert_eq!(unsafe { try_quantize_mmq_ds4(x, y, 128, 1, 128, null_mut()) }, 1, "quantize_mmq_ds4: y % 4");
    assert_eq!(unsafe { try_quantize_mmq_d4(x, y, 128, 1, 128, null_mut()) }, 1, "quantize_mmq_d4: y % 4");
}

/// CPU references: the q8_1_mmq quantizer bit for bit, and the GGUF dequantizers
/// (ggml-quants.c) the MMQ result is checked against.
#[cfg_attr(not(any(target_os = "linux", target_os = "windows")), allow(dead_code))]
mod reference {
    pub const KVALUES_IQ4NL: [i8; 16] = [-127, -104, -83, -65, -49, -35, -22, -10, 1, 13, 25, 38, 53, 69, 89, 113];
    // llm_ops kinds served by MMQ.
    pub const KINDS: [(i32, &str); 6] = [(0, "q4_K"), (1, "q5_K"), (2, "q6_K"), (4, "q3_K"), (5, "iq4_xs"), (6, "iq4_nl")];

    pub fn f16_to_f32(h: u16) -> f32 {
        let sign = ((h >> 15) as u32) << 31;
        let exp = ((h >> 10) & 31) as u32;
        let man = (h & 1023) as u32;
        let bits = match (exp, man) {
            (0, 0) => sign,
            (0, m) => {
                let shift = m.leading_zeros() - 21;
                sign | ((113 - shift) << 23) | (((m << shift) & 1023) << 13)
            }
            (31, m) => sign | 0x7f80_0000 | (m << 13),
            (e, m) => sign | ((e + 112) << 23) | (m << 13),
        };
        f32::from_bits(bits)
    }

    /// Round to nearest even, as `__float2half_rn` (finite inputs).
    pub fn f32_to_f16(v: f32) -> u16 {
        let bits = v.to_bits();
        let sign = ((bits >> 16) & 0x8000) as u16;
        let exp = ((bits >> 23) & 255) as i32;
        let man = bits & 0x7f_ffff;
        if exp == 255 {
            return sign | if man == 0 { 0x7c00 } else { 0x7e00 };
        }
        let e = exp - 127 + 15;
        if e >= 31 {
            return sign | 0x7c00;
        }
        let (m, shift) = if e <= 0 {
            if e < -10 {
                return sign;
            }
            (man | 0x80_0000, (14 - e) as u32)
        } else {
            (man, 13)
        };
        let base = if e <= 0 { 0u32 } else { (e as u32) << 10 };
        let half = 1u32 << (shift - 1);
        let rest = m & ((1 << shift) - 1);
        let mut out = base + (m >> shift);
        if rest > half || (rest == half && (out & 1) == 1) {
            out += 1;
        }
        sign | out as u16
    }

    pub struct Rng(pub u64);
    impl Rng {
        pub fn next(&mut self) -> u32 {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (self.0 >> 33) as u32
        }
        pub fn unit(&mut self) -> f32 {
            (self.next() % 2_000_001) as f32 / 1_000_000.0 - 1.0
        }
        pub fn bytes(&mut self, n: usize) -> Vec<u8> {
            (0..n).map(|_| self.next() as u8).collect()
        }
    }

    /// (block bytes, values per block)
    pub fn block_shape(kind: i32) -> (usize, usize) {
        match kind {
            0 => (144, 256),
            1 => (176, 256),
            2 => (210, 256),
            4 => (110, 256),
            5 => (136, 256),
            6 => (18, 32),
            _ => unreachable!(),
        }
    }

    fn put_half(b: &mut [u8], at: usize, v: f32) {
        b[at..at + 2].copy_from_slice(&f32_to_f16(v).to_le_bytes());
    }

    /// `blocks` random blocks of `kind`, every scale a modest finite half.
    pub fn random_blocks(rng: &mut Rng, kind: i32, blocks: usize) -> Vec<u8> {
        let (bytes, _) = block_shape(kind);
        let mut out = rng.bytes(blocks * bytes);
        for b in out.chunks_mut(bytes) {
            let d = 0.002 + 0.01 * (rng.next() % 1000) as f32 / 1000.0;
            match kind {
                0 | 1 => {
                    put_half(b, 0, d);
                    put_half(b, 2, d * 0.5);
                }
                2 => put_half(b, 208, d),
                4 => put_half(b, 108, d),
                _ => put_half(b, 0, d),
            }
        }
        out
    }

    fn half_at(b: &[u8], at: usize) -> f32 {
        f16_to_f32(u16::from_le_bytes([b[at], b[at + 1]]))
    }

    fn scale_min_k4(j: usize, q: &[u8]) -> (u8, u8) {
        if j < 4 {
            (q[j] & 63, q[j + 4] & 63)
        } else {
            ((q[j + 4] & 0xF) | ((q[j - 4] >> 6) << 4), (q[j + 4] >> 4) | ((q[j] >> 6) << 4))
        }
    }

    /// One block's values (ggml dequantize_row_*) in f64, and for q4_K / q5_K the
    /// values' scale part with llama.cpp's half2 (d*sc, -dmin*m) rounding and the
    /// eight -dmin*m terms the activation sums multiply (empty otherwise).
    pub fn weight_terms(kind: i32, b: &[u8]) -> (Vec<f64>, Vec<f64>) {
        let mut y = Vec::with_capacity(256);
        let mut mins = Vec::new();
        let h16 = |v: f32| f16_to_f32(f32_to_f16(v)) as f64;
        match kind {
            0 | 1 => {
                let (d, dmin) = (half_at(b, 0), half_at(b, 2));
                let scales = &b[4..16];
                let (qh, ql) = if kind == 1 { (&b[16..48], &b[48..176]) } else { (&b[0..0], &b[16..144]) };
                for j in 0..4 {
                    for (half, sb) in [(0, 2 * j), (1, 2 * j + 1)] {
                        let (sc, m) = scale_min_k4(sb, scales);
                        let dx = h16(d * sc as f32);
                        mins.push(-h16(dmin * m as f32));
                        for l in 0..32 {
                            let q = if half == 0 { ql[32 * j + l] & 0xF } else { ql[32 * j + l] >> 4 };
                            let hi = if kind == 1 && qh[l] & ((1 + half) << (2 * j)) != 0 { 16.0 } else { 0.0 };
                            y.push(dx * (q as f64 + hi));
                        }
                    }
                }
            }
            2 => {
                let d = half_at(b, 208) as f64;
                let mut out = [0.0; 256];
                for n in 0..2 {
                    let ql = &b[64 * n..];
                    let qh = &b[128 + 32 * n..];
                    let sc = &b[192 + 8 * n..];
                    for l in 0..32 {
                        let is = l / 16;
                        let q1 = ((ql[l] & 0xF) | ((qh[l] & 3) << 4)) as i32 - 32;
                        let q2 = ((ql[l + 32] & 0xF) | (((qh[l] >> 2) & 3) << 4)) as i32 - 32;
                        let q3 = ((ql[l] >> 4) | (((qh[l] >> 4) & 3) << 4)) as i32 - 32;
                        let q4 = ((ql[l + 32] >> 4) | (((qh[l] >> 6) & 3) << 4)) as i32 - 32;
                        out[128 * n + l] = d * sc[is] as i8 as f64 * q1 as f64;
                        out[128 * n + l + 32] = d * sc[is + 2] as i8 as f64 * q2 as f64;
                        out[128 * n + l + 64] = d * sc[is + 4] as i8 as f64 * q3 as f64;
                        out[128 * n + l + 96] = d * sc[is + 6] as i8 as f64 * q4 as f64;
                    }
                }
                y.extend(out);
            }
            4 => {
                let d = half_at(b, 108) as f64;
                let hm = &b[0..32];
                let qs = &b[32..96];
                let mut aux = [0u32; 4];
                for i in 0..3 {
                    aux[i] = u32::from_le_bytes(b[96 + 4 * i..100 + 4 * i].try_into().unwrap());
                }
                let (k1, k2) = (0x0303_0303u32, 0x0f0f_0f0fu32);
                let tmp = aux[2];
                aux[2] = ((aux[0] >> 4) & k2) | (((tmp >> 4) & k1) << 4);
                aux[3] = ((aux[1] >> 4) & k2) | (((tmp >> 6) & k1) << 4);
                aux[0] = (aux[0] & k2) | ((tmp & k1) << 4);
                aux[1] = (aux[1] & k2) | (((tmp >> 2) & k1) << 4);
                let scales: Vec<i8> = aux.iter().flat_map(|w| w.to_le_bytes()).map(|x| x as i8).collect();
                let mut is = 0;
                let mut m = 1u8;
                for n in 0..2 {
                    let q = &qs[32 * n..];
                    let mut shift = 0;
                    for _ in 0..4 {
                        for half in 0..2 {
                            let dl = d * (scales[is] as i32 - 32) as f64;
                            is += 1;
                            for l in 0..16 {
                                let at = l + 16 * half;
                                let v = ((q[at] >> shift) & 3) as i32 - if hm[at] & m != 0 { 0 } else { 4 };
                                y.push(dl * v as f64);
                            }
                        }
                        shift += 2;
                        m <<= 1;
                    }
                }
            }
            5 => {
                let d = half_at(b, 0) as f64;
                let sh = u16::from_le_bytes([b[2], b[3]]) as u32;
                for ib in 0..8 {
                    let ls = ((b[4 + ib / 2] >> (4 * (ib % 2))) & 0xF) as i32 | ((((sh >> (2 * ib)) & 3) as i32) << 4);
                    let dl = d * (ls - 32) as f64;
                    let qs = &b[8 + 16 * ib..];
                    let mut out = [0.0; 32];
                    for j in 0..16 {
                        out[j] = dl * KVALUES_IQ4NL[(qs[j] & 0xF) as usize] as f64;
                        out[j + 16] = dl * KVALUES_IQ4NL[(qs[j] >> 4) as usize] as f64;
                    }
                    y.extend(out);
                }
            }
            6 => {
                let d = half_at(b, 0) as f64;
                let mut out = [0.0; 32];
                for j in 0..16 {
                    out[j] = d * KVALUES_IQ4NL[(b[2 + j] & 0xF) as usize] as f64;
                    out[j + 16] = d * KVALUES_IQ4NL[(b[2 + j] >> 4) as usize] as f64;
                }
                y.extend(out);
            }
            _ => unreachable!(),
        }
        (y, mins)
    }

    /// The q8_1_mmq blocks of `m` columns of `k` values (columns `stride` floats apart in
    /// `x`) as the GPU stores them, bit for bit: llama.cpp's quantize_mmq_q8_1 with the
    /// eight-lane butterfly max and sum and roundf.
    pub fn quantize_mmq(x: &[f32], k: usize, m: usize, stride: usize, ds4: bool) -> Vec<u8> {
        let mut out = vec![0u8; k / 128 * m * 144];
        for c in 0..m {
            for kb in 0..k / 128 {
                let blk = &mut out[(kb * m + c) * 144..][..144];
                for g in 0..4 {
                    let v = &x[c * stride + kb * 128 + 32 * g..][..32];
                    // Lane l holds v[4l..4l+4]; xor 4, 2, 1 butterflies.
                    let mut amax: Vec<f32> = (0..8).map(|l| v[4 * l..4 * l + 4].iter().fold(0.0f32, |a, x| a.max(x.abs()))).collect();
                    let mut sum: Vec<f32> = (0..8).map(|l| v[4 * l] + v[4 * l + 1] + v[4 * l + 2] + v[4 * l + 3]).collect();
                    for off in [4, 2, 1] {
                        amax = (0..8).map(|l| amax[l].max(amax[l ^ off])).collect();
                        sum = (0..8).map(|l| sum[l] + sum[l ^ off]).collect();
                    }
                    let d_inv = if amax[0] > 0.0 { 127.0 / amax[0] } else { 0.0 };
                    let d = if d_inv > 0.0 { 1.0 / d_inv } else { 0.0 };
                    let scale = if ds4 {
                        (f32_to_f16(d) as u32) | ((f32_to_f16(sum[0]) as u32) << 16)
                    } else {
                        d.to_bits()
                    };
                    blk[4 * g..4 * g + 4].copy_from_slice(&scale.to_le_bytes());
                    for (i, &xv) in v.iter().enumerate() {
                        blk[16 + 32 * g + i] = (xv * d_inv).round() as i8 as u8;
                    }
                }
            }
        }
        out
    }

    /// `dst[c][r]` and its term magnitude for `n` weight rows (`stride` blocks apart) of
    /// `kind` against the q8_1_mmq columns `y` (as the quantizer stored them).
    pub fn mmq(kind: i32, w: &[u8], stride: usize, n: usize, y: &[u8], k: usize, m: usize) -> (Vec<f64>, Vec<f64>) {
        mmq_rows(kind, w, stride, &(0..n).collect::<Vec<_>>(), y, k, m)
    }

    /// As `mmq` for the weight rows `picked` only: `[c * picked.len() + i]` is column
    /// `c` of row `picked[i]`.
    pub fn mmq_rows(kind: i32, w: &[u8], stride: usize, picked: &[usize], y: &[u8], k: usize, m: usize) -> (Vec<f64>, Vec<f64>) {
        let (bytes, per) = block_shape(kind);
        let ds4 = kind <= 1;
        let n = picked.len();
        let rows: Vec<(Vec<f64>, Vec<f64>)> = picked
            .iter()
            .map(|&r| {
                let (mut vals, mut mins) = (Vec::new(), Vec::new());
                for b in w[r * stride * bytes..].chunks(bytes).take(k / per) {
                    let (v, mn) = weight_terms(kind, b);
                    vals.extend(v);
                    mins.extend(mn);
                }
                (vals, mins)
            })
            .collect();
        let (mut want, mut mag) = (vec![0.0; m * n], vec![0.0; m * n]);
        for c in 0..m {
            // Per 32 values: (d, sum) and the 32 codes.
            let mut dy = vec![0.0f64; k / 32];
            let mut sy = vec![0.0f64; k / 32];
            let mut qy = vec![0.0f64; k];
            for kb in 0..k / 128 {
                let blk = &y[(kb * m + c) * 144..][..144];
                for g in 0..4 {
                    let word = u32::from_le_bytes(blk[4 * g..4 * g + 4].try_into().unwrap());
                    if ds4 {
                        dy[kb * 4 + g] = f16_to_f32(word as u16) as f64;
                        sy[kb * 4 + g] = f16_to_f32((word >> 16) as u16) as f64;
                    } else {
                        dy[kb * 4 + g] = f32::from_bits(word) as f64;
                    }
                }
                for i in 0..128 {
                    qy[kb * 128 + i] = blk[16 + i] as i8 as f64;
                }
            }
            for (r, (vals, mins)) in rows.iter().enumerate() {
                let (mut s, mut a) = (0.0, 0.0);
                for v in 0..k {
                    let t = vals[v] * dy[v / 32] * qy[v];
                    s += t;
                    a += t.abs();
                }
                for (g, &mn) in mins.iter().enumerate() {
                    s += mn * sy[g];
                    a += (mn * sy[g]).abs();
                }
                want[c * n + r] = s;
                mag[c * n + r] = a;
            }
        }
        (want, mag)
    }
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
mod gpu {
    use super::reference::*;
    use makepad_ai_cuda::{
        llm_ops,
        ptx_driver::{CUdeviceptr, PtxDevice},
    };
    use std::ffi::c_void;
    use std::ptr::null_mut;
    use std::sync::{Arc, Mutex, MutexGuard};

    /// One parity test at a time on the shared primary context.
    static SERIAL: Mutex<()> = Mutex::new(());

    pub struct Fixture {
        pub device: Arc<PtxDevice>,
        _serial: MutexGuard<'static, ()>,
    }

    impl Fixture {
        pub fn new() -> Self {
            let guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
            let device = PtxDevice::primary(0).expect("CUDA PTX driver");
            device.make_current().unwrap();
            Self { device, _serial: guard }
        }
        pub fn bytes(&self, data: &[u8]) -> Buffer {
            let address = self.device.alloc(data.len().max(4)).unwrap();
            self.device.upload(address, data, null_mut()).unwrap();
            Buffer { device: self.device.clone(), address, len: data.len() }
        }
        pub fn f32s(&self, data: &[f32]) -> Buffer {
            self.bytes(&data.iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<_>>())
        }
        pub fn zeros(&self, len: usize) -> Buffer {
            self.bytes(&vec![0; len])
        }
    }

    pub struct Buffer {
        device: Arc<PtxDevice>,
        pub address: CUdeviceptr,
        len: usize,
    }

    impl Buffer {
        pub fn ptr(&self) -> *mut c_void {
            self.address as usize as *mut c_void
        }
        pub fn read(&self) -> Vec<u8> {
            let mut out = vec![0; self.len];
            self.device.download(&mut out, self.address, null_mut()).unwrap();
            out
        }
        pub fn f32s(&self) -> Vec<f32> {
            self.read().chunks_exact(4).map(|c| f32::from_le_bytes(c.try_into().unwrap())).collect()
        }
        pub fn fill(&self, byte: u8) {
            self.device.memset_u8(self.address, byte, self.len, null_mut()).unwrap();
        }
    }

    impl Drop for Buffer {
        fn drop(&mut self) {
            self.device.free(self.address).unwrap();
        }
    }

    fn quantize(kind_ds4: bool, x: *const f32, y: *mut c_void, k: usize, m: usize, stride: usize, s: *mut c_void) -> i32 {
        let (k, m, stride) = (k as i32, m as i32, stride as i32);
        unsafe {
            if kind_ds4 {
                llm_ops::quantize_mmq_ds4(x, y, k, m, stride, s)
            } else {
                llm_ops::quantize_mmq_d4(x, y, k, m, stride, s)
            }
        }
    }

    #[test]
    fn parity_quantize_mmq_ds4_d4_bit_exact() {
        let f = Fixture::new();
        let mut rng = Rng(0x5d2a);
        // (k, m, column stride, float offset of x: 1 leaves x only 4-byte aligned)
        for (k, m, stride, off) in [(128usize, 1usize, 128usize, 0usize), (512, 3, 520, 1), (640, 17, 644, 1), (4096, 5, 4096, 0)] {
            let mut x: Vec<f32> = (0..off + m * stride).map(|_| rng.unit() * 3.0).collect();
            // An all-zero group (d = 0) and exact halfway products.
            x[off..off + 32].fill(0.0);
            x[off + 32] = 127.0;
            x[off + 33] = 0.5;
            x[off + 34] = -1.5;
            let xb = f.f32s(&x);
            let xp = unsafe { xb.ptr().cast::<f32>().add(off) };
            for ds4 in [true, false] {
                let what = format!("quantize_mmq_{} k={k} m={m} stride={stride} offset={off}", if ds4 { "ds4" } else { "d4" });
                let want = quantize_mmq(&x[off..], k, m, stride, ds4);
                let y = f.zeros(want.len());
                assert_eq!(quantize(ds4, xp, y.ptr(), k, m, stride, null_mut()), 0, "{what}");
                assert!(y.read() == want, "{what}: bytes differ from the CPU quantizer");
            }
        }
    }

    struct Case {
        kind: i32,
        n: usize,
        k: usize,
        m: usize,
        /// Weight row stride in blocks and destination column stride in floats.
        stride_row_x: usize,
        stride_col_dst: usize,
        /// Bytes the activation blocks start past a 16-byte boundary (4: aligned_y = 0).
        y_off: usize,
        /// Bytes the weights start past a word boundary (2, halfword kinds only: x_words = 0).
        w_off: usize,
    }

    struct Prepared {
        w: Buffer,
        y: Buffer,
        y_host: Vec<u8>,
        w_host: Vec<u8>,
    }

    fn prepare(f: &Fixture, rng: &mut Rng, c: &Case) -> Prepared {
        let (_, per) = block_shape(c.kind);
        let w_host = random_blocks(rng, c.kind, c.n * c.stride_row_x);
        let x: Vec<f32> = (0..c.m * c.k).map(|_| rng.unit() * 2.0).collect();
        let xb = f.f32s(&x);
        let y_len = c.k / 128 * c.m * 144;
        let y = f.zeros(c.y_off + y_len);
        let y_at = unsafe { y.ptr().cast::<u8>().add(c.y_off).cast() };
        assert_eq!(quantize(c.kind <= 1, xb.ptr().cast(), y_at, c.k, c.m, c.k, null_mut()), 0);
        let y_host = y.read()[c.y_off..].to_vec();
        assert_eq!(c.k % per, 0);
        let w = f.bytes(&[vec![0; c.w_off], w_host.clone()].concat());
        Prepared { w, y, y_host, w_host }
    }

    fn run(c: &Case, p: &Prepared, dst: &Buffer, nsm: usize, tmp: *mut f32, s: *mut c_void) -> i32 {
        unsafe {
            llm_ops::mmq_kind_j128(
                c.kind,
                p.w.ptr().cast::<u8>().add(c.w_off).cast(),
                p.y.ptr().cast::<u8>().add(c.y_off).cast(),
                dst.ptr().cast(),
                c.k as i32,
                c.n as i32,
                c.m as i32,
                c.stride_row_x as i32,
                c.stride_col_dst as i32,
                nsm as i32,
                tmp,
                s,
            )
        }
    }

    /// The `n` rows of each of `m` columns; the padding rows must stay untouched (all
    /// ones, a NaN pattern the kernels never write).
    fn columns(what: &str, c: &Case, dst: &Buffer) -> Vec<f32> {
        let all = dst.f32s();
        let mut out = Vec::with_capacity(c.m * c.n);
        for col in 0..c.m {
            let column = &all[col * c.stride_col_dst..(col + 1) * c.stride_col_dst];
            assert!(column[c.n..].iter().all(|v| v.to_bits() == u32::MAX), "{what}: wrote past n in column {col}");
            out.extend_from_slice(&column[..c.n]);
        }
        out
    }

    fn close(what: &str, got: &[f32], want: &[f64], mag: &[f64], tol: f64) {
        assert_eq!(got.len(), want.len(), "{what}: length");
        for (i, ((&g, &w), &m)) in got.iter().zip(want).zip(mag).enumerate() {
            let err = (g as f64 - w).abs();
            assert!(err <= tol * m.max(1e-6), "{what}[{i}]: got {g} want {w} err {err} magnitude {m}");
        }
    }

    /// Two f32 results of the same sums taken in another order (stream-k against whole
    /// tiles): the integer dot products agree exactly, the float scale sums only in
    /// order. A result is small next to its terms, so the error is
    /// far larger against the value than against the terms' magnitude (`F64_TOL`):
    /// measured on an sm_120 GPU, at most 3.2e-3 and 5.8e-4 of the value.
    fn close_f32(what: &str, got: &[f32], other: &[f32]) {
        for (i, (&g, &w)) in got.iter().zip(other).enumerate() {
            let err = (g - w).abs();
            assert!(err <= 1e-3 + 5e-4 * w.abs(), "{what}[{i}]: {g} against {w} err {err}");
        }
    }

    /// Error bound against the f64 reference, in units of the summed terms' magnitude:
    /// about 2.5 times the worst measured on an sm_120 GPU (7.7e-8).
    const F64_TOL: f64 = 2e-7;

    /// Weight rows a large shape checks against the f64 reference: the first and last
    /// row, both sides of the first, a middle and the last 128-row tile edge, and 26 random.
    fn sampled_rows(rng: &mut Rng, n: usize) -> Vec<usize> {
        let last_tile = (n - 1) / 128 * 128;
        let mid_tile = n / 256 * 128;
        let mut rows = vec![0, 127.min(n - 1), 128.min(n - 1), mid_tile.saturating_sub(1), mid_tile, last_tile.saturating_sub(1), last_tile, n - 1];
        rows.extend((0..26).map(|_| rng.next() as usize % n));
        rows.sort_unstable();
        rows.dedup();
        rows
    }

    #[test]
    fn parity_mmq_six_kinds_stream_k_need_check_and_graph_capture() {
        let f = Fixture::new();
        let mut rng = Rng(0x5d2b);
        let sms = f.device.sm_count.max(1) as usize;
        let tmp = f.zeros(sms.max(64) * 128 * 128 * 4);
        // A launch inside a CUDA graph capture cannot compile: before any preload the
        // missing module answers 900 (this test is the binary's only MMQ user).
        #[cfg(makepad_ai_cuda_kernels)]
        {
            use makepad_ai_cuda::driver as cuda;
            let c = Case { kind: 1, n: 137, k: 256, m: 128, stride_row_x: 1, stride_col_dst: 137, y_off: 0, w_off: 0 };
            let p = prepare(&f, &mut rng, &c);
            let dst = f.zeros(c.m * c.stride_col_dst * 4);
            let stream = cuda::create_non_blocking_stream().unwrap();
            cuda::begin_stream_capture(stream, cuda::CUDA_STREAM_CAPTURE_MODE_THREAD_LOCAL).unwrap();
            let status = run(&c, &p, &dst, sms, tmp.ptr().cast(), stream);
            drop(cuda::end_stream_capture(stream));
            assert_eq!(status, 900, "mmq_kind_j128 compiling under graph capture");
            cuda::destroy_stream(stream).unwrap();
        }
        makepad_ai_cuda::splash_llm_mmq::preload_llm_mmq_kernels(0).unwrap();

        // Against the CPU reference: exact tiles, a ragged last row tile (need_check),
        // padded weight rows and destination columns, odd 2-byte row offsets (q6_K,
        // q3_K, iq4_nl), tiled and stream-k schedules with split tiles, and more groups
        // than K steps (empty stream-k intervals).
        for &(kind, name) in &KINDS {
            let (_, per) = block_shape(kind);
            // n = 131: rows not a multiple of 4 (the fixup's scalar row tail with a
            // 16-byte aligned destination; unaligned with stride 131); y_off 4: aligned_y = 0;
            // half_off: halfword kinds' weights 2 bytes past a word (x_words = 0, otherwise
            // even K steps of an even row stride read words).
            for (n, k, m, pad_x, pad_dst, y_off, half_off) in [
                (128usize, 256usize, 128usize, 0usize, 0usize, 0usize, false),
                (137, 256, 128, 1, 5, 0, false),
                (256, 512, 128, 0, 4, 4, false),
                (130, 768, 256, 3, 2, 0, false),
                (130, 768, 256, 3, 2, 0, true),
                (131, 768, 256, 1, 1, 4, false),
                (131, 256, 128, 0, 0, 0, false),
            ] {
                let w_off = if half_off && matches!(kind, 2 | 4 | 6) { 2 } else { 0 };
                if half_off && w_off == 0 {
                    continue;
                }
                let c = Case { kind, n, k, m, stride_row_x: k / per + pad_x, stride_col_dst: n + pad_dst, y_off, w_off };
                let p = prepare(&f, &mut rng, &c);
                let (want, mag) = mmq(kind, &p.w_host, c.stride_row_x, n, &p.y_host, k, m);
                let dst = f.zeros(m * c.stride_col_dst * 4);
                let mut first: Option<Vec<f32>> = None;
                for (nsm, tmp_ptr) in [(0, null_mut::<f32>()), (sms, tmp.ptr().cast()), (7, tmp.ptr().cast()), (64, tmp.ptr().cast()), (3, null_mut())] {
                    let what = format!("{name} n={n} k={k} m={m} stride_row_x={} stride_col_dst={} y_off={y_off} w_off={w_off} nsm={nsm} tmp={}", c.stride_row_x, c.stride_col_dst, !tmp_ptr.is_null());
                    dst.fill(255);
                    assert_eq!(run(&c, &p, &dst, nsm, tmp_ptr, null_mut()), 0, "{what}");
                    let got = columns(&what, &c, &dst);
                    close(&what, &got, &want, &mag, F64_TOL);
                    match &first {
                        None => first = Some(got),
                        Some(f0) => close_f32(&format!("{what} vs tiled"), &got, f0),
                    }
                }
            }
        }

        // Prefill shapes, too large for the whole CPU reference: a ragged 520-row
        // matrix, a 4096 x 4096 x 512 tile grid and a stream-k grid that splits tiles
        // (5184 rows, need_check, 128 columns). The stream-k schedule against the tiled
        // one on every element, and sampled rows against the f64 reference.
        for &(kind, name) in &KINDS {
            let (_, per) = block_shape(kind);
            for (n, k, m) in [(520usize, 1024usize, 256usize), (4096, 4096, 512), (5184, 5120, 128)] {
                let c = Case { kind, n, k, m, stride_row_x: k / per, stride_col_dst: n, y_off: 0, w_off: 0 };
                let p = prepare(&f, &mut rng, &c);
                let dst = f.zeros(m * n * 4);
                let what = format!("{name} n={n} k={k} m={m} nsm={sms}");
                dst.fill(255);
                assert_eq!(run(&c, &p, &dst, sms, tmp.ptr().cast(), null_mut()), 0, "{what}");
                let got = dst.f32s();
                dst.fill(255);
                assert_eq!(run(&c, &p, &dst, 0, null_mut(), null_mut()), 0, "{what} tiled");
                close_f32(&format!("{what} vs tiled"), &got, &dst.f32s());
                let rows = sampled_rows(&mut rng, n);
                let (want, mag) = mmq_rows(kind, &p.w_host, c.stride_row_x, &rows, &p.y_host, k, m);
                let picked: Vec<f32> = (0..m).flat_map(|col| rows.iter().map(move |&r| (col, r))).map(|(col, r)| got[col * n + r]).collect();
                close(&format!("{what} rows {rows:?}"), &picked, &want, &mag, F64_TOL);
            }
        }

        // A preloaded prefill step (quantize + MMQ with a stream-k fixup) captures into a
        // CUDA graph, and its replay matches the eager launch bit for bit.
        #[cfg(makepad_ai_cuda_kernels)]
        {
            use makepad_ai_cuda::driver as cuda;
            let c = Case { kind: 2, n: 520, k: 1024, m: 256, stride_row_x: 4, stride_col_dst: 520, y_off: 0, w_off: 0 };
            let p = prepare(&f, &mut rng, &c);
            let x: Vec<f32> = (0..c.m * c.k).map(|_| rng.unit()).collect();
            let xb = f.f32s(&x);
            let dst = f.zeros(c.m * c.n * 4);
            let stream = cuda::create_non_blocking_stream().unwrap();
            let step = |s: *mut c_void| {
                [quantize(false, xb.ptr().cast(), p.y.ptr(), c.k, c.m, c.k, s), run(&c, &p, &dst, 7, tmp.ptr().cast(), s)]
            };
            assert_eq!(step(stream), [0, 0], "eager prefill step");
            cuda::synchronize_stream(stream).unwrap();
            let eager = dst.read();
            cuda::begin_stream_capture(stream, cuda::CUDA_STREAM_CAPTURE_MODE_THREAD_LOCAL).unwrap();
            let statuses = step(stream);
            let graph = cuda::end_stream_capture(stream).unwrap();
            assert_eq!(statuses, [0, 0], "prefill step under CUDA graph capture");
            let exec = graph.instantiate().unwrap();
            dst.fill(0);
            exec.launch(stream).unwrap();
            cuda::synchronize_stream(stream).unwrap();
            assert!(dst.read() == eager, "graph replay matches the eager step");
            drop(exec);
            cuda::destroy_stream(stream).unwrap();
        }
    }
}
