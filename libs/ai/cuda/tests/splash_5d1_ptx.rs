//! Slice 5d1 FlashAttention-2 kernels (`kernels/splash/llm_fattn_{vec,mma}.splash`):
//! offline PTX emission checks for every launched specialization, then (Linux/Windows
//! with a driver) parity against a CPU reference and between the kernels, and CUDA
//! graph capture.
use makepad_ai_cuda::ptx_library::Library;
use makepad_ai_cuda::splash_llm_fattn::{fattn_mma_fixup_bytes, fattn_specs, fattn_vec_tmp_bytes, FATTN_SPLASH_SOURCES};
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

/// Bytes of static shared memory `ptx` declares.
fn static_shared(ptx: &str) -> usize {
    ptx.lines()
        .filter(|l| l.trim_start().starts_with(".shared"))
        .filter_map(|l| l.rsplit_once('[').and_then(|(_, n)| n.trim_end_matches("];").parse::<usize>().ok()))
        .sum()
}

#[test]
fn emit_all_5d1_kernels_clean_ptx() {
    let mut lib = Library::new(FATTN_SPLASH_SOURCES).unwrap();
    for arch in [PtxArch::Sm80, PtxArch::Sm120] {
        for key in fattn_specs() {
            let ptx = ptx_of(&mut lib, key.name, arch, key.constants());
            let what = format!("{} {:?} {arch:?}", key.name, key.constants());
            assert!(!has_local(&ptx), "{what} uses .local memory");
            assert!(!ptx.contains(".extern .shared"), "{what}: dynamic shared memory");
            assert!(static_shared(&ptx) <= 49152, "{what}: {} B static shared", static_shared(&ptx));
            if key.name.starts_with("fattn_mma_d") {
                for op in [
                    "mma.sync.aligned.m16n8k16.row.col.f32.f16.f16.f32",
                    "mma.sync.aligned.m16n8k16.row.col.f16.f16.f16.f16",
                    "ldmatrix.sync.aligned.m8n8.x4.shared.b16",
                    "ldmatrix.sync.aligned.m8n8.x4.trans.shared.b16",
                    "mul.f16x2",
                    ".minnctapersm 2",
                    ".reqntid 32, 4, 1",
                ] {
                    assert!(ptx.contains(op), "{what}: no {op}");
                }
                let q8 = key.constants().contains(&("kv_q8", 1));
                let d128 = key.name.ends_with("d128");
                let copy = if q8 && d128 { "cp.async.ca.shared.global" } else { "cp.async.cg.shared.global" };
                assert!(ptx.contains(copy), "{what}: no {copy}");
                // Every tile load is statically aligned: no runtime alignment fallback.
                assert!(!ptx.contains("ld.shared.b16") && !ptx.contains("ld.shared.u16"), "{what}: scalar tile loads");
            }
            if key.name.starts_with("fattn_vec_d") {
                assert!(ptx.contains(".reqntid 32, 4, 1"), "{what}: workgroup");
                if key.constants().contains(&("kv_q8", 0)) {
                    assert!(ptx.contains("ld.global.v4.u32") || ptx.contains("ld.global.v4.b32"), "{what}: no 16-byte K loads\n");
                }
            }
        }
    }
}

#[test]
fn fp8_fa2_native_products() {
    use makepad_ai_cuda::splash_diff_mma::FP8_FA2_SOURCES;
    let mut lib = Library::new(FP8_FA2_SOURCES).unwrap();
    for arch in [PtxArch::Sm89, PtxArch::Sm120] {
        let pack = ptx_of(&mut lib, "fa2_fp8_pack", arch, &[]);
        assert!(pack.contains("cvt.rn.satfinite.e4m3x2.f32"));
        for (name, d) in [("fa2_fp8_d64", 64), ("fa2_fp8_d128", 128)] {
            for q_f32 in [0, 1] {
                let ptx = ptx_of(&mut lib, name, arch, &[("q_f32", q_f32)]);
                let what = format!("{name} {arch:?} q_f32={q_f32}");
                // QK has four N8 atoms per K32. PV has D/8 N8 atoms at K32.
                let mma = "mma.sync.aligned.m16n8k32.row.col.f32.e4m3.e4m3.f32";
                assert_eq!(ptx.matches(mma).count(), 4 * (d / 32) + d / 8, "{what}");
                assert!(ptx.contains("cvt.rn.satfinite.e4m3x2.f32"), "{what}");
                assert!(ptx.contains(&format!(".reqntid {}, 1, 1", d * 2)), "{what}");
                assert!(!has_local(&ptx), "{what}");
                assert_eq!(static_shared(&ptx), d * (36 * 4 + 4 + 24 * 2 + 16 * 4) + 32 * 8, "{what}");
            }
        }
    }
    assert!(lib.compile("fa2_fp8_d64", PtxArch::Sm86).is_err());
}

#[test]
fn host_scratch_formulas() {
    use makepad_ai_cuda::splash_diff_mma::fa2_fp8_workspace_bytes;
    assert_eq!(fa2_fp8_workspace_bytes(17, 3, 64), Some(2 * 17 * 3 * 68));
    assert_eq!(fa2_fp8_workspace_bytes(4096, 8, 128), Some(2 * 4096 * 8 * 132));
    assert_eq!(fa2_fp8_workspace_bytes(1, 0, 64), None);
    assert_eq!(fa2_fp8_workspace_bytes(1, 1, 96), None);
    assert_eq!(fa2_fp8_workspace_bytes(u32::MAX, u32::MAX, 128), None);
    // The scratch sizes the launchers ask for.
    assert_eq!(fattn_mma_fixup_bytes(0), 0);
    assert_eq!(fattn_mma_fixup_bytes(-3), 0);
    assert_eq!(fattn_mma_fixup_bytes(170), 170 * 8 * 64 * 130 * 8);
    assert_eq!(fattn_vec_tmp_bytes(0, 32, 4096), 0);
    assert_eq!(fattn_vec_tmp_bytes(1, 0, 4096), 0);
    assert_eq!(fattn_vec_tmp_bytes(1, 32, 0), 0);
    // 4096 rows: 32 blocks of 128 (520 B each) beat 16 of 256 (1032 B each).
    assert_eq!(fattn_vec_tmp_bytes(1, 32, 4096), 32 * 520 * 32);
    // 100 rows: one block of either; the 256 bound is larger.
    assert_eq!(fattn_vec_tmp_bytes(2, 3, 100), 1032 * 2 * 3);
    // No cap on the block count (65536 rows: 512 blocks of 128).
    assert_eq!(fattn_vec_tmp_bytes(1, 1, 65536), 512 * 520);
}

/// The kernels read whole blocks of a KV cache padded to 256 rows, so both entry points
/// refuse any other context length before they reach a device.
#[test]
fn kc_tail_is_rejected() {
    use makepad_ai_cuda::splash_llm_fattn::{try_fattn_mma, try_fattn_vec};
    use std::ffi::c_void;
    use std::ptr::null_mut;
    let p = 64usize as *const c_void;
    let (dst, tmp) = (128usize as *mut c_void, 192usize as *mut f32);
    for kc in [1, 255, 300, 384, 4100] {
        let mma = unsafe {
            try_fattn_mma(p, p, p, p, dst, 128, 128, kc, 4, 8, 8, 1.0, 512, 4096, 256, 0, 256, 0, 0, 0, 0, 0, 120, 0, tmp, null_mut())
        };
        assert_eq!(mma, 1, "fattn_mma kc {kc}");
        let vec =
            unsafe { try_fattn_vec(p, p, p, p, dst, 128, 128, kc, 1, 8, 8, 1.0, 512, 4096, 256, 0, 256, 0, 0, 0, 0, 0, 0, tmp, null_mut()) };
        assert_eq!(vec, 1, "fattn_vec kc {kc}");
    }
}

// Independent nearest-even reference, using the loader's 127 finite
// positive values including zero. No bit conversion shared with the writer.
fn fp8_head(values: &[f32]) -> Vec<u8> {
    use makepad_ai_loader::quant::f8_e4m3_to_f32;
    let peak = values.iter().fold(0.0f32, |m, x| m.max(x.abs()));
    let mut scale = peak / 448.0;
    if scale == 0.0 { scale = 1.0; }
    let mut bytes = scale.to_le_bytes().to_vec();
    let codes = std::array::from_fn::<_, 127, _>(|i| f8_e4m3_to_f32(i as u8));
    for &value in values {
        let v = value.abs() / scale;
        let hi = codes.partition_point(|&x| x < v).min(126);
        let lo = hi.saturating_sub(1);
        let mid = (codes[lo] + codes[hi]) * 0.5;
        let code = if v < mid || (v == mid && lo % 2 == 0) { lo } else { hi };
        bytes.push(code as u8 | (u8::from(value.is_sign_negative()) << 7));
    }
    bytes
}

#[test]
fn scaled_fp8_reference_covers_subnormals_ties_and_outliers() {
    assert_eq!(&fp8_head(&[0.0; 4])[..4], &1.0f32.to_le_bytes());
    let row = fp8_head(&[896.0, -896.0, 2.125, 2.375, 1.0 / 256.0, 0.0]);
    assert_eq!(&row[..4], &2.0f32.to_le_bytes());
    assert_eq!(&row[4..], &[126, 254, 56, 58, 1, 0]);
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
mod gpu {
    use makepad_ai_cuda::splash_llm_fattn::{fattn_mma_fixup_bytes, fattn_vec_tmp_bytes};
    // Streams and graphs come from the CUDA runtime entry points, stubs in a build without CUDA.
    #[cfg(makepad_ai_cuda_kernels)]
    use makepad_ai_cuda::{driver as cuda, splash_llm_fattn::preload_llm_fattn_kernels};
    use makepad_ai_cuda::{
        llm_ops,
        ptx_driver::{CUdeviceptr, PtxDevice},
    };
    use std::ffi::c_void;
    use std::ptr::null_mut;
    use std::sync::{Arc, Mutex, MutexGuard};

    /// One GPU test at a time on the shared primary context.
    static SERIAL: Mutex<()> = Mutex::new(());

    struct Fixture {
        device: Arc<PtxDevice>,
        nsm: i32,
        cc: i32,
        _serial: MutexGuard<'static, ()>,
    }

    impl Fixture {
        fn new() -> Self {
            let guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
            let device = PtxDevice::primary(0).expect("CUDA PTX driver");
            device.make_current().unwrap();
            let (mut major, mut minor, mut mem, mut nsm) = (0, 0, 0usize, 0);
            let status = unsafe { llm_ops::device_info(0, null_mut(), 0, &mut major, &mut minor, &mut mem, &mut nsm) };
            assert_eq!(status, 0, "device_info");
            Self { device, nsm, cc: major * 100 + minor * 10, _serial: guard }
        }
        fn bytes(&self, data: &[u8]) -> Buffer {
            let address = self.device.alloc(data.len().max(4)).unwrap();
            self.device.upload(address, data, null_mut()).unwrap();
            Buffer { device: self.device.clone(), address, len: data.len() }
        }
        fn zeros(&self, len: usize) -> Buffer {
            self.bytes(&vec![0; len])
        }
    }

    struct Buffer {
        device: Arc<PtxDevice>,
        address: CUdeviceptr,
        len: usize,
    }

    impl Buffer {
        fn ptr(&self) -> *mut c_void {
            self.address as usize as *mut c_void
        }
        fn read(&self) -> Vec<u8> {
            let mut out = vec![0; self.len];
            self.device.download(&mut out, self.address, null_mut()).unwrap();
            out
        }
        fn f32s(&self) -> Vec<f32> {
            self.read().chunks_exact(4).map(|c| f32::from_le_bytes(c.try_into().unwrap())).collect()
        }
        fn fill(&self, byte: u8) {
            self.device.memset_u8(self.address, byte, self.len, null_mut()).unwrap();
        }
    }

    impl Drop for Buffer {
        fn drop(&mut self) {
            self.device.free(self.address).unwrap();
        }
    }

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

    /// f32 to IEEE half, round to nearest even.
    fn f16_bits(x: f32) -> u16 {
        let b = x.to_bits();
        let sign = ((b >> 16) & 0x8000) as u16;
        let exp = ((b >> 23) & 0xff) as i32;
        let man = b & 0x7f_ffff;
        if exp == 255 {
            return sign | 0x7c00 | if man != 0 { 0x200 } else { 0 };
        }
        let e = exp - 112;
        if e >= 31 {
            return sign | 0x7c00;
        }
        let (r, rem, half) = if e <= 0 {
            if e < -10 {
                return sign;
            }
            let shift = (14 - e) as u32;
            let m = man | 0x80_0000;
            (m >> shift, m & ((1 << shift) - 1), 1 << (shift - 1))
        } else {
            (((e as u32) << 10) | (man >> 13), man & 0x1fff, 0x1000)
        };
        let r = if rem > half || (rem == half && r & 1 == 1) { r + 1 } else { r };
        sign | r as u16
    }

    fn f16_val(h: u16) -> f32 {
        let sign = if h & 0x8000 != 0 { -1.0 } else { 1.0 };
        let (e, m) = ((h >> 10) & 0x1f, (h & 0x3ff) as f32);
        match e {
            0 => sign * m * 2f32.powi(-24),
            31 if m == 0.0 => sign * f32::INFINITY,
            31 => f32::NAN,
            _ => sign * (1.0 + m / 1024.0) * 2f32.powi(e as i32 - 15),
        }
    }

    #[derive(Clone, Copy, Debug)]
    struct Case {
        d: usize,
        n_q: usize,
        kc: usize,
        h: usize,
        hkv: usize,
        q8: bool,
        /// Production strides (Q token-major, K/V heads interleaved per cache row) with
        /// padding, instead of plain head-major tensors.
        strided: bool,
        /// Stream-K scratch passed (MMA only).
        stream_k: bool,
        causal: bool,
        /// A query row whose mask is all `-inf`.
        masked_row: Option<usize>,
    }

    const NEG_INF_F16: u16 = 0xfc00;

    /// One case's device tensors and the exact values the kernels see.
    struct Inputs {
        c: Case,
        scale: f32,
        q_host: Vec<f32>,
        k_ref: Vec<f32>,
        v_ref: Vec<f32>,
        mask_host: Vec<f32>,
        q: Buffer,
        k: Buffer,
        v: Buffer,
        mask: Buffer,
        dst: Buffer,
        tmp: Option<Buffer>,
        q_nb: [usize; 2],
        k_nb: [usize; 2],
        m_nb1: usize,
    }

    /// K or V rows as stored (f16 or Q8_0 blocks of 34 B), padding bytes 0xff (NaN
    /// canaries), plus their dequantised values `[hkv][kc][d]`.
    fn kv_tensor(rng: &mut Rng, c: &Case, nb1: usize, nb2: usize) -> (Vec<u8>, Vec<f32>) {
        let row = if c.q8 { c.d / 32 * 34 } else { c.d * 2 };
        let mut bytes = vec![0xff; (c.kc - 1) * nb1 + (c.hkv - 1) * nb2 + row];
        let mut vals = vec![0f32; c.hkv * c.kc * c.d];
        for g in 0..c.hkv {
            for j in 0..c.kc {
                let off = j * nb1 + g * nb2;
                let out = &mut vals[(g * c.kc + j) * c.d..][..c.d];
                if c.q8 {
                    for b in 0..c.d / 32 {
                        let x: Vec<f32> = (0..32).map(|_| rng.unit()).collect();
                        let amax = x.iter().fold(0f32, |m, v| m.max(v.abs()));
                        let dh = f16_bits(amax / 127.0);
                        let dv = f16_val(dh);
                        let at = off + b * 34;
                        bytes[at..at + 2].copy_from_slice(&dh.to_le_bytes());
                        for (i, &xv) in x.iter().enumerate() {
                            let qi = if dv == 0.0 { 0.0 } else { (xv / dv).round().clamp(-127.0, 127.0) };
                            bytes[at + 2 + i] = qi as i8 as u8;
                            out[b * 32 + i] = f16_val(f16_bits(dv * qi));
                        }
                    }
                } else {
                    for (x, o) in out.iter_mut().enumerate() {
                        let hb = f16_bits(rng.unit());
                        bytes[off + 2 * x..off + 2 * x + 2].copy_from_slice(&hb.to_le_bytes());
                        *o = f16_val(hb);
                    }
                }
            }
        }
        (bytes, vals)
    }

    impl Inputs {
        fn new(f: &Fixture, rng: &mut Rng, c: Case, mma: bool) -> Self {
            let (d, n_q, kc, h, hkv) = (c.d, c.n_q, c.kc, c.h, c.hkv);
            let scale = 3.0 / (d as f32).sqrt();
            // Q: logical [n_q][h][d] f32.
            let q_nb = if c.strided { [(h * d + 8) * 4, d * 4] } else { [d * 4, n_q * d * 4] };
            let q_host: Vec<f32> = (0..n_q * h * d).map(|_| rng.unit()).collect();
            let mut qb = vec![0xff; (n_q - 1) * q_nb[0] + (h - 1) * q_nb[1] + d * 4];
            for t in 0..n_q {
                for hd in 0..h {
                    for x in 0..d {
                        let at = t * q_nb[0] + hd * q_nb[1] + x * 4;
                        qb[at..at + 4].copy_from_slice(&q_host[(t * h + hd) * d + x].to_le_bytes());
                    }
                }
            }
            let row = if c.q8 { d / 32 * 34 } else { d * 2 };
            // Strided: one cache row holds every KV head; else head-major with a cache
            // longer than the view (rows past kc exist but are not attended).
            let k_nb = if c.strided { [hkv * row, row] } else { [row, (kc + 64) * row] };
            let (kb, k_ref) = kv_tensor(rng, &c, k_nb[0], k_nb[1]);
            let (vb, v_ref) = kv_tensor(rng, &c, k_nb[0], k_nb[1]);
            // Mask: logical [n_q][kc]; rows padded to kc + 64 with NaN.
            let m_nb1 = (kc + 64) * 2;
            let mut mask_host = vec![0f32; n_q * kc];
            let mut mb = vec![0xff; (n_q - 1) * m_nb1 + kc * 2];
            for t in 0..n_q {
                for j in 0..kc {
                    let hidden = c.masked_row == Some(t)
                        || (c.causal && j + n_q > kc + t)
                        || (!c.causal && (j * 7 + t) % 23 == 5);
                    let bits = if hidden { NEG_INF_F16 } else { 0 };
                    mask_host[t * kc + j] = f16_val(bits);
                    mb[t * m_nb1 + 2 * j..t * m_nb1 + 2 * j + 2].copy_from_slice(&bits.to_le_bytes());
                }
            }
            // fattn_vec's split partials; fattn_mma takes the test's shared fixup scratch.
            let tmp = (!mma).then(|| f.zeros(fattn_vec_tmp_bytes(n_q as i32, h as i32, kc as i32).max(4)));
            Self {
                c,
                scale,
                q_host,
                k_ref,
                v_ref,
                mask_host,
                q: f.bytes(&qb),
                k: f.bytes(&kb),
                v: f.bytes(&vb),
                mask: f.bytes(&mb),
                dst: f.zeros(n_q * h * d * 4),
                tmp,
                q_nb,
                k_nb,
                m_nb1,
            }
        }

        /// The scratch the case's own op takes: the vec partials, or for `fattn_mma` the
        /// Stream-K `fixup` scratch when the case passes one. Filled with NaN first, so a
        /// partial read before it is written shows.
        fn scratch(&self, mma: bool, fixup: &Buffer) -> *mut f32 {
            let tmp = match (&self.tmp, mma) {
                (Some(tmp), false) => tmp,
                (_, true) if self.c.stream_k => fixup,
                _ => return null_mut(),
            };
            tmp.fill(0xff);
            tmp.ptr().cast()
        }

        /// Launches `fattn_mma` or `fattn_vec` through `llm_ops` (this thread's mode) with
        /// the scratch `tmp`.
        fn run(&self, f: &Fixture, mma: bool, tmp: *mut f32, stream: *mut c_void) -> i32 {
            let c = &self.c;
            let (d, kc, n_q, h, hkv) = (c.d as i32, c.kc as i32, c.n_q as i32, c.h as i32, c.hkv as i32);
            let (d_nb1, d_nb2) = (c.d * 4, c.h * c.d * 4);
            unsafe {
                if mma {
                    llm_ops::fattn_mma(
                        self.q.ptr(), self.k.ptr(), self.v.ptr(), self.mask.ptr(), self.dst.ptr(), d, d, kc, n_q, h, hkv,
                        self.scale, self.q_nb[0], self.q_nb[1], self.k_nb[0], self.k_nb[1], self.k_nb[0], self.k_nb[1],
                        self.m_nb1, d_nb1, d_nb2, f.nsm, f.cc, c.q8 as i32, tmp, stream.cast(),
                    )
                } else {
                    llm_ops::fattn_vec(
                        self.q.ptr(), self.k.ptr(), self.v.ptr(), self.mask.ptr(), self.dst.ptr(), d, d, kc, n_q, h, hkv,
                        self.scale, self.q_nb[0], self.q_nb[1], self.k_nb[0], self.k_nb[1], self.k_nb[0], self.k_nb[1],
                        self.m_nb1, d_nb1, d_nb2, f.nsm, c.q8 as i32, tmp, stream.cast(),
                    )
                }
            }
        }

        /// Output row `[d]` of token `t`, head `hd` in f64 (0 for an all-masked row).
        fn reference_row(&self, t: usize, hd: usize) -> Vec<f64> {
            let c = &self.c;
            let g = hd / (c.h / c.hkv);
            let q = &self.q_host[(t * c.h + hd) * c.d..][..c.d];
            let mut s = vec![f64::NEG_INFINITY; c.kc];
            for (j, sj) in s.iter_mut().enumerate() {
                let m = self.mask_host[t * c.kc + j] as f64;
                if m == f64::NEG_INFINITY {
                    continue;
                }
                let k = &self.k_ref[(g * c.kc + j) * c.d..][..c.d];
                let dot: f64 = q.iter().zip(k).map(|(&a, &b)| a as f64 * b as f64).sum();
                *sj = self.scale as f64 * dot + m;
            }
            let max = s.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
            let mut out = vec![0f64; c.d];
            if max == f64::NEG_INFINITY {
                return out;
            }
            let mut sum = 0.0;
            for (j, &sj) in s.iter().enumerate() {
                let p = (sj - max).exp();
                if p == 0.0 {
                    continue;
                }
                sum += p;
                let v = &self.v_ref[(g * c.kc + j) * c.d..][..c.d];
                for (o, &vv) in out.iter_mut().zip(v) {
                    *o += p * vv as f64;
                }
            }
            out.iter_mut().for_each(|o| *o /= sum);
            out
        }

        /// Tokens and heads checked against the f64 reference: every row of a small case
        /// (up to 2^25 products), else first, middle and last.
        fn reference_rows(&self) -> Vec<(usize, usize)> {
            let c = &self.c;
            let (mut toks, mut heads): (Vec<usize>, Vec<usize>) = if c.n_q * c.h * c.kc * c.d <= 1 << 25 {
                ((0..c.n_q).collect(), (0..c.h).collect())
            } else {
                (vec![0, c.n_q / 2, c.n_q - 1], vec![0, (c.h / 2 + 1).min(c.h - 1), c.h - 1])
            };
            toks.dedup();
            heads.dedup();
            toks.iter().flat_map(|&t| heads.iter().map(move |&hd| (t, hd))).filter(|&(t, _)| Some(t) != c.masked_row).collect()
        }
    }

    /// Max abs error over every row but the all-masked one (NaN counts as infinite).
    fn diff_vs(c: &Case, got: &[f32], want: &[f32]) -> f32 {
        let mut worst = 0f32;
        for t in 0..c.n_q {
            if Some(t) == c.masked_row {
                continue;
            }
            let row = &got[t * c.h * c.d..][..c.h * c.d];
            let w = &want[t * c.h * c.d..][..c.h * c.d];
            for (&a, &b) in row.iter().zip(w) {
                let e = (a - b).abs();
                worst = if e.is_nan() { f32::INFINITY } else { worst.max(e) };
            }
        }
        worst
    }

    /// Runs `c` through the Splash kernels and checks them against the f64 reference
    /// (every row of a small case, else sampled rows), on every row against a second
    /// Splash schedule or kernel (`fattn_mma` with and without the Stream-K scratch,
    /// `fattn_vec` against `fattn_mma`).
    fn check(f: &Fixture, rng: &mut Rng, c: Case, mma: bool, fixup: &Buffer) {
        let inp = Inputs::new(f, rng, c, mma);
        let kind = if mma { "fattn_mma" } else { "fattn_vec" };
        let what = format!("{kind} {c:?}");
        inp.dst.fill(0xff);
        assert_eq!(inp.run(f, mma, inp.scratch(mma, fixup), null_mut()), 0, "{what}: status");
        let got = inp.dst.f32s();
        if let Some(t) = c.masked_row {
            let row = &got[t * c.h * c.d..][..c.h * c.d];
            assert!(row.iter().all(|&v| v == 0.0), "{what}: all-masked row {t} is not 0");
        }
        // Every bound in this function is about 2.5 times the worst error measured on
        // an sm_120 GPU. Against f64: 4.0e-8 (vec, f16 K/V), 5.8e-5 (vec, Q8_0) and
        // 4.1e-4 at a mean of 3.8e-5 (the f16 tensor-core tiles).
        let (tol_max, tol_mean) = match (mma, c.q8) {
            (false, false) => (1e-7, 1e-7),
            (false, true) => (1.5e-4, 1.5e-4),
            (true, _) => (1e-3, 1e-4),
        };
        let (mut worst, mut total, mut n) = (0f64, 0f64, 0usize);
        for (t, hd) in inp.reference_rows() {
            let want = inp.reference_row(t, hd);
            let row = &got[(t * c.h + hd) * c.d..][..c.d];
            for (x, (&g, &w)) in row.iter().zip(&want).enumerate() {
                let e = (g as f64 - w).abs();
                assert!(e.is_finite(), "{what}: token {t} head {hd} [{x}] = {g}");
                worst = worst.max(e);
                total += e;
                n += 1;
            }
        }
        let mean = total / n.max(1) as f64;
        assert!(worst <= tol_max && mean <= tol_mean, "{what}: vs f64 max {worst:.2e} mean {mean:.2e}");
        if mma && c.stream_k {
            // The same case without scratch: one block per output tile and no fixup.
            inp.dst.fill(0xff);
            assert_eq!(inp.run(f, true, null_mut(), null_mut()), 0, "{what}: status without scratch");
            let e = diff_vs(&c, &got, &inp.dst.f32s());
            assert!(e <= 1.2e-3, "{what}: Stream-K vs whole tiles max {e:.2e}");
        }
        if !mma && (c.h / c.hkv) % 2 == 0 {
            // fattn_mma serves a single query token too (even GQA ratios): a second
            // kernel on every row, with its Stream-K split.
            fixup.fill(0xff);
            inp.dst.fill(0xff);
            assert_eq!(inp.run(f, true, fixup.ptr().cast(), null_mut()), 0, "{what}: fattn_mma status");
            let e = diff_vs(&c, &got, &inp.dst.f32s());
            assert!(e <= 3e-4, "{what}: fattn_vec vs fattn_mma max {e:.2e}");
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn case(d: usize, n_q: usize, kc: usize, h: usize, hkv: usize, q8: bool, strided: bool, stream_k: bool) -> Case {
        let causal = n_q > 1 && kc >= n_q;
        let masked_row = (n_q >= 7).then_some(3);
        Case { d, n_q, kc, h, hkv, q8, strided, stream_k, causal, masked_row }
    }

    #[cfg(makepad_ai_cuda_kernels)]
    fn check_cold_vec_capture(f: &Fixture, rng: &mut Rng) {
        // Before any module is loaded, a launch inside a graph capture answers 900
        // (cudaErrorStreamCaptureUnsupported) instead of compiling. Capture needs the
        // CUDA runtime entry points.
        static CHECK: std::sync::Once = std::sync::Once::new();
        let c = case(128, 1, 256, 8, 8, false, false, false);
        let inp = Inputs::new(f, rng, c, false);
        CHECK.call_once(|| {
            let stream = cuda::create_non_blocking_stream().unwrap();
            let tmp = inp.tmp.as_ref().unwrap().ptr().cast();
            cuda::begin_stream_capture(stream, cuda::CUDA_STREAM_CAPTURE_MODE_THREAD_LOCAL).unwrap();
            let status = inp.run(f, false, tmp, stream);
            drop(cuda::end_stream_capture(stream).unwrap());
            assert_eq!(status, 900, "fattn_vec with no module under capture");
            cuda::destroy_stream(stream).unwrap();
        });
    }

    #[test]
    fn fp8_fa2_strided_prefill() {
        use makepad_ai_cuda::splash_diff_mma::fp8_fa2_enabled;
        use makepad_ai_cuda::splash_llm_fattn::try_fattn_fp8;
        use makepad_ai_loader::quant::f8_e4m3_to_f32;
        let f = Fixture::new();
        let native = fp8_fa2_enabled() && f.device.arch.supports_fp8_mma();
        let mut rng = Rng(0x84a2);
        for (d, nq, kc, wide) in [(64, 81, 115, false), (128, 137, 97, true)] {
            let (h, hkv) = (4, 2);
            let c = case(d, nq, kc, h, hkv, false, true, false);
            let mut inp = Inputs::new(&f, &mut rng, c, false);
            let pitch = hkv * (d + 4);
            let pack = |values: &mut [f32], stride: usize| {
                let mut bytes = vec![0xff; kc * stride];
                for j in 0..kc {
                    for g in 0..hkv {
                        let head = &mut values[(g * kc + j) * d..][..d];
                        let encoded = super::fp8_head(head);
                        let off = j * stride + g * (d + 4);
                        bytes[off..off + d + 4].copy_from_slice(&encoded);
                        let scale = f32::from_le_bytes(encoded[..4].try_into().unwrap());
                        for (x, &code) in head.iter_mut().zip(&encoded[4..]) {
                            *x = scale * f8_e4m3_to_f32(code);
                        }
                    }
                }
                f.bytes(&bytes)
            };
            let k = pack(&mut inp.k_ref, pitch + 4);
            let v = pack(&mut inp.v_ref, pitch + 12);
            let mask = f.bytes(&inp.mask_host.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<_>>());
            inp.dst.fill(0xff);
            // SAFETY: the two independently padded planes each contain kc
            // complete rows. Prefill writes the contiguous output directly.
            let run = |stream| unsafe {
                try_fattn_fp8(inp.q.ptr(), k.ptr(), v.ptr(), if wide { mask.ptr() } else { inp.mask.ptr() },
                    inp.dst.ptr(), d, d, kc, nq, h, hkv, inp.scale, inp.q_nb[0], inp.q_nb[1],
                    pitch + 4, pitch + 12, if wide { kc * 4 } else { inp.m_nb1 }, wide, null_mut(), 0, stream)
            };
            assert_eq!(run(null_mut()), 0);
            let got = inp.dst.f32s();
            let (mut peak, mut error, mut energy) = (0.0f64, 0.0, 0.0);
            for (row, result) in got.chunks_exact(d).enumerate() {
                let want = inp.reference_row(row / h, row % h);
                if inp.c.masked_row == Some(row / h) {
                    assert!(result.iter().all(|&x| x == 0.0));
                }
                for (&x, y) in result.iter().zip(want) {
                    let delta = f64::from(x) - y;
                    peak = peak.max(delta.abs());
                    error += delta * delta;
                    energy += y * y;
                }
            }
            let rel = (error / energy).sqrt();
            eprintln!("FP8 prefill native={native} D={d} Q={nq} K={kc} max_abs={peak:.7} rel_l2={rel:.7}");
            if native {
                // Rounding Q and P is observable on these non-grid values.
                assert!(peak > 1e-4 && peak < 0.1 && rel < 0.1);
            } else {
                assert!(peak < 2e-5 && rel < 2e-5);
            }
            #[cfg(makepad_ai_cuda_kernels)]
            {
                let stream = cuda::create_non_blocking_stream().unwrap();
                cuda::begin_stream_capture(stream, cuda::CUDA_STREAM_CAPTURE_MODE_THREAD_LOCAL).unwrap();
                assert_eq!(run(stream), 0);
                let exec = cuda::end_stream_capture(stream).unwrap().instantiate().unwrap();
                inp.dst.fill(0xff);
                f.device.sync_stream(null_mut()).unwrap();
                exec.launch(stream).unwrap();
                cuda::synchronize_stream(stream).unwrap();
                assert_eq!(got, inp.dst.f32s());
                drop(exec);
                cuda::destroy_stream(stream).unwrap();
            }
        }
    }

    #[test]
    fn scaled_fp8_scatter_attention_and_replay() {
        use makepad_ai_cuda::splash_llm::decode::set_rows_fp8;
        use makepad_ai_cuda::splash_llm_fattn::try_fattn_fp8;
        use makepad_ai_loader::quant::f8_e4m3_to_f32;
        let f = Fixture::new();
        let mut rng = Rng(0x84e3);
        let bench = std::env::var_os("MAKEPAD_BENCH_FP8_KV").is_some();
        let mut cases = vec![
            (64, 1, 1, 2, 2), (128, 23, 37, 6, 2), (256, 7, 513, 8, 1),
            (128, 1, 1024, 8, 2), (256, 1, 8193, 6, 1),
            (96, 7, 29, 4, 1), (576, 3, 31, 4, 1),
        ];
        if bench {
            #[cfg(makepad_ai_cuda_kernels)]
            check_cold_vec_capture(&f, &mut Rng(0x5d1));
            cases.push((128, 1, 8192, 32, 8));
        }
        for (d, nq, kc, h, hkv) in cases {
            let c = case(d, nq, kc, h, hkv, false, true, false);
            let mut inp = Inputs::new(&f, &mut rng, c, false);
            let measure = bench && nq == 1 && kc % 256 == 0;
            let base = if measure { 0 } else { 3 };
            let pitch = hkv * (d + 4);
            let src_stride = hkv * d + 8;
            let rows: Vec<_> = (0..kc).rev().flat_map(|i| ((i + base) as i32).to_le_bytes()).collect();
            let indices = f.bytes(&rows);
            if kc == 1 {
                inp.k_ref[..d].fill(0.0);
                inp.k_ref[d] = -1152.0;
                inp.v_ref[0] = 1792.0;
                inp.v_ref[d] = -896.0;
                inp.v_ref[d + 1..d + 4].copy_from_slice(&[2.125, -2.375, 1.0 / 256.0]);
            }
            let original: Vec<_> = (0..nq).flat_map(|t| (0..h).map(move |hd| (t, hd)))
                .map(|(t, hd)| inp.reference_row(t, hd)).collect();
            let pack = |values: &mut [f32]| {
                let mut src = Vec::with_capacity(kc * src_stride * 4);
                let mut expected = vec![0; (base + kc) * pitch];
                for j in (0..kc).rev() {
                    for g in 0..hkv {
                        let head = &mut values[(g * kc + j) * d..][..d];
                        src.extend(head.iter().flat_map(|x| x.to_le_bytes()));
                        let encoded = super::fp8_head(head);
                        let off = (base + j) * pitch + g * (d + 4);
                        expected[off..off + d + 4].copy_from_slice(&encoded);
                        let scale = f32::from_le_bytes(encoded[..4].try_into().unwrap());
                        for (x, &b) in head.iter_mut().zip(&encoded[4..]) {
                            *x = scale * f8_e4m3_to_f32(b);
                        }
                    }
                    src.extend_from_slice(&[0xff; 32]);
                }
                (f.bytes(&src), f.zeros(expected.len()), expected)
            };
            let (ks, k, kb) = pack(&mut inp.k_ref);
            let (vs, v, vb) = pack(&mut inp.v_ref);
            let mask32 = f.bytes(&inp.mask_host.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<_>>());
            let tmp = inp.tmp.as_ref().unwrap();
            let write = |stream| {
                for (src, dst) in [(&ks, &k), (&vs, &v)] {
                    // SAFETY: indices permute the allocated interval base..base+kc.
                    assert_eq!(unsafe {
                        set_rows_fp8(src.ptr(), indices.ptr().cast(), dst.ptr(), d, hkv, kc, src_stride * 4, stream)
                    }, 0);
                }
            };
            let read = |stream| {
                let wide = nq >= 20;
                // SAFETY: both prefix offsets leave exactly kc complete rows.
                unsafe {
                    try_fattn_fp8(
                        inp.q.ptr(), k.ptr().byte_add(base * pitch), v.ptr().byte_add(base * pitch),
                        if wide { mask32.ptr() } else { inp.mask.ptr() }, inp.dst.ptr(),
                        d, d, kc, nq, h, hkv, inp.scale, inp.q_nb[0], inp.q_nb[1], pitch, pitch,
                        if wide { kc * 4 } else { inp.m_nb1 }, wide, tmp.ptr().cast(), tmp.len, stream,
                    )
                }
            };
            write(null_mut());
            assert_eq!(read(null_mut()), 0);
            let got = inp.dst.f32s();
            for (cache, expected) in [(&k, &kb), (&v, &vb)] {
                let actual = cache.read();
                let mismatch = actual.iter().zip(expected).position(|(a, b)| a != b);
                assert_eq!(mismatch, None, "{c:?} encoded byte");
            }
            for (row, result) in got.chunks_exact(d).enumerate() {
                let want = inp.reference_row(row / h, row % h);
                let mut error = 0.0;
                let mut energy = 0.0;
                for ((&x, &y), &z) in result.iter().zip(&want).zip(&original[row]) {
                    assert!((x as f64 - y).abs() <= 2e-5 * (1.0 + y.abs()), "{c:?} {row}: {x} vs {y}");
                    error += (x as f64 - z).powi(2);
                    energy += z * z;
                }
                assert!(error <= 0.01 * energy + 1e-10, "{c:?} row {row} relative L2 {}", (error / energy).sqrt());
            }
            #[cfg(makepad_ai_cuda_kernels)]
            {
                let stream = cuda::create_non_blocking_stream().unwrap();
                cuda::begin_stream_capture(stream, cuda::CUDA_STREAM_CAPTURE_MODE_THREAD_LOCAL).unwrap();
                write(stream);
                assert_eq!(read(stream), 0);
                let exec = cuda::end_stream_capture(stream).unwrap().instantiate().unwrap();
                for _ in 0..2 {
                    k.fill(0);
                    v.fill(0);
                    inp.dst.fill(0xff);
                    f.device.sync_stream(null_mut()).unwrap();
                    exec.launch(stream).unwrap();
                    cuda::synchronize_stream(stream).unwrap();
                    assert_eq!(got, inp.dst.f32s());
                }
                drop(exec);
                cuda::destroy_stream(stream).unwrap();
            }
            if measure {
                let time = |launch: &dyn Fn() -> i32| {
                    let start = f.device.create_event().unwrap();
                    let end = f.device.create_event().unwrap();
                    for _ in 0..10 { assert_eq!(launch(), 0); }
                    let mut samples = [0.0f32; 7];
                    for sample in &mut samples {
                        f.device.record_event(&start, null_mut()).unwrap();
                        for _ in 0..100 { assert_eq!(launch(), 0); }
                        f.device.record_event(&end, null_mut()).unwrap();
                        *sample = f.device.elapsed_ms(&start, &end).unwrap() * 10.0;
                    }
                    samples.sort_by(f32::total_cmp);
                    samples[3]
                };
                let f16 = time(&|| inp.run(&f, false, tmp.ptr().cast(), null_mut()));
                let fp8 = time(&|| read(null_mut()));
                eprintln!("KV decode sm_{} D={d} H={h}/{hkv} keys={kc} F16={} B/token {f16:.3} us FP8={} B/token {fp8:.3} us",
                    f.cc / 10, (inp.k.len + inp.v.len) / kc, (k.len + v.len) / kc);
            }
        }
    }

    #[test]
    fn gpu_parity_and_graph_capture() {
        let f = Fixture::new();
        let mut rng = Rng(0x5d1);
        let fixup = f.zeros(fattn_mma_fixup_bytes(f.nsm));

        #[cfg(makepad_ai_cuda_kernels)]
        check_cold_vec_capture(&f, &mut rng);

        // fattn_vec: D x KV type, each against all four head splits and all four
        // context lengths (a Latin square), so parallel_blocks 1 and > 1 both run.
        let heads = [(8, 8), (16, 4), (24, 4), (32, 8)];
        let kcs = [256, 1024, 4096, 8192];
        let mut i = 0;
        for d in [128, 256] {
            for q8 in [false, true] {
                for (j, &(h, hkv)) in heads.iter().enumerate() {
                    let kc = kcs[(i + j) % 4];
                    check(&f, &mut rng, case(d, 1, kc, h, hkv, q8, j % 2 == 1, false), false, &fixup);
                }
                i += 1;
            }
        }
        // A long context with few heads splits into more than 64 parts per head: the
        // combine's direct loop (64 or fewer take the shared-memory weights above).
        check(&f, &mut rng, case(128, 1, 16384, 8, 8, false, true, false), false, &fixup);

        // fattn_mma: every D x (ncols1, ncols2) x KV type; n_q tails, causal and
        // all-masked rows, production strides; Stream-K (and its fixup) at every n_q in
        // {1, 7, 16, 32, 65, 512}, and without scratch at n_q 32 and 65.
        // (h, hkv): (8, 1) -> (8, 8); (8, 2) -> (16, 4); (12, 2) -> (32, 2).
        for c in [
            case(128, 7, 256, 8, 1, false, false, true),
            case(128, 65, 2048, 8, 1, true, true, false),
            case(128, 512, 512, 8, 2, false, true, true),
            case(128, 16, 8192, 8, 2, true, false, true),
            case(128, 1, 8192, 12, 2, false, true, true),
            case(128, 32, 256, 12, 2, true, false, false),
            case(256, 65, 512, 8, 1, false, true, true),
            case(256, 1, 8192, 8, 1, true, false, true),
            case(256, 32, 2048, 8, 2, false, false, true),
            case(256, 7, 512, 8, 2, true, true, true),
            case(256, 16, 256, 12, 2, false, false, true),
            case(256, 512, 2048, 12, 2, true, true, true),
        ] {
            check(&f, &mut rng, c, true, &fixup);
        }

        // After a preload, both ops capture into a CUDA graph and its replay matches
        // the eager run bit for bit (Stream-K fixup and the vec combine included).
        #[cfg(makepad_ai_cuda_kernels)]
        {
            preload_llm_fattn_kernels(0).unwrap();
            let stream = cuda::create_non_blocking_stream().unwrap();
            let m = Inputs::new(&f, &mut rng, case(256, 33, 2048, 8, 1, true, true, true), true);
            let v = Inputs::new(&f, &mut rng, case(128, 1, 4096, 32, 8, false, true, false), false);
            let (m_tmp, v_tmp) = (m.scratch(true, &fixup), v.scratch(false, &fixup));
            let step = || [m.run(&f, true, m_tmp, stream), v.run(&f, false, v_tmp, stream)];
            assert_eq!(step(), [0, 0], "eager");
            cuda::synchronize_stream(stream).unwrap();
            let eager = [m.dst.read(), v.dst.read()];
            cuda::begin_stream_capture(stream, cuda::CUDA_STREAM_CAPTURE_MODE_THREAD_LOCAL).unwrap();
            let statuses = step();
            let graph = cuda::end_stream_capture(stream).unwrap();
            assert_eq!(statuses, [0, 0], "fattn under CUDA Graph capture");
            let exec = graph.instantiate().unwrap();
            m.dst.fill(0xff);
            v.dst.fill(0xff);
            exec.launch(stream).unwrap();
            cuda::synchronize_stream(stream).unwrap();
            assert!(eager == [m.dst.read(), v.dst.read()], "graph replay matches the eager run");
            drop(exec);
            cuda::destroy_stream(stream).unwrap();
        }
    }
}
