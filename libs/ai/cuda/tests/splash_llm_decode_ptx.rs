//! Slice 5b decode kernels (`kernels/splash/llm_mmvq.splash`, `llm_core.splash`):
//! offline PTX emission checks for every exported kernel and launched
//! specialization, then (Linux/Windows with a driver) parity against CPU
//! references.
use makepad_ai_cuda::ptx_library::Library;
use makepad_ai_cuda::splash_llm::decode::{DECODE_SPLASH_SOURCES, decode_specs};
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

/// Instructions (lines) of `ptx` that start with `op`.
fn count(ptx: &str, op: &str) -> usize {
    ptx.lines().filter(|l| l.trim_start().starts_with(op)).count()
}

#[test]
fn emit_all_5b_kernels_clean_ptx() {
    let mut lib = Library::new(DECODE_SPLASH_SOURCES).unwrap();
    let names = lib.names();
    for arch in [PtxArch::Sm89, PtxArch::Sm120] {
        // Every exported kernel compiles at its defaults.
        for name in &names {
            let ptx = ptx_of(&mut lib, name, arch, &[]);
            assert!(!has_local(&ptx), "{name} {arch:?} uses .local memory");
        }
        // Every specialization a launch may pick.
        for key in decode_specs() {
            let ptx = ptx_of(&mut lib, key.name, arch, key.constants());
            let what = format!("{} {:?} {arch:?}", key.name, key.constants());
            assert!(!has_local(&ptx), "{what} uses .local memory");
            if key.name.starts_with("mmvq_q81_") {
                assert!(ptx.contains("dp4a.s32.s32"), "{what}: no dp4a");
                assert!(!ptx.contains("div.u32") && !ptx.contains("rem.u32"), "{what}: integer divide\n{ptx}");
                if key.name.ends_with("iq4xs") || key.name.ends_with("iq4nl") {
                    assert!(ptx.contains("prmt.b32"), "{what}: no prmt");
                }
                // Full warps reduce without the partial-warp path; warps hand over
                // one total per (column, row): 48 floats per array.
                assert!(!ptx.contains("activemask.b32"), "{what}: partial-warp reduction");
                assert!(ptx.contains("[192];") && !ptx.contains("[3072];"), "{what}: shared arrays not 192 B");
                if key.constants().contains(&("fuse_swiglu", 0)) && key.constants().contains(&("ncols_dst", 1)) {
                    assert!(!ptx.contains("ex2.approx.f32"), "{what}: an unfused kernel computes exp");
                }
            }
        }
        // q3_K's high bits are the inverted hmask (a dropped NOT shifts every value by 4).
        let q3k = ptx_of(&mut lib, "mmvq_q81_q3k", arch, &[("ncols_dst", 1), ("fuse_swiglu", 0), ("workgroup_size_y", 4)]);
        assert!(q3k.contains("not.b32"), "mmvq_q81_q3k {arch:?}: hmask not inverted");
        // The sampler's exp rounds every step on its own, with rintf.
        let exp = ptx_of(&mut lib, "mks_exp", arch, &[]);
        for op in ["cvt.rni.f32.f32", "fma.rn.f32", "mul.rn.f32", "div.rn.f32"] {
            assert!(exp.contains(op), "mks_exp {arch:?}: no {op}");
        }
        // Histogram counts discard the old value (red); gather slots use it (atom).
        let select = ptx_of(&mut lib, "mks_select", arch, &[]);
        for op in ["red.shared.add.u32", "atom.shared.add.u32", "vote.sync.ballot.b32", "popc.b32"] {
            assert!(select.contains(op), "mks_select {arch:?}: no {op}");
        }
        // S_v 128: vec4 loads and full-warp reductions in the token loop.
        for name in ["gdn_v4_state_cache", "gdn_v4_vecg_state_cache"] {
            for ck in [0, 1] {
                let gdn = ptx_of(&mut lib, name, arch, &[("checkpoints", ck)]);
                assert!(gdn.contains("ld.global.v4.f32"), "{name} ck={ck} {arch:?}: no vec4 loads");
                assert!(!gdn.contains("activemask.b32"), "{name} ck={ck} {arch:?}: partial-warp reduction");
            }
        }
        let gdn = ptx_of(&mut lib, "gdn_state_cache", arch, &[("per", 2), ("gate_mode", 2), ("checkpoints", 1)]);
        assert!(gdn.contains(".minnctapersm 2"), "gdn_state_cache {arch:?}: no .minnctapersm 2");
        assert!(!gdn.contains("activemask.b32"), "gdn_state_cache {arch:?}: partial-warp reduction");
        // quantize_q81: one full warp per q8_1 block, no partial-warp path.
        let q = ptx_of(&mut lib, "quantize_q81", arch, &[]);
        assert!(q.contains(".reqntid 32, 1, 1") && !q.contains("activemask"), "quantize_q81 {arch:?}: not one full warp");
        // The one-column float4 mat-vec at its widest workgroup.
        let mmvf = ptx_of(&mut lib, "mmv_f32_m1_v4", arch, &[("workgroup_size", 512)]);
        assert!(mmvf.contains(".reqntid 512, 1, 1"), "mmv_f32_m1_v4 {arch:?}: workgroup");
        assert!(mmvf.contains("ld.global.v4.f32") && !mmvf.contains("activemask"), "mmv_f32_m1_v4 {arch:?}: float4 loads, full warps");
        // q6_K -> bf16: 64 threads, five halfword loads, two bf16-pair stores.
        let dq = ptx_of(&mut lib, "dequant_bf16_q6k", arch, &[]);
        assert!(dq.contains(".reqntid 64, 1, 1"), "dequant_bf16_q6k {arch:?}: workgroup");
        assert_eq!((count(&dq, "ld.global.b16"), count(&dq, "st.global.b32")), (5, 2), "dequant_bf16_q6k {arch:?}: loads, stores");
        // One-column MMVQ fast paths: dp4a and global loads per thread (all issued once).
        let m1 = |lib: &mut Library, name: &str| {
            ptx_of(lib, name, arch, &[("ncols_dst", 1), ("fuse_swiglu", 0), ("workgroup_size_y", 4)])
        };
        for (name, loads) in [("mmvq_q81_q4k", 18), ("mmvq_q81_q5k", 22)] {
            let k4 = m1(&mut lib, name);
            assert_eq!((count(&k4, "dp4a.s32.s32"), count(&k4, "ld.global")), (16, loads), "{name} M=1 {arch:?}: dp4a, loads");
        }
        let nl = m1(&mut lib, "mmvq_q81_iq4nl");
        assert_eq!(
            (count(&nl, "dp4a.s32.s32"), count(&nl, "ld.global.b16"), count(&nl, "ld.global.b32")),
            (8, 9, 9),
            "mmvq_q81_iq4nl M=1 {arch:?}: one block per thread"
        );
        // q3_K at vdr 2, four columns: one trip covers 16 blocks with 126 loads per
        // thread (vdr 1 took two trips of 86).
        let q3 = ptx_of(&mut lib, "mmvq_q81_q3k", arch, &[("ncols_dst", 4), ("fuse_swiglu", 0), ("workgroup_size_y", 4)]);
        assert!(q3.contains("not.b32"), "mmvq_q81_q3k M=4 {arch:?}: hmask not inverted");
        assert_eq!(count(&q3, "dp4a.s32.s32"), 64, "mmvq_q81_q3k M=4 {arch:?}: dp4a");
        assert!(count(&q3, "ld.global") <= 126, "mmvq_q81_q3k M=4 {arch:?}: {} loads", count(&q3, "ld.global"));
    }
}


/// CPU references: GGUF dequantizers (ggml-quants.c), the q8_1 quantizer and helpers.
#[cfg_attr(not(any(target_os = "linux", target_os = "windows")), allow(dead_code))]
mod reference {
    pub const KVALUES_IQ4NL: [i8; 16] = [-127, -104, -83, -65, -49, -35, -22, -10, 1, 13, 25, 38, 53, 69, 89, 113];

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

    /// Round to nearest even, as `__float2half_rn` (finite inputs in range).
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

    pub fn f32_to_bf16(v: f32) -> u16 {
        let b = v.to_bits();
        if v.is_nan() {
            return ((b >> 16) | 64) as u16;
        }
        ((b + 0x7fff + ((b >> 16) & 1)) >> 16) as u16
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
            3 => (34, 32),
            4 => (110, 256),
            5 => (136, 256),
            6 => (18, 32),
            7 => (110, 256),
            8 => (98, 256),
            9 => (82, 256),
            10 => (74, 256),
            11 => (17, 32),
            12 => (84, 256),
            13 => (66, 256),
            _ => unreachable!(),
        }
    }

    fn put_half(b: &mut [u8], at: usize, v: f32) {
        b[at..at + 2].copy_from_slice(&f32_to_f16(v).to_le_bytes());
    }

    /// `rows` rows of `k` random values of `kind`, every scale a modest finite half.
    pub fn random_rows(rng: &mut Rng, kind: i32, rows: usize, k: usize) -> Vec<u8> {
        let (bytes, per) = block_shape(kind);
        let blocks = rows * k / per;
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
                11 => b[0] = 120 + (rng.next() % 7) as u8,
                12 => {
                    put_half(b, 80, d);
                    put_half(b, 82, d * 0.5);
                }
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

    /// The values of one block (ggml dequantize_row_*), in f64.
    pub fn dequant_block(kind: i32, b: &[u8], grid: &[u32]) -> Vec<f64> {
        let mut y = Vec::with_capacity(256);
        match kind {
            0 | 1 => {
                let d = half_at(b, 0) as f64;
                let dmin = half_at(b, 2) as f64;
                let scales = &b[4..16];
                let (qh, ql) = if kind == 1 { (&b[16..48], &b[48..176]) } else { (&b[0..0], &b[16..144]) };
                for j in 0..4 {
                    let (sc1, m1) = scale_min_k4(2 * j, scales);
                    let (sc2, m2) = scale_min_k4(2 * j + 1, scales);
                    let q = &ql[32 * j..32 * j + 32];
                    for l in 0..32 {
                        let hi = if kind == 1 && qh[l] & (1 << (2 * j)) != 0 { 16.0 } else { 0.0 };
                        y.push(d * sc1 as f64 * ((q[l] & 0xF) as f64 + hi) - dmin * m1 as f64);
                    }
                    for l in 0..32 {
                        let hi = if kind == 1 && qh[l] & (2 << (2 * j)) != 0 { 16.0 } else { 0.0 };
                        y.push(d * sc2 as f64 * ((q[l] >> 4) as f64 + hi) - dmin * m2 as f64);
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
            3 => {
                let d = half_at(b, 0) as f64;
                y.extend(b[2..34].iter().map(|&q| d * q as i8 as f64));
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
            7 => {
                // dequantize_row_iq3_s
                let d = half_at(b, 0) as f64;
                let qs = &b[2..66];
                let qh = &b[66..74];
                let signs = &b[74..106];
                let scales = &b[106..110];
                let (mut q, mut s) = (0, 0);
                for ib32 in (0..8).step_by(2) {
                    let db1 = d * (1 + 2 * (scales[ib32 / 2] & 0xf) as i32) as f64;
                    let db2 = d * (1 + 2 * (scales[ib32 / 2] >> 4) as i32) as f64;
                    for (db, h) in [(db1, qh[ib32]), (db2, qh[ib32 + 1])] {
                        for l in 0..4 {
                            let g1 = grid[(qs[q + 2 * l] as usize) | (((h as usize) << (8 - 2 * l)) & 256)];
                            let g2 = grid[(qs[q + 2 * l + 1] as usize) | (((h as usize) << (7 - 2 * l)) & 256)];
                            for (j, g) in [(0, g1), (4, g2)] {
                                for t in 0..4 {
                                    let mag = ((g >> (8 * t)) & 255) as f64;
                                    let neg = signs[s + l] & (1 << (j + t)) != 0;
                                    y.push(db * if neg { -mag } else { mag });
                                }
                            }
                        }
                        q += 8;
                        s += 4;
                    }
                }
            }
            8..=10 => {
                use makepad_ai_loader::quant_iq;
                let mut values = [0.0; 256];
                match kind {
                    8 => quant_iq::dequantize_iq3_xxs(b, &mut values),
                    9 => quant_iq::dequantize_iq2_s(b, &mut values),
                    _ => quant_iq::dequantize_iq2_xs(b, &mut values),
                }
                y.extend(values.map(f64::from));
            }
            11 => {
                const KVALUES_MXFP4: [i8; 16] = [0, 1, 2, 3, 4, 6, 8, 12, 0, -1, -2, -3, -4, -6, -8, -12];
                let d = if b[0] < 2 {
                    f32::from_bits(0x0020_0000u32 << b[0])
                } else {
                    f32::from_bits(((b[0] as u32) - 1) << 23)
                } as f64;
                let mut out = [0.0; 32];
                for j in 0..16 {
                    out[j] = d * KVALUES_MXFP4[(b[1 + j] & 0xF) as usize] as f64;
                    out[j + 16] = d * KVALUES_MXFP4[(b[1 + j] >> 4) as usize] as f64;
                }
                y.extend(out);
            }
            12 => {
                let mut values = [0.0; 256];
                makepad_ai_loader::quant_iq::dequantize_q2_k(b, &mut values);
                y.extend(values.map(f64::from));
            }
            13 => {
                let mut values = [0.0; 256];
                makepad_ai_loader::quant_iq::dequantize_iq2_xxs(b, &mut values);
                y.extend(values.map(f64::from));
            }
            _ => unreachable!(),
        }
        y
    }

    pub fn dequant_rows(kind: i32, data: &[u8], rows: usize, k: usize, grid: &[u32]) -> Vec<f64> {
        let (bytes, per) = block_shape(kind);
        let row_bytes = k / per * bytes;
        (0..rows)
            .flat_map(|r| {
                data[r * row_bytes..(r + 1) * row_bytes].chunks(bytes).flat_map(|b| dequant_block(kind, b, grid)).collect::<Vec<_>>()
            })
            .collect()
    }

    /// q8_1 of `x` as the GPU stores it: per 32 values the half2 (d, butterfly sum) and
    /// the 32 bytes; also the values `q * half(d)` the dot products see.
    pub fn quantize_q81(x: &[f32]) -> (Vec<u8>, Vec<f64>) {
        let mut out = Vec::with_capacity(x.len() / 32 * 36);
        let mut seen = Vec::with_capacity(x.len());
        for blk in x.chunks(32) {
            let amax = blk.iter().fold(0.0f32, |a, &v| a.max(v.abs()));
            let d = amax / 127.0;
            let mut lanes: Vec<f32> = blk.to_vec();
            for off in [16, 8, 4, 2, 1] {
                lanes = (0..32).map(|i| lanes[i] + lanes[i ^ off]).collect();
            }
            out.extend(f32_to_f16(d).to_le_bytes());
            out.extend(f32_to_f16(lanes[0]).to_le_bytes());
            let dh = f16_to_f32(f32_to_f16(d)) as f64;
            for &v in blk {
                let q = if amax == 0.0 { 0i8 } else { (v / d).round() as i8 };
                out.push(q as u8);
                seen.push(q as f64 * dh);
            }
        }
        (out, seen)
    }
    pub fn bf16_to_f32(h: u16) -> f32 {
        f32::from_bits((h as u32) << 16)
    }

    /// q8_0 rows as ggml's quantize_row_q8_0 (d = amax / 127, q = roundf(x / d)).
    pub fn q8_0_row(x: &[f32]) -> Vec<u8> {
        let mut out = Vec::new();
        for blk in x.chunks(32) {
            let amax = blk.iter().fold(0.0f32, |a, &v| a.max(v.abs()));
            let d = amax / 127.0;
            let id = if d > 0.0 { 1.0 / d } else { 0.0 };
            out.extend(f32_to_f16(d).to_le_bytes());
            out.extend(blk.iter().map(|&v| (v * id).round() as i8 as u8));
        }
        out
    }

    /// The sampler's exp (Cody-Waite + degree-7 polynomial, every step rounded).
    pub fn mks_exp(x: f32) -> f32 {
        if !(x >= -87.0) {
            return 0.0;
        }
        let k = (x * f32::from_bits(0x3FB8AA3B)).round_ties_even();
        let mut r = (-k).mul_add(f32::from_bits(0x3F317200), x);
        r = (-k).mul_add(f32::from_bits(0x35BFBE8E), r);
        let mut p = f32::from_bits(0x3AB60B61);
        for c in [f32::from_bits(0x3C088889), f32::from_bits(0x3D2AAAAB), f32::from_bits(0x3E2AAAAB), 0.5, 1.0, 1.0] {
            p = p.mul_add(r, c);
        }
        p * f32::from_bits((((k as i32) + 127) << 23) as u32)
    }

    /// One row of sample_weigh's output: sum, max, count, 0, then the heaviest `cap`
    /// rank keys (weight bits << 32 | !token), heaviest first.
    pub fn sample_weigh_row(logits: &[f32], pens: &[(u32, f32)], temp: f32, cap: usize) -> Vec<u8> {
        let vocab = logits.len();
        let mut s = logits.to_vec();
        for &(tok, val) in pens {
            if (tok as usize) < vocab {
                s[tok as usize] -= val;
            }
        }
        let nchunks = vocab.div_ceil(1024);
        let cmax: Vec<f32> = (0..nchunks)
            .map(|c| s[c * 1024..vocab.min(c * 1024 + 1024)].iter().fold(f32::NEG_INFINITY, |a, &v| a.max(v)))
            .collect();
        let m = cmax.iter().fold(f32::NEG_INFINITY, |a, &v| a.max(v));
        let w: Vec<f32> = s.iter().map(|&l| mks_exp((l - m) / temp)).collect();
        let mut sum = 0.0f32;
        for c in 0..nchunks {
            let v: Vec<f32> = (0..1024).map(|j| w.get(c * 1024 + j).copied().unwrap_or(0.0)).collect();
            let r: Vec<f32> = (0..256).map(|t| (v[t] + v[t + 512]) + (v[t + 256] + v[t + 768])).collect();
            let a: Vec<f32> = (0..128).map(|t| r[t] + r[t + 128]).collect();
            let b: Vec<f32> = (0..64).map(|t| a[t] + a[t + 64]).collect();
            let mut x: Vec<f32> = (0..32).map(|t| b[t] + b[t + 32]).collect();
            for off in [16, 8, 4, 2, 1] {
                for t in 0..off {
                    x[t] += x[t + off];
                }
            }
            sum += x[0];
        }
        let take = cap.min(vocab);
        let mut keys: Vec<u64> = w.iter().enumerate().map(|(i, v)| ((v.to_bits() as u64) << 32) | (!(i as u32)) as u64).collect();
        keys.sort_unstable_by(|a, b| b.cmp(a));
        let mut out = Vec::new();
        out.extend(sum.to_le_bytes());
        out.extend(m.to_le_bytes());
        out.extend((take as u32).to_le_bytes());
        out.extend(0u32.to_le_bytes());
        for k in &keys[..take] {
            out.extend(k.to_le_bytes());
        }
        out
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
        /// Runs `op`; its status must be 0.
        pub fn ok(&self, op: impl FnOnce() -> i32) {
            assert_eq!(op(), 0, "Splash status");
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
        pub fn clear(&self) {
            self.device.memset_u8(self.address, 0, self.len, null_mut()).unwrap();
        }
    }

    impl Drop for Buffer {
        fn drop(&mut self) {
            self.device.free(self.address).unwrap();
        }
    }

    /// `got` against `want` within `tol` of each element's term magnitude `mag`.
    pub fn close(what: &str, got: &[f32], want: &[f64], mag: &[f64], tol: f64) {
        assert_eq!(got.len(), want.len(), "{what}: length");
        for (i, ((&g, &w), &m)) in got.iter().zip(want).zip(mag).enumerate() {
            let err = (g as f64 - w).abs();
            assert!(err <= tol * m.max(1e-6), "{what}[{i}]: got {g} want {w} err {err} magnitude {m}");
        }
    }

    pub fn activations(rng: &mut Rng, n: usize) -> Vec<f32> {
        (0..n).map(|_| rng.unit() * 2.0).collect()
    }

    #[test]
    fn parity_quantize_q81_and_mmvq_all_7_formats() {
        let f = Fixture::new();
        let mut rng = Rng(0x5b5b);
        // quantize_q81: bit-exact bytes, both entry points.
        for k in [32usize, 256, 4096 + 32] {
            let mut x = activations(&mut rng, k);
            x[5] = 0.0;
            if k > 32 {
                x[32..64].iter_mut().for_each(|v| *v = 0.0);
                x[64] = 2.5;
                x[65] = -2.5;
            }
            let (want, _) = quantize_q81(&x);
            let xb = f.f32s(&x);
            let y = f.zeros(want.len());
            f.ok(|| {
                y.clear();
                let s = unsafe { llm_ops::quantize_q81(xb.ptr().cast(), y.ptr(), k as i32, null_mut()) };
                if s == 0 {
                    assert_eq!(y.read(), want, "quantize_q81 k={k}");
                }
                s
            });
            // Batched: 3 columns with a padded column stride.
            let m = 3;
            let stride = k + 64;
            let xs: Vec<f32> = (0..m * stride).map(|i| x[i % k] * (1.0 + (i / stride) as f32)).collect();
            let xsb = f.f32s(&xs);
            let q = f.zeros(m * k);
            let d = f.zeros(m * k / 32 * 4);
            f.ok(|| {
                q.clear();
                d.clear();
                let s = unsafe {
                    llm_ops::quantize_q81_batched(xsb.ptr().cast(), q.ptr().cast(), d.ptr().cast(), k as i32, m as i32, stride, null_mut())
                };
                if s == 0 {
                    let (qb, db) = (q.read(), d.f32s());
                    for c in 0..m {
                        let col = &xs[c * stride..c * stride + k];
                        for (blk, vals) in col.chunks(32).enumerate() {
                            let amax = vals.iter().fold(0.0f32, |a, &v| a.max(v.abs()));
                            let dd = amax / 127.0;
                            assert_eq!(db[c * k / 32 + blk].to_bits(), dd.to_bits(), "batched d");
                            for (l, &v) in vals.iter().enumerate() {
                                let want = if amax == 0.0 { 0i8 } else { (v / dd).round() as i8 };
                                assert_eq!(qb[c * k + blk * 32 + l] as i8, want, "batched q");
                            }
                        }
                    }
                }
                s
            });
        }
        // MMVQ: 7 kinds x columns x K x N, with and without the SwiGLU gate.
        for kind in [0, 1, 2, 3, 4, 5, 6] {
            for (k, n) in [(256usize, 13usize), (2048, 128), (2048, 513)] {
                let (bytes, per) = block_shape(kind);
                let row_bytes = k / per * bytes;
                let wu = random_rows(&mut rng, kind, n, k);
                let wg = random_rows(&mut rng, kind, n, k);
                let du = dequant_rows(kind, &wu, n, k, &[]);
                let dg = dequant_rows(kind, &wg, n, k, &[]);
                // up and gate in one allocation, gate first: the gate offset is negative.
                let mut both = wg.clone();
                both.extend(&wu);
                let wb = f.bytes(&both);
                let gate_ptr = wb.ptr();
                let up_ptr = unsafe { wb.ptr().cast::<u8>().add(wg.len()) }.cast::<c_void>();
                for m in [1usize, 2, 3, 4, 5, 8] {
                    let x = activations(&mut rng, m * k);
                    let (yq, seen) = quantize_q81(&x);
                    let yb = f.bytes(&yq);
                    let mut want = vec![0.0; m * n];
                    let mut want_g = vec![0.0; m * n];
                    let mut mag = vec![0.0; m * n];
                    for j in 0..m {
                        for r in 0..n {
                            let (mut s, mut g, mut a) = (0.0, 0.0, 0.0);
                            for l in 0..k {
                                let xv = seen[j * k + l];
                                s += du[r * k + l] * xv;
                                g += dg[r * k + l] * xv;
                                a += (du[r * k + l] * xv).abs();
                            }
                            want[j * n + r] = s;
                            want_g[j * n + r] = s * (g / (1.0 + (-g).exp()));
                            mag[j * n + r] = a * (1.0 + g.abs());
                        }
                    }
                    let dst = f.zeros(m * n * 4);
                    let what = format!("mmv_quant_q81 kind={kind} k={k} n={n} m={m}");
                    f.ok(|| {
                        dst.clear();
                        let s = unsafe {
                            llm_ops::mmv_quant_q81(kind, up_ptr, yb.ptr(), dst.ptr().cast(), k as i32, n as i32, m as i32, row_bytes, n, null_mut())
                        };
                        if s == 0 {
                            close(&format!("{what}"), &dst.f32s(), &want, &mag, 2e-4);
                        }
                        s
                    });
                    f.ok(|| {
                        dst.clear();
                        let s = unsafe {
                            llm_ops::mmv_quant_q81_swiglu(
                                kind, up_ptr, gate_ptr, yb.ptr(), dst.ptr().cast(), k as i32, n as i32, m as i32, row_bytes, row_bytes, null_mut(),
                            )
                        };
                        if s == 0 {
                            close(&format!("{what} swiglu"), &dst.f32s(), &want_g, &mag, 2e-4);
                        }
                        s
                    });
                }
                // The float-activation mat-vec (legacy kinds; q8_0 in 272-byte units).
                if kind <= 3 {
                    for m in [1usize, 3, 7] {
                        let x = activations(&mut rng, m * (k + 8));
                        let mut want = vec![0.0; m * n];
                        let mut mag = vec![0.0; m * n];
                        for j in 0..m {
                            for r in 0..n {
                                for l in 0..k {
                                    let t = du[r * k + l] * x[j * (k + 8) + l] as f64;
                                    want[j * n + r] += t;
                                    mag[j * n + r] += t.abs();
                                }
                            }
                        }
                        let xb = f.f32s(&x);
                        let dst = f.zeros(m * (n + 3) * 4);
                        let what = format!("mmv_quant kind={kind} k={k} n={n} m={m}");
                        f.ok(|| {
                            dst.clear();
                            let s = unsafe {
                                llm_ops::mmv_quant(kind, up_ptr, xb.ptr().cast(), dst.ptr().cast(), k as i32, n as i32, m as i32, row_bytes, k + 8, n + 3, null_mut())
                            };
                            if s == 0 {
                                let got = dst.f32s();
                                let got: Vec<f32> = (0..m * n).map(|i| got[(i / n) * (n + 3) + i % n]).collect();
                                close(&format!("{what}"), &got, &want, &mag, 2e-5);
                            }
                            s
                        });
                    }
                }
            }
        }
    }

    impl Fixture {
        /// Runs `op` (writing `out`) on cleared outputs; its status must be 0. The output bytes.
        pub fn run(&self, what: &str, out: &[&Buffer], op: impl FnOnce() -> i32) -> Vec<Vec<u8>> {
            out.iter().for_each(|b| b.clear());
            assert_eq!(op(), 0, "{what}: Splash status");
            out.iter().map(|b| b.read()).collect()
        }
        pub fn i32s(&self, data: &[i32]) -> Buffer {
            self.bytes(&data.iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<_>>())
        }
        pub fn u16s(&self, data: &[u16]) -> Buffer {
            self.bytes(&data.iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<_>>())
        }
    }

    fn f32s_of(b: &[u8]) -> Vec<f32> {
        b.chunks_exact(4).map(|c| f32::from_le_bytes(c.try_into().unwrap())).collect()
    }

    fn u16s_of(b: &[u8]) -> Vec<u16> {
        b.chunks_exact(2).map(|c| u16::from_le_bytes(c.try_into().unwrap())).collect()
    }

    fn bytes_of<T: Copy, const N: usize>(v: &[T], f: impl Fn(T) -> [u8; N]) -> Vec<u8> {
        v.iter().flat_map(|&x| f(x)).collect()
    }

    /// Every element within `tol` of the largest reference magnitude.
    fn close_abs(what: &str, got: &[f32], want: &[f64], tol: f64) {
        assert_eq!(got.len(), want.len(), "{what}: length");
        let scale = want.iter().fold(1e-6f64, |a, w| a.max(w.abs()));
        for (i, (&g, &w)) in got.iter().zip(want).enumerate() {
            assert!((g as f64 - w).abs() <= tol * scale, "{what}[{i}]: got {g} want {w} (scale {scale})");
        }
    }

    #[test]
    fn parity_iq_dense_batches() {
        #[cfg(makepad_ai_cuda_kernels)]
        use makepad_ai_cuda::{driver as cuda, splash_llm::decode};
        let f = Fixture::new();
        let mut rng = Rng(0x3312);
        let (k, n) = (512usize, 7usize);
        #[cfg(makepad_ai_cuda_kernels)]
        decode::preload_decode_kernels(0).unwrap();
        for kind in [llm_ops::QUANT_IQ3XXS, llm_ops::QUANT_IQ2S, llm_ops::QUANT_IQ2XS] {
            let row_bytes = block_shape(kind).0 * (k / 256);
            for m in [1usize, 2, 4, 8, 16, 64] {
                let rows = m.max(n * 2);
                let weights = random_rows(&mut rng, kind, rows, k);
                let values = dequant_rows(kind, &weights, rows, k, &[]);
                let w = f.bytes(&weights);
                let gate = w.ptr().wrapping_byte_add(n * row_bytes);
                let (q, x) = quantize_q81(&activations(&mut rng, k * m));
                let y = f.bytes(&q);
                let ids: Vec<_> = (0..m).map(|i| (rows - 1 - i) as i32).collect();
                let idx = f.i32s(&ids);
                let bf = f.zeros(m * k * 2);
                let gathered = f.zeros(m * k * 4);
                let plain = f.zeros(m * n * 4);
                let fused = f.zeros(m * n * 4);
                // MMVQ specializes on at most eight columns per launch.
                let cols = m.min(8);
                let step = |stream| unsafe {
                    assert_eq!(llm_ops::dequant_rows_bf16(
                        kind, w.ptr(), bf.ptr(), m as i32, k as i32, row_bytes, stream,
                    ), 0);
                    assert_eq!(llm_ops::get_rows_quant(
                        kind, w.ptr(), idx.ptr().cast(), gathered.ptr(), k as i32, m as i32, row_bytes, k * 4, stream,
                    ), 0);
                    for j in (0..m).step_by(cols) {
                        let src = y.ptr().wrapping_byte_add(j * (k / 32) * 36);
                        assert_eq!(llm_ops::mmv_quant_q81(
                            kind, w.ptr(), src, plain.ptr().wrapping_byte_add(j * n * 4).cast(),
                            k as i32, n as i32, cols as i32, row_bytes, n, stream,
                        ), 0);
                        assert_eq!(llm_ops::mmv_quant_q81_swiglu_with_limit(
                            kind, w.ptr(), gate, src, fused.ptr().wrapping_byte_add(j * n * 4).cast(),
                            k as i32, n as i32, cols as i32, row_bytes, row_bytes, 10.0, stream,
                        ), 0);
                    }
                };
                #[cfg(not(makepad_ai_cuda_kernels))]
                step(null_mut());
                #[cfg(makepad_ai_cuda_kernels)]
                {
                    decode::preload_mmvq_batch(0, kind, cols as i32).unwrap();
                    let stream = cuda::create_non_blocking_stream().unwrap();
                    cuda::begin_stream_capture(stream, cuda::CUDA_STREAM_CAPTURE_MODE_THREAD_LOCAL).unwrap();
                    step(stream);
                    let graph = cuda::end_stream_capture(stream).unwrap().instantiate().unwrap();
                    graph.launch(stream).unwrap();
                    cuda::synchronize_stream(stream).unwrap();
                    drop(graph);
                    cuda::destroy_stream(stream).unwrap();
                }
                let what = format!("IQ kind={kind} m={m}");
                let bf = u16s_of(&bf.read());
                let gathered = gathered.f32s();
                let plain = plain.f32s();
                let fused = fused.f32s();
                for j in 0..m {
                    for l in 0..k {
                        assert_eq!(bf[j * k + l], f32_to_bf16(values[j * k + l] as f32), "{what}");
                        assert_eq!(gathered[j * k + l], values[ids[j] as usize * k + l] as f32, "{what}");
                    }
                    let dot = |r: usize| -> f64 {
                        (0..k).map(|l| values[r * k + l] * x[j * k + l]).sum()
                    };
                    for r in 0..n {
                        let u = dot(r);
                        let g = dot(r + n).min(10.0);
                        let expected = u.clamp(-10.0, 10.0) * g / (1.0 + (-g).exp());
                        for (got, want) in [(plain[j * n + r], u), (fused[j * n + r], expected)] {
                            assert!((f64::from(got) - want).abs() <= 2e-4 + 2e-5 * want.abs(),
                                "{what} [{j},{r}] got {got} expected {want}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn parity_device_info_and_quant_kind_tables() {
        let _f = Fixture::new();
        let mut name = [0u8; 256];
        let (mut major, mut minor, mut mem, mut sms) = (0, 0, 0usize, 0);
        let status = unsafe { llm_ops::device_info(0, name.as_mut_ptr(), 256, &mut major, &mut minor, &mut mem, &mut sms) };
        assert_eq!(status, 0);
        let len = name.iter().position(|&c| c == 0).unwrap();
        assert!(len > 0 && major >= 5 && mem > 0 && sms > 0, "device_info: {len} {major}.{minor} {mem} {sms}");
        // The kind tables: routes, block bytes, bytes per 256 values, MMQ DS4 layout.
        let want: [(i32, i32, i32, i32); 16] = [
            (-1, 0, 0, -1),
            (3, 144, 144, 1),
            (3, 176, 176, 1),
            (3, 210, 210, 0),
            (0, 34, 272, -1),
            (3, 110, 110, 0),
            (3, 136, 136, 0),
            (3, 18, 144, 0),
            (0, 110, 110, 0),
            (1, 98, 98, 0),
            (1, 82, 82, 0),
            (1, 74, 74, 0),
            (1, 17, 136, 0),
            (1, 84, 84, 0),
            (1, 66, 66, 0),
            (-1, 0, 0, -1),
        ];
        for (i, w) in want.iter().enumerate() {
            let kind = i as i32 - 1;
            let got = unsafe {
                (
                    llm_ops::quant_kind_routes(kind),
                    llm_ops::quant_kind_block_bytes(kind),
                    llm_ops::quant_kind_bytes_per_256(kind),
                    llm_ops::quant_kind_mmq_ds4(kind),
                )
            };
            assert_eq!(got, *w, "kind {kind}");
        }
    }

    #[test]
    fn parity_dequant_and_get_rows_all_formats() {
        let f = Fixture::new();
        let mut rng = Rng(0xde90);
        let grid = makepad_ai_cuda::splash_llm::decode::IQ3S_GRID;
        let (rows, k) = (3usize, 512usize);
        let idx = [2i32, 0, 2, 1];
        let ib = f.i32s(&idx);
        for kind in 0..llm_ops::QUANT_COUNT {
            let (bytes, per) = block_shape(kind);
            let row_bytes = k / per * bytes;
            let w = random_rows(&mut rng, kind, rows, k);
            let want = dequant_rows(kind, &w, rows, k, &grid);
            let wb = f.bytes(&w);
            let out = f.zeros(rows * k * 2);
            let what = format!("dequant_rows_bf16 kind={kind}");
            let got = f.run(&what, &[&out], || unsafe {
                llm_ops::dequant_rows_bf16(kind, wb.ptr(), out.ptr(), rows as i32, k as i32, row_bytes, null_mut())
            });
            for (i, (&h, &v)) in u16s_of(&got[0]).iter().zip(&want).enumerate() {
                let g = bf16_to_f32(h) as f64;
                assert!((g - v).abs() <= v.abs() / 256.0 + 1e-30, "{what}[{i}]: got {g} want {v}");
            }
            // Gathered into padded f32 rows; the padding stays untouched.
            let dst_row = k + 8;
            let out = f.zeros(idx.len() * dst_row * 4);
            let what = format!("get_rows_quant kind={kind}");
            let got = f.run(&what, &[&out], || unsafe {
                llm_ops::get_rows_quant(kind, wb.ptr(), ib.ptr().cast(), out.ptr(), k as i32, idx.len() as i32, row_bytes, dst_row * 4, null_mut())
            });
            let got = f32s_of(&got[0]);
            for (r, &src) in idx.iter().enumerate() {
                let row = &got[r * dst_row..(r + 1) * dst_row];
                close_abs(&format!("{what} row {r}"), &row[..k], &want[src as usize * k..(src as usize + 1) * k], 2e-6);
                assert!(row[k..].iter().all(|&v| v == 0.0), "{what}: padding written");
            }
        }
        // q8_0 rows of 96 values (three 32-value blocks).
        let w = random_rows(&mut rng, 3, 3, 96);
        let want = dequant_rows(3, &w, 3, 96, &grid);
        let wb = f.bytes(&w);
        let out = f.zeros(idx.len() * 96 * 4);
        let got = f.run("get_rows_quant q8_0 ne0=96", &[&out], || unsafe {
            llm_ops::get_rows_quant(3, wb.ptr(), ib.ptr().cast(), out.ptr(), 96, idx.len() as i32, 102, 96 * 4, null_mut())
        });
        let got = f32s_of(&got[0]);
        for (r, &src) in idx.iter().enumerate() {
            close_abs("get_rows_quant q8_0 ne0=96", &got[r * 96..(r + 1) * 96], &want[src as usize * 96..(src as usize + 1) * 96], 2e-6);
        }
        // get_rows_f32 / get_rows_16 (f16, bf16): exact.
        let ne0 = 300usize;
        let src: Vec<f32> = (0..rows * (ne0 + 4)).map(|_| rng.unit() * 3.0).collect();
        let sb = f.f32s(&src);
        let out = f.zeros(idx.len() * ne0 * 4);
        let got = f.run("get_rows_f32", &[&out], || unsafe {
            llm_ops::get_rows_f32(sb.ptr(), ib.ptr().cast(), out.ptr(), ne0 as i32, idx.len() as i32, (ne0 + 4) * 4, ne0 * 4, null_mut())
        });
        let want: Vec<u8> = idx.iter().flat_map(|&r| bytes_of(&src[r as usize * (ne0 + 4)..][..ne0], f32::to_le_bytes)).collect();
        assert_eq!(got[0], want, "get_rows_f32");
        for is_bf16 in [0, 1] {
            let halves: Vec<u16> = src.iter().map(|&v| if is_bf16 == 1 { f32_to_bf16(v) } else { f32_to_f16(v) }).collect();
            let hb = f.u16s(&halves);
            let got = f.run("get_rows_16", &[&out], || unsafe {
                llm_ops::get_rows_16(is_bf16, hb.ptr(), ib.ptr().cast(), out.ptr(), ne0 as i32, idx.len() as i32, (ne0 + 4) * 2, ne0 * 4, null_mut())
            });
            let widen = |h: u16| if is_bf16 == 1 { bf16_to_f32(h) } else { f16_to_f32(h) };
            let want: Vec<u8> =
                idx.iter().flat_map(|&r| bytes_of(&halves[r as usize * (ne0 + 4)..][..ne0], |h| widen(h).to_le_bytes())).collect();
            assert_eq!(got[0], want, "get_rows_16 bf16={is_bf16}");
        }
        // set_rows into f32, f16 and q8_0 rows (destination rows 3, 0, 5 of 6).
        let ne0 = 256usize;
        let dst_rows = [3i32, 0, 5];
        let db = f.i32s(&dst_rows);
        let x: Vec<f32> = (0..3 * ne0).map(|i| if i % 97 == 0 { 0.0 } else { rng.unit() * 4.0 }).collect();
        let mut xz = x.clone();
        xz[ne0..ne0 + 32].iter_mut().for_each(|v| *v = 0.0);
        let xb = f.f32s(&xz);
        for mode in [0, 1, 2] {
            let row_bytes = match mode {
                0 => ne0 * 4,
                1 => ne0 * 2,
                _ => ne0 / 32 * 34,
            };
            let out = f.zeros(6 * row_bytes);
            let what = format!("set_rows mode={mode}");
            let got = f.run(&what, &[&out], || unsafe {
                llm_ops::set_rows(mode, xb.ptr(), db.ptr().cast(), out.ptr(), ne0 as i32, 3, ne0 * 4, row_bytes, null_mut())
            });
            let mut want = vec![0u8; 6 * row_bytes];
            for (r, &d) in dst_rows.iter().enumerate() {
                let row = &xz[r * ne0..(r + 1) * ne0];
                let bytes = match mode {
                    0 => bytes_of(row, f32::to_le_bytes),
                    1 => bytes_of(row, |v| f32_to_f16(v).to_le_bytes()),
                    _ => q8_0_row(row),
                };
                want[d as usize * row_bytes..(d as usize + 1) * row_bytes].copy_from_slice(&bytes);
            }
            assert_eq!(got[0], want, "{what}");
        }
        // dequant_q8_0_f16 over a strided [64, 3, 2] view.
        let (ne0, ne1, ne2) = (64usize, 3usize, 2usize);
        let (nb1, nb2) = (2 * 34 + 6, 4 * (2 * 34 + 6));
        let mut q = rng.bytes(ne2 * nb2);
        for i2 in 0..ne2 {
            for i1 in 0..ne1 {
                for b in 0..2 {
                    let at = i2 * nb2 + i1 * nb1 + b * 34;
                    q[at..at + 2].copy_from_slice(&f32_to_f16(0.01 + 0.001 * (i1 + b) as f32).to_le_bytes());
                }
            }
        }
        let qb = f.bytes(&q);
        let out = f.zeros(ne0 * ne1 * ne2 * 2);
        let got = f.run("dequant_q8_0_f16", &[&out], || unsafe {
            llm_ops::dequant_q8_0_f16(qb.ptr(), out.ptr(), ne0 as i32, ne1 as i32, ne2 as i32, nb1, nb2, null_mut())
        });
        let mut want = Vec::new();
        for i2 in 0..ne2 {
            for i1 in 0..ne1 {
                for i0 in 0..ne0 {
                    let at = i2 * nb2 + i1 * nb1 + i0 / 32 * 34;
                    let d = f16_to_f32(u16::from_le_bytes([q[at], q[at + 1]]));
                    want.extend(f32_to_f16(d * q[at + 2 + i0 % 32] as i8 as f32).to_le_bytes());
                }
            }
        }
        assert_eq!(got[0], want, "dequant_q8_0_f16");
    }

    #[test]
    fn parity_casts_batched_vision_im2col_copy_flash_decode() {
        let f = Fixture::new();
        let mut rng = Rng(0xca57);
        // cast_f32_bf16 and cast_f32_f16_split over a strided [k, m] view, with outliers.
        let (k, m) = (300usize, 3usize);
        let (nb0, nb1) = (8usize, 8 * 310);
        let mut src = vec![0.0f32; m * 310 * 2];
        for mm in 0..m {
            for kk in 0..k {
                src[mm * 620 + kk * 2] = rng.unit() * 50.0;
            }
        }
        src[2] = 70000.0;
        src[4] = -1.0e5;
        src[6] = 1.0e-6;
        let sb = f.f32s(&src);
        let at = |mm: usize, kk: usize| src[mm * 620 + kk * 2];
        let out = f.zeros(k * m * 2);
        let got = f.run("cast_f32_bf16", &[&out], || unsafe {
            llm_ops::cast_f32_bf16(sb.ptr(), out.ptr(), k as i32, m as i32, nb0, nb1, null_mut())
        });
        let want: Vec<u8> = (0..m).flat_map(|mm| (0..k).flat_map(move |kk| f32_to_bf16(at(mm, kk)).to_le_bytes())).collect();
        assert_eq!(got[0], want, "cast_f32_bf16");
        let lo = f.zeros(k * m * 2);
        let got = f.run("cast_f32_f16_split", &[&out, &lo], || unsafe {
            llm_ops::cast_f32_f16_split(sb.ptr(), out.ptr(), lo.ptr(), k as i32, m as i32, nb0, nb1, null_mut())
        });
        let (mut want_hi, mut want_lo) = (Vec::new(), Vec::new());
        for mm in 0..m {
            for kk in 0..k {
                let v = at(mm, kk);
                let h = f32_to_f16(v.clamp(-65504.0, 65504.0));
                want_hi.extend(h.to_le_bytes());
                want_lo.extend(f32_to_f16((v - f16_to_f32(h)).clamp(-65504.0, 65504.0)).to_le_bytes());
            }
        }
        assert_eq!((&got[0], &got[1]), (&want_hi, &want_lo), "cast_f32_f16_split");
        // cast_contiguous: all nine type pairs.
        let n = 1000usize;
        let vals: Vec<f32> = (0..n).map(|_| rng.unit() * 100.0).collect();
        for st in 0..3 {
            let (src_bytes, widened): (Vec<u8>, Vec<f32>) = match st {
                0 => (bytes_of(&vals, f32::to_le_bytes), vals.clone()),
                1 => {
                    let h: Vec<u16> = vals.iter().map(|&v| f32_to_f16(v)).collect();
                    (bytes_of(&h, u16::to_le_bytes), h.iter().map(|&h| f16_to_f32(h)).collect())
                }
                _ => {
                    let h: Vec<u16> = vals.iter().map(|&v| f32_to_bf16(v)).collect();
                    (bytes_of(&h, u16::to_le_bytes), h.iter().map(|&h| bf16_to_f32(h)).collect())
                }
            };
            let sb = f.bytes(&src_bytes);
            for dt in 0..3 {
                let out = f.zeros(n * if dt == 0 { 4 } else { 2 });
                let what = format!("cast_contiguous {st}->{dt}");
                let got = f.run(&what, &[&out], || unsafe { llm_ops::cast_contiguous(st, dt, sb.ptr(), out.ptr(), n, null_mut()) });
                let want = match dt {
                    0 => bytes_of(&widened, f32::to_le_bytes),
                    1 => bytes_of(&widened, |v| f32_to_f16(v).to_le_bytes()),
                    _ => bytes_of(&widened, |v| f32_to_bf16(v).to_le_bytes()),
                };
                assert_eq!(got[0], want, "{what}");
            }
        }
        // mmv_f32 at one column: the float2 kernel at every workgroup size (K % 4 == 2,
        // K / 2 just under a size picks it), the float4 one at every size (K = 64 ..
        // 5120, the last with its unrolled pair and tail); then three columns. Both
        // mmvf_f32_m1 and mmv_f32 entry points.
        let float2 = [62usize, 126, 190, 254, 318, 382, 446, 510].map(|k| (k, 1usize));
        let float4 = [64usize, 192, 512, 1024, 5120].map(|k| (k, 1usize));
        for (k, m) in float2.into_iter().chain(float4).chain([(5120, 3), (77, 3)]) {
            let n = 48usize;
            let row = k + 4;
            let w: Vec<f32> = (0..n * row).map(|_| rng.unit()).collect();
            let x: Vec<f32> = (0..m * k).map(|_| rng.unit()).collect();
            let (wb, xb) = (f.f32s(&w), f.f32s(&x));
            let mut want = vec![0.0f64; m * n];
            for j in 0..m {
                for r in 0..n {
                    want[j * n + r] = (0..k).map(|l| w[r * row + l] as f64 * x[j * k + l] as f64).sum();
                }
            }
            let out = f.zeros(m * n * 4);
            for entry in 0..2 {
                let what = format!("mmv_f32 k={k} m={m} entry={entry}");
                let got = f.run(&what, &[&out], || unsafe {
                    let op = if entry == 0 { llm_ops::mmvf_f32_m1 } else { llm_ops::mmv_f32 };
                    op(wb.ptr().cast(), xb.ptr().cast(), out.ptr().cast(), k as i32, n as i32, m as i32, row, k, n, null_mut())
                });
                close_abs(&what, &f32s_of(&got[0]), &want, 1e-5);
            }
        }
        // mul_mat_batched: f32 and f16 A, GQA broadcast over dims 2 and 3.
        let (k, n, m, ne2, ne3, a_ne2, a_ne3) = (40usize, 5usize, 3usize, 4usize, 2usize, 2usize, 1usize);
        let b: Vec<f32> = (0..k * m * ne2 * ne3).map(|_| rng.unit()).collect();
        let bb = f.f32s(&b);
        for a_f16 in [0, 1] {
            let es = if a_f16 == 1 { 2 } else { 4 };
            let a_vals: Vec<f32> = (0..k * n * a_ne2 * a_ne3).map(|_| rng.unit()).collect();
            let a_exact: Vec<f32> = a_vals.iter().map(|&v| if a_f16 == 1 { f16_to_f32(f32_to_f16(v)) } else { v }).collect();
            let ab = if a_f16 == 1 { f.u16s(&a_vals.iter().map(|&v| f32_to_f16(v)).collect::<Vec<_>>()) } else { f.f32s(&a_vals) };
            let mut want = vec![0.0f64; n * m * ne2 * ne3];
            for i3 in 0..ne3 {
                for i2 in 0..ne2 {
                    for mm in 0..m {
                        for nn in 0..n {
                            let (a2, a3) = (i2 / (ne2 / a_ne2), i3 / (ne3 / a_ne3));
                            want[((i3 * ne2 + i2) * m + mm) * n + nn] = (0..k)
                                .map(|kk| a_exact[((a3 * a_ne2 + a2) * n + nn) * k + kk] as f64 * b[((i3 * ne2 + i2) * m + mm) * k + kk] as f64)
                                .sum();
                        }
                    }
                }
            }
            let out = f.zeros(want.len() * 4);
            let what = format!("mul_mat_batched a_f16={a_f16}");
            let got = f.run(&what, &[&out], || unsafe {
                llm_ops::mul_mat_batched(
                    a_f16, ab.ptr(), bb.ptr(), out.ptr(), k as i32, n as i32, m as i32, ne2 as i32, ne3 as i32, a_ne2 as i32, a_ne3 as i32,
                    es, es * k, es * k * n, es * k * n * a_ne2, 4, 4 * k, 4 * k * m, 4 * k * m * ne2, 4, 4 * n, 4 * n * m, 4 * n * m * ne2,
                    null_mut(),
                )
            });
            close_abs(&what, &f32s_of(&got[0]), &want, 1e-5);
        }
        // rope_vision: rotated pairs n_dims apart, a pass-through tail, with and without YaRN.
        let (ne0, ne1, ne2, n_dims, sect_0, sect_1) = (20usize, 3usize, 4usize, 8usize, 2usize, 2usize);
        let src: Vec<f32> = (0..ne0 * ne1 * ne2).map(|_| rng.unit()).collect();
        let pos: Vec<i32> = (0..2 * ne2).map(|i| (i * 7 % 23) as i32 + 3).collect();
        let (sb, pb) = (f.f32s(&src), f.i32s(&pos));
        for ext in [0.0f32, 0.5] {
            let (base, fs, af, c0, c1) = (10000.0f32, 0.5f32, 1.2f32, 1.0f32, 3.0f32);
            let mut want = vec![0.0f64; src.len()];
            for i2 in 0..ne2 {
                for i1 in 0..ne1 {
                    let o = (i2 * ne1 + i1) * ne0;
                    for i0 in (0..ne0).step_by(2) {
                        if i0 < 2 * n_dims {
                            let ic = i0 / 2;
                            let sector = ic % (sect_0 + sect_1);
                            let (p, tb) = if sector < sect_1 {
                                (sector as f64, pos[i2] as f64)
                            } else {
                                (sector as f64 - sect_0 as f64, pos[i2 + ne2] as f64)
                            };
                            let te = tb * (base as f64).powf(-2.0 / n_dims as f64 * p);
                            let mut theta = fs as f64 * te;
                            let mut ms = af as f64;
                            if ext != 0.0 {
                                let y = (ic as f64 - c0 as f64) / (0.001f64).max(c1 as f64 - c0 as f64);
                                let ramp = (1.0 - y.clamp(0.0, 1.0)) * ext as f64;
                                theta = theta * (1.0 - ramp) + te * ramp;
                                ms *= 1.0 + 0.1 * (1.0 / fs as f64).ln();
                            }
                            let (x0, x1) = (src[o + ic] as f64, src[o + ic + n_dims] as f64);
                            want[o + ic] = (x0 * theta.cos() - x1 * theta.sin()) * ms;
                            want[o + ic + n_dims] = (x0 * theta.sin() + x1 * theta.cos()) * ms;
                        } else {
                            want[o + i0] = src[o + i0] as f64;
                            want[o + i0 + 1] = src[o + i0 + 1] as f64;
                        }
                    }
                }
            }
            let out = f.zeros(src.len() * 4);
            let what = format!("rope_vision ext={ext}");
            let got = f.run(&what, &[&out], || unsafe {
                llm_ops::rope_vision(
                    sb.ptr(), pb.ptr().cast(), out.ptr(), ne0 as i32, ne1 as i32, ne2 as i32, 1, n_dims as i32, sect_0 as i32, sect_1 as i32,
                    base, fs, ext, af, c0, c1, 4, 4 * ne0, 4 * ne0 * ne1, 4 * ne0 * ne1 * ne2, 4, 4 * ne0, 4 * ne0 * ne1, 4 * ne0 * ne1 * ne2,
                    null_mut(),
                )
            });
            close_abs(&what, &f32s_of(&got[0]), &want, 1e-5);
        }
        // upscale_bilinear 7x5 -> 16x9 (aa 0) and 16x12 -> 6x5 (aa 1), two planes.
        for (aa, ne00, ne01, ne0, ne1) in [(0, 7usize, 5usize, 16usize, 9usize), (1, 16, 12, 6, 5)] {
            let planes = 2;
            let src: Vec<f32> = (0..ne00 * ne01 * planes).map(|_| rng.unit()).collect();
            let sb = f.f32s(&src);
            let (sfx, sfy, poffs) = (ne0 as f32 / ne00 as f32, ne1 as f32 / ne01 as f32, 0.5f32);
            let mut want = vec![0.0f64; ne0 * ne1 * planes];
            for p in 0..planes {
                let s = |y: usize, x: usize| src[(p * ne01 + y) * ne00 + x] as f64;
                for i1 in 0..ne1 {
                    let f01 = (i1 as f64 + 0.5) / sfy as f64 - 0.5;
                    for i0 in 0..ne0 {
                        let f00 = (i0 as f64 + 0.5) / sfx as f64 - 0.5;
                        want[(p * ne1 + i1) * ne0 + i0] = if aa == 1 {
                            let (s0, s1) = ((1.0f64).max(1.0 / sfx as f64), (1.0f64).max(1.0 / sfy as f64));
                            let (mut sum, mut ws) = (0.0, 0.0);
                            let (x0, x1) = ((f00 - s0 + 0.5).floor().max(0.0) as usize, ((f00 + s0 + 0.5).ceil() as usize).min(ne00));
                            let (y0, y1) = ((f01 - s1 + 0.5).floor().max(0.0) as usize, ((f01 + s1 + 0.5).ceil() as usize).min(ne01));
                            for y in y0..y1 {
                                let wy = (1.0 - (y as f64 - f01).abs() / s1).max(0.0);
                                for x in x0..x1 {
                                    let w = (1.0 - (x as f64 - f00).abs() / s0).max(0.0) * wy;
                                    sum += s(y, x) * w;
                                    ws += w;
                                }
                            }
                            if ws > 0.0 { sum / ws } else { 0.0 }
                        } else {
                            let cl = |v: f64, n: usize| (v.floor().max(0.0) as usize).min(n - 1);
                            let (x0, y0) = (cl(f00, ne00), cl(f01, ne01));
                            let (x1, y1) = ((x0 + 1).min(ne00 - 1), (y0 + 1).min(ne01 - 1));
                            let (fx, fy) = ((f00 - x0 as f64).clamp(0.0, 1.0), (f01 - y0 as f64).clamp(0.0, 1.0));
                            s(y0, x0) * (1.0 - fx) * (1.0 - fy) + s(y0, x1) * fx * (1.0 - fy) + s(y1, x0) * (1.0 - fx) * fy + s(y1, x1) * fx * fy
                        };
                    }
                }
            }
            let out = f.zeros(want.len() * 4);
            let what = format!("upscale_bilinear aa={aa}");
            let got = f.run(&what, &[&out], || unsafe {
                llm_ops::upscale_bilinear(
                    sb.ptr(), out.ptr(), ne00 as i32, ne01 as i32, ne0 as i32, ne1 as i32, planes as i32, 1, 1.0, 1.0, sfx, sfy, poffs, aa,
                    4, 4 * ne00, 4 * ne00 * ne01, 4 * ne00 * ne01 * planes, 4 * ne0, 4 * ne0 * ne1, 4 * ne0 * ne1 * planes, null_mut(),
                )
            });
            close_abs(&what, &f32s_of(&got[0]), &want, 1e-5);
        }
        // im2col_1d_f32: exact copies with zero padding.
        let (iw, ic, n, kw, s0, p0, d0) = (37usize, 3usize, 2usize, 5usize, 2usize, 3usize, 2usize);
        let ow = (iw + 2 * p0 - d0 * (kw - 1) - 1) / s0 + 1;
        let src: Vec<f32> = (0..n * ic * iw).map(|_| rng.unit()).collect();
        let sb = f.f32s(&src);
        let out = f.zeros(n * ow * ic * kw * 4);
        let got = f.run("im2col_1d_f32", &[&out], || unsafe {
            llm_ops::im2col_1d_f32(sb.ptr(), out.ptr(), iw as i32, ic as i32, n as i32, kw as i32, ow as i32, s0 as i32, p0 as i32, d0 as i32, null_mut())
        });
        let mut want = Vec::new();
        for nn in 0..n {
            for o in 0..ow {
                for c in 0..ic {
                    for kk in 0..kw {
                        let x = (o * s0 + kk * d0) as i64 - p0 as i64;
                        want.push(if (0..iw as i64).contains(&x) { src[(nn * ic + c) * iw + x as usize] } else { 0.0 });
                    }
                }
            }
        }
        assert_eq!(got[0], bytes_of(&want, f32::to_le_bytes), "im2col_1d_f32");
        // im2col_2d_f32 on strided planes of a guarded buffer, padded and cropped (negative
        // padding), as f32 and as rounded f16.
        for (iw, ih, ic, n, kw, kh, [s0, s1], [p0, p1], [d0, d1]) in [
            (19usize, 7usize, 31usize, 2usize, 3usize, 3usize, [1i64, 1i64], [1i64, 1i64], [1i64, 1i64]),
            (16, 9, 3, 3, 8, 3, [4, 1], [2, 1], [1, 1]),
            (14, 11, 6, 1, 7, 7, [2, 2], [3, 3], [1, 1]),
            (12, 10, 4, 2, 3, 2, [1, 2], [-1, 2], [2, 3]),
        ] {
            let out_len = |i: usize, k: usize, s: i64, p: i64, d: i64| ((i as i64 + 2 * p - d * (k as i64 - 1) - 1) / s + 1) as usize;
            let (ow, oh) = (out_len(iw, kw, s0, p0, d0), out_len(ih, kh, s1, p1, d1));
            let (plane, item) = (iw * ih + 5, (iw * ih + 5) * ic + 3);
            let src: Vec<f32> = (0..n * item).map(|_| rng.unit() * 3.0).collect();
            let sb = f.f32s(&src);
            let mut want = Vec::new();
            for (nn, oy, ox) in (0..n).flat_map(|a| (0..oh).flat_map(move |b| (0..ow).map(move |c| (a, b, c)))) {
                for (c, ky, kx) in (0..ic).flat_map(|a| (0..kh).flat_map(move |b| (0..kw).map(move |c| (a, b, c)))) {
                    let (x, y) = (ox as i64 * s0 + kx as i64 * d0 - p0, oy as i64 * s1 + ky as i64 * d1 - p1);
                    let inside = (0..iw as i64).contains(&x) && (0..ih as i64).contains(&y);
                    want.push(if inside { src[nn * item + c * plane + y as usize * iw + x as usize] } else { 0.0 });
                }
            }
            for to_f16 in [false, true] {
                let want = if to_f16 { bytes_of(&want, |v| f32_to_f16(v).to_le_bytes()) } else { bytes_of(&want, f32::to_le_bytes) };
                let out = f.zeros(want.len());
                let what = format!("im2col_2d_f32 {iw}x{ih} k {kw}x{kh} to_f16={to_f16}");
                let got = f.run(&what, &[&out], || unsafe {
                    llm_ops::im2col_2d_f32(
                        sb.ptr(), out.ptr(), iw as i32, ih as i32, ic as i32, n as i32, kw as i32, kh as i32, ow as i32, oh as i32,
                        s0 as i32, s1 as i32, p0 as i32, p1 as i32, d0 as i32, d1 as i32, plane * 4, item * 4, to_f16, null_mut(),
                    )
                });
                assert_eq!(got[0], want, "{what}");
            }
        }
        // upscale_nearest into padded destination rows: the padding stays untouched.
        for (s, d) in [([5usize, 3, 2, 2], [10usize, 6, 2, 2]), ([70, 2, 3, 1], [280, 2, 3, 1]), ([7, 5, 2, 1], [16, 9, 4, 3])] {
            let src: Vec<f32> = (0..s.iter().product()).map(|_| rng.unit()).collect();
            let sb = f.f32s(&src);
            let sf: [f32; 4] = std::array::from_fn(|a| d[a] as f32 / s[a] as f32);
            let row = d[0] + 3;
            let mut want = vec![0.0f32; row * d[1] * d[2] * d[3]];
            for i in 0..d.iter().product() {
                let at = [i % d[0], i / d[0] % d[1], i / (d[0] * d[1]) % d[2], i / (d[0] * d[1] * d[2])];
                let from: [usize; 4] = std::array::from_fn(|a| (at[a] as f32 / sf[a]) as usize);
                want[((at[3] * d[2] + at[2]) * d[1] + at[1]) * row + at[0]] = src[((from[3] * s[2] + from[2]) * s[1] + from[1]) * s[0] + from[0]];
            }
            let out = f.zeros(want.len() * 4);
            let what = format!("upscale_nearest {s:?} -> {d:?}");
            let got = f.run(&what, &[&out], || unsafe {
                llm_ops::upscale_nearest(
                    sb.ptr(), out.ptr(), s.map(|v| v as i32), d.map(|v| v as i32), sf, [4, 4 * s[0], 4 * s[0] * s[1], 4 * s[0] * s[1] * s[2]],
                    4 * row, 4 * row * d[1], 4 * row * d[1] * d[2], null_mut(),
                )
            });
            assert_eq!(got[0], bytes_of(&want, f32::to_le_bytes), "{what}");
            for bad in [f32::INFINITY, f32::NAN, 0.0] {
                let code = unsafe {
                    llm_ops::upscale_nearest(
                        sb.ptr(), out.ptr(), s.map(|v| v as i32), d.map(|v| v as i32), [sf[0], bad, sf[2], sf[3]],
                        [4, 4 * s[0], 4 * s[0] * s[1], 4 * s[0] * s[1] * s[2]], 4 * row, 4 * row * d[1], 4 * row * d[1] * d[2], null_mut(),
                    )
                };
                assert_eq!(code, 1, "{what} with scale {bad}");
            }
        }
        // copy_strided: a transposed [6, 5, 4] source into a reshaped [10, 3, 4] dest, 2 and 4 bytes.
        for es in [2usize, 4] {
            let (s_ne, d_ne) = ([6usize, 5, 4, 1], [10usize, 3, 4, 1]);
            let total = 120;
            let s_nb = [es * 5 * 4, es, es * 5, es * 6 * 5 * 4];
            let d_nb = [es, es * 12, es * 12 * 3, es * 12 * 3 * 4];
            let src = rng.bytes(total * es);
            let sb = f.bytes(&src);
            let out = f.zeros(12 * 3 * 4 * es);
            let what = format!("copy_strided {es}B");
            let got = f.run(&what, &[&out], || unsafe {
                llm_ops::copy_strided(
                    es as i32, sb.ptr(), out.ptr(), s_ne[0] as i32, s_ne[1] as i32, s_ne[2] as i32, s_ne[3] as i32, d_ne[0] as i32,
                    d_ne[1] as i32, d_ne[2] as i32, d_ne[3] as i32, s_nb[0], s_nb[1], s_nb[2], s_nb[3], d_nb[0], d_nb[1], d_nb[2], d_nb[3],
                    null_mut(),
                )
            });
            let mut want = vec![0u8; out.read().len()];
            for flat in 0..total {
                let split = |ne: [usize; 4]| [flat % ne[0], flat / ne[0] % ne[1], flat / (ne[0] * ne[1]) % ne[2], flat / (ne[0] * ne[1] * ne[2])];
                let (si, di) = (split(s_ne), split(d_ne));
                let so: usize = (0..4).map(|a| si[a] * s_nb[a]).sum();
                let dof: usize = (0..4).map(|a| di[a] * d_nb[a]).sum();
                want[dof..dof + es].copy_from_slice(&src[so..so + es]);
            }
            assert_eq!(got[0], want, "{what}");
        }
        // flash_decode: f16 and q8_0 K/V, GQA, masked keys, D = 128 and 256.
        for (kv_q8, d) in [(0, 128usize), (1, 128), (0, 256), (1, 256)] {
            let (kc, n_q, h, hkv) = (37usize, 2usize, 4usize, 2usize);
            let scale = 1.0 / (d as f32).sqrt();
            let q: Vec<f32> = (0..n_q * h * d).map(|_| rng.unit()).collect();
            let kv_vals = |rng: &mut Rng| -> (Vec<u8>, Vec<f64>, usize) {
                let vals: Vec<f32> = (0..hkv * kc * d).map(|_| rng.unit() * 2.0).collect();
                if kv_q8 == 1 {
                    let row = d / 32 * 34;
                    let bytes: Vec<u8> = vals.chunks(d).flat_map(q8_0_row).collect();
                    let seen = bytes
                        .chunks(34)
                        .flat_map(|b| {
                            let dd = f16_to_f32(u16::from_le_bytes([b[0], b[1]]));
                            b[2..].iter().map(move |&qv| f16_to_f32(f32_to_f16(dd * qv as i8 as f32)) as f64).collect::<Vec<_>>()
                        })
                        .collect();
                    (bytes, seen, row)
                } else {
                    let h: Vec<u16> = vals.iter().map(|&v| f32_to_f16(v)).collect();
                    (bytes_of(&h, u16::to_le_bytes), h.iter().map(|&x| f16_to_f32(x) as f64).collect(), d * 2)
                }
            };
            let (kb, kd, krow) = kv_vals(&mut rng);
            let (vb, vd, vrow) = kv_vals(&mut rng);
            let mask: Vec<u16> = (0..n_q * kc)
                .map(|i| match i % 7 {
                    3 => 0xfc00,
                    5 => 0xfbff, // -65504: skipped like -inf
                    _ => f32_to_f16(rng.unit() * 0.5),
                })
                .collect();
            let (qb, kbf, vbf, mb) = (f.f32s(&q), f.bytes(&kb), f.bytes(&vb), f.u16s(&mask));
            let mut want = vec![0.0f64; n_q * h * d];
            for iq in 0..n_q {
                for hh in 0..h {
                    let kvh = hh / (h / hkv);
                    let qv = &q[(hh * n_q + iq) * d..][..d];
                    let mut scores = Vec::new();
                    for key in 0..kc {
                        let mv = f16_to_f32(mask[iq * kc + key]);
                        if mv == f32::NEG_INFINITY || mv < -65500.0 {
                            continue;
                        }
                        let kr = &kd[(kvh * kc + key) * d..][..d];
                        let s: f64 = qv.iter().zip(kr).map(|(&a, &b)| a as f64 * b).sum::<f64>() * scale as f64 + mv as f64;
                        scores.push((key, s));
                    }
                    let mx = scores.iter().fold(f64::NEG_INFINITY, |a, s| a.max(s.1));
                    let l: f64 = scores.iter().map(|s| (s.1 - mx).exp()).sum();
                    for i in 0..d {
                        want[(iq * h + hh) * d + i] = scores.iter().map(|&(key, s)| (s - mx).exp() * vd[(kvh * kc + key) * d + i]).sum::<f64>() / l;
                    }
                }
            }
            let out = f.zeros(want.len() * 4);
            let what = format!("flash_decode kv_q8={kv_q8} d={d}");
            let got = f.run(&what, &[&out], || unsafe {
                llm_ops::flash_decode(
                    qb.ptr(), kbf.ptr(), vbf.ptr(), mb.ptr(), out.ptr(), d as i32, d as i32, kc as i32, n_q as i32, h as i32, hkv as i32, scale,
                    d * 4, d * 4 * n_q, krow, krow * kc, vrow, vrow * kc, kc * 2, d * 4, d * 4 * h, kv_q8, null_mut(),
                )
            });
            close_abs(&what, &f32s_of(&got[0]), &want, 1e-5);
        }
    }

    #[test]
    fn parity_sample_weigh_bit_exact() {
        let f = Fixture::new();
        let mut rng = Rng(0x5a3e);
        // Odd vocab sizes take every tail path; caps 256 / 300 / 1024 sort 256, 512, 1024 keys.
        for (vocab, cap) in [(1024usize, 64usize), (4103, 256), (4103, 300), (32000, 1024), (151936, 64), (151936, 1024)] {
            let rows = 2usize;
            let lstride = vocab + 16;
            let mut logits: Vec<f32> = (0..rows * lstride).map(|_| rng.unit() * 8.0).collect();
            // Row 1 ties at the threshold (more equal top logits than `cap`, spread over
            // several 1024-token chunks); row 0 has a distinct cutoff weight.
            for i in 0..cap + 40 {
                logits[lstride + (100 + i * 13) % vocab] = 9.0;
            }
            let row_idx = [1i32, 0];
            let pens: Vec<Vec<(u32, f32)>> = vec![
                vec![(3, 0.5), (150, 1.25), (vocab as u32 - 1, 2.0), (vocab as u32 + 5, 1.0), (1100, 0.75)],
                Vec::new(),
            ];
            let pen_off = [0i32, pens[0].len() as i32, (pens[0].len() + pens[1].len()) as i32];
            let pen_tok: Vec<u32> = pens.iter().flatten().map(|p| p.0).collect();
            let pen_val: Vec<f32> = pens.iter().flatten().map(|p| p.1).collect();
            let temps = [0.7f32, 1.3];
            let nchunks = vocab.div_ceil(1024);
            let w_stride = vocab + 8;
            let out_stride = 16 + 8 * cap + 16;
            let (lb, rb, ob, tb, vb, tmb) = (
                f.f32s(&logits),
                f.i32s(&row_idx),
                f.i32s(&pen_off),
                f.bytes(&bytes_of(&pen_tok, u32::to_le_bytes)),
                f.f32s(&pen_val),
                f.f32s(&temps),
            );
            let (w, cmax, csum, out) =
                (f.zeros(rows * w_stride * 4), f.zeros(rows * nchunks * 4), f.zeros(rows * nchunks * 4), f.zeros(rows * out_stride));
            let what = format!("sample_weigh vocab={vocab} cap={cap}");
            let got = f.run(&what, &[&out], || unsafe {
                llm_ops::sample_weigh(
                    lb.ptr(), lstride, rb.ptr().cast(), vocab as i32, rows as i32, ob.ptr().cast(), tb.ptr().cast(), vb.ptr().cast(),
                    tmb.ptr().cast(), w.ptr().cast(), w_stride, cmax.ptr().cast(), csum.ptr().cast(), cap as i32, out.ptr(), out_stride,
                    null_mut(),
                )
            });
            for r in 0..rows {
                let src = row_idx[r] as usize;
                let want = sample_weigh_row(&logits[src * lstride..src * lstride + vocab], &pens[r], temps[r], cap);
                let row = &got[0][r * out_stride..(r + 1) * out_stride];
                assert_eq!(&row[..want.len()], &want[..], "{what} row {r}");
            }
        }
    }

    #[test]
    fn parity_gdn_state_cache_and_cuda_graph_capture() {
        let f = Fixture::new();
        let mut rng = Rng(0x6d17);
        for (sv, gate_g, n_seqs, checkpoints) in [(128usize, 1usize, 1usize, 0), (128, 128, 3, 0), (128, 1, 3, 1), (128, 128, 1, 1), (64, 1, 3, 0), (64, 64, 1, 1)] {
            let (h, n_tokens) = (4usize, 3usize);
            let plane = sv * sv * h;
            let row_stride = plane + 32;
            let (q_h, q_t, q_s) = (sv, sv * h, sv * h * n_tokens);
            let q: Vec<f32> = (0..q_s * n_seqs).map(|_| rng.unit() * 0.3).collect();
            let k: Vec<f32> = (0..q_s * n_seqs).map(|_| rng.unit() * 0.3).collect();
            let v: Vec<f32> = (0..q_s * n_seqs).map(|_| rng.unit()).collect();
            let g: Vec<f32> = (0..n_seqs * n_tokens * h * gate_g).map(|_| -0.5 * (rng.unit() + 1.0)).collect();
            let beta: Vec<f32> = (0..n_seqs * n_tokens * h).map(|_| 0.5 + 0.5 * rng.unit().abs()).collect();
            let cache_rows = 20usize;
            let cache: Vec<f32> = (0..cache_rows * row_stride).map(|_| rng.unit() * 0.1).collect();
            let read_rows: Vec<i32> = (0..n_seqs).map(|s| [5, 1, 6][s]).collect();
            // In place without checkpoints (resume row = write row); per-token rows with them.
            let write_rows: Vec<i32> = if checkpoints == 1 {
                // Rows no sequence reads, each written once.
                (0..n_tokens * n_seqs).map(|i| 8 + i as i32).collect()
            } else {
                read_rows.clone()
            };
            let mut want_cache: Vec<f64> = cache.iter().map(|&x| x as f64).collect();
            let mut want_dst = vec![0.0f64; n_seqs * n_tokens * h * sv];
            let scale = 1.0 / (sv as f64).sqrt();
            for seq in 0..n_seqs {
                for head in 0..h {
                    for col in 0..sv {
                        let base = |row: i32| row as usize * row_stride + head * sv * sv + col * sv;
                        let mut s: Vec<f64> = (0..sv).map(|i| cache[base(read_rows[seq]) + i] as f64).collect();
                        for t in 0..n_tokens {
                            let qo = seq * q_s + t * q_t + head * q_h;
                            let gb = (seq * n_tokens + t) * h + head;
                            let e: Vec<f64> = (0..sv).map(|i| if gate_g == 1 { (g[gb] as f64).exp() } else { (g[gb * sv + i] as f64).exp() }).collect();
                            let kv: f64 = (0..sv).map(|i| e[i] * s[i] * k[qo + i] as f64).sum();
                            let delta = (v[qo + col] as f64 - kv) * beta[gb] as f64;
                            for i in 0..sv {
                                s[i] = e[i] * s[i] + k[qo + i] as f64 * delta;
                            }
                            want_dst[gb * sv + col] = (0..sv).map(|i| s[i] * q[qo + i] as f64).sum::<f64>() * scale;
                            if checkpoints == 1 {
                                let b = base(write_rows[t * n_seqs + seq]);
                                want_cache[b..b + sv].copy_from_slice(&s);
                            }
                        }
                        if checkpoints == 0 {
                            let b = base(write_rows[seq]);
                            want_cache[b..b + sv].copy_from_slice(&s);
                        }
                    }
                }
            }
            let (qb, kb, vb, gbuf, bb, rr, wr) =
                (f.f32s(&q), f.f32s(&k), f.f32s(&v), f.f32s(&g), f.f32s(&beta), f.i32s(&read_rows), f.i32s(&write_rows));
            let cb = f.f32s(&cache);
            let dst = f.zeros(want_dst.len() * 4);
            let run = |stream| unsafe {
                llm_ops::gated_delta_net(
                    qb.ptr(), kb.ptr(), vb.ptr(), gbuf.ptr(), bb.ptr(), null_mut(), dst.ptr(), sv as i32, h as i32, n_tokens as i32,
                    n_seqs as i32, gate_g as i32, h as i32, h as i32, q_h, q_t, q_s, q_h, q_t, q_s, q_h, q_t, q_s, checkpoints, cb.ptr(),
                    rr.ptr(), wr.ptr(), row_stride as i64, stream,
                )
            };
            let what = format!("gated_delta_net state cache sv={sv} gate_g={gate_g} n_seqs={n_seqs} checkpoints={checkpoints}");
            cb.device.upload(cb.address, &bytes_of(&cache, f32::to_le_bytes), null_mut()).unwrap();
            dst.clear();
            assert_eq!(run(null_mut()), 0, "{what}");
            close_abs(&format!("{what} dst"), &dst.f32s(), &want_dst, 1e-4);
            close_abs(&format!("{what} cache"), &cb.f32s(), &want_cache, 1e-4);
        }
        // A preloaded decode step captures into a CUDA graph: no compile (900) inside.
        #[cfg(makepad_ai_cuda_kernels)]
        {
            use makepad_ai_cuda::driver as cuda;
            makepad_ai_cuda::splash_llm::preload_llm_kernels(0).unwrap();
            let stream = cuda::create_non_blocking_stream().unwrap();
            let (k, n) = (256usize, 64usize);
            let w = random_rows(&mut rng, 0, 2 * n, k);
            let wb = f.bytes(&w);
            let x = f.f32s(&activations(&mut rng, k));
            let y = f.zeros(k / 32 * 36);
            let out = f.zeros(n * 4);
            let rows = f.i32s(&[1]);
            let cache16 = f.zeros(4 * k * 2);
            let cache8 = f.zeros(4 * k / 32 * 34);
            let vocab = 2048usize;
            let logits = f.f32s(&activations(&mut rng, vocab));
            let (row_idx, pen_off, temps) = (f.i32s(&[0]), f.i32s(&[0, 0]), f.f32s(&[0.8]));
            let (sw, cmax, csum, sout) = (f.zeros(vocab * 4), f.zeros(8), f.zeros(8), f.zeros(16 + 8 * 64));
            let (sv, h) = (128usize, 2usize);
            let qkv = f.f32s(&activations(&mut rng, sv * h));
            let gate = f.f32s(&[-0.3, -0.2]);
            let beta = f.f32s(&[0.5, 0.7]);
            let gcache = f.zeros(2 * sv * sv * h * 4);
            let grows = f.i32s(&[1]);
            let gdst = f.zeros(sv * h * 4);
            let row_bytes = k / 256 * 144;
            let step = |s| unsafe {
                [
                    llm_ops::quantize_q81(x.ptr().cast(), y.ptr(), k as i32, s),
                    llm_ops::mmv_quant_q81(0, wb.ptr(), y.ptr(), out.ptr().cast(), k as i32, n as i32, 1, row_bytes, n, s),
                    llm_ops::mmv_quant_q81_swiglu(0, wb.ptr(), wb.ptr().cast::<u8>().add(n * row_bytes).cast(), y.ptr(), out.ptr().cast(), k as i32, n as i32, 1, row_bytes, row_bytes, s),
                    llm_ops::set_rows(1, x.ptr(), rows.ptr().cast(), cache16.ptr(), k as i32, 1, k * 4, k * 2, s),
                    llm_ops::set_rows(2, x.ptr(), rows.ptr().cast(), cache8.ptr(), k as i32, 1, k * 4, k / 32 * 34, s),
                    llm_ops::sample_weigh(
                        logits.ptr(), vocab, row_idx.ptr().cast(), vocab as i32, 1, pen_off.ptr().cast(), std::ptr::null(), std::ptr::null(),
                        temps.ptr().cast(), sw.ptr().cast(), vocab, cmax.ptr().cast(), csum.ptr().cast(), 64, sout.ptr(), 16 + 8 * 64, s,
                    ),
                    llm_ops::gated_delta_net(
                        qkv.ptr(), qkv.ptr(), qkv.ptr(), gate.ptr(), beta.ptr(), null_mut(), gdst.ptr(), sv as i32, h as i32, 1, 1, 1, h as i32,
                        h as i32, sv, sv * h, sv * h, sv, sv * h, sv * h, sv, sv * h, sv * h, 0, gcache.ptr(), grows.ptr(), grows.ptr(),
                        (sv * sv * h) as i64, s,
                    ),
                ]
            };
            assert_eq!(step(stream), [0; 7], "eager decode step");
            cuda::synchronize_stream(stream).unwrap();
            let eager: Vec<Vec<u8>> = [&out, &cache16, &cache8, &sout, &gdst].iter().map(|b| b.read()).collect();
            gcache.clear();
            cuda::begin_stream_capture(stream, cuda::CUDA_STREAM_CAPTURE_MODE_THREAD_LOCAL).unwrap();
            let statuses = step(stream);
            let graph = cuda::end_stream_capture(stream).unwrap();
            assert_eq!(statuses, [0; 7], "decode step under CUDA Graph capture");
            let exec = graph.instantiate().unwrap();
            for b in [&out, &cache16, &cache8, &sout, &gdst] {
                b.clear();
            }
            exec.launch(stream).unwrap();
            cuda::synchronize_stream(stream).unwrap();
            let replay: Vec<Vec<u8>> = [&out, &cache16, &cache8, &sout, &gdst].iter().map(|b| b.read()).collect();
            assert_eq!(eager, replay, "graph replay matches the eager step");
            drop(exec);
            cuda::destroy_stream(stream).unwrap();
        }
    }
}
