use makepad_ai_cuda::ptx_library::Library;
use makepad_ai_cuda::splash_affine::{affine_kernel_variants, AFFINE_SPLASH_SOURCES};
use makepad_ai_cuda::splash_aux::{aux_kernel_variants, AUX_SPLASH_SOURCES};
use makepad_script::shader_ir_compute::PtxArch;

/// Every variant compiles for Ada and Blackwell without local memory and
/// within the 48 KiB of static shared memory, with the instruction shapes
/// the port relies on.
#[test]
fn emit_all_5c_kernels_clean_ptx_sm89_and_sm120() {
    let mut failures = Vec::new();
    for (sources, variants) in [
        (AFFINE_SPLASH_SOURCES, affine_kernel_variants()),
        (AUX_SPLASH_SOURCES, aux_kernel_variants()),
    ] {
        let mut library = Library::new(sources).unwrap();
        let names = library.names();
        for arch in [PtxArch::Sm89, PtxArch::Sm120] {
            for &(name, constants) in &variants {
                if !names.iter().any(|n| n == name) {
                    failures.push(format!("no kernel {name}"));
                    continue;
                }
                match library.compile_constants(name, arch, constants) {
                    Ok(kernel) => {
                        let ptx = kernel.code.as_text().unwrap();
                        let mut fail = |what: &str| failures.push(format!("{name} {constants:?} {arch:?}: {what}"));
                        if ptx.contains(".local ") {
                            fail("local memory");
                        }
                        if kernel.layout.shared_bytes > 49_152 || kernel.layout.dynamic_shared_bytes != 0 {
                            fail(&format!("shared {}", kernel.layout.shared_bytes));
                        }
                        let has = |op: &str| ptx.contains(op);
                        let wg32 = constants.iter().any(|&(k, v)| k == "workgroup_size" && v == 32);
                        if name == "affine_q8_1_qmv" && !has("dp4a.s32.s32") {
                            fail("no dp4a.s32.s32");
                        }
                        if (name == "affine_get_row" || name == "sample_merge") && (has("div.") || has("rem.")) {
                            fail("integer division");
                        }
                        if name.starts_with("affine_") && wg32 && has("bar.sync") {
                            fail("bar.sync in a one-warp CTA");
                        }
                        if name == "sample_finish" && !(has("mul.hi.u32") && has("mul.rn.f32") && has("div.rn.f32")) {
                            fail("sample_finish lacks mul.hi.u32 / mul.rn.f32 / div.rn.f32");
                        }
                        if name.starts_with("roformer_attn_f32") && !(has(".minnctapersm 2") && has("fma.rn.f32")) {
                            fail("roformer attention lacks .minnctapersm 2 / fma.rn.f32");
                        }
                        if (name == "seq_scaled_sub_bf16" || name.starts_with("mkwe_") || name.starts_with("mkko_"))
                            && !(has("add.rn.f32") || has("mul.rn.f32"))
                        {
                            fail("no rounded add/mul");
                        }
                        let no_wide_div = ["seq_add_row_position", "seq_conv1d_im2col_f16", "rife_warp", "rife_res_conv",
                            "rife_merge_rgb8", "rife_merge_rgb8_vec4", "pixal_rope"];
                        if no_wide_div.contains(&name) && (has("div.u64") || has("rem.u64") || has("div.s64") || has("rem.s64")) {
                            fail("64-bit division");
                        }
                    }
                    Err(error) => failures.push(format!("{name} {constants:?} {arch:?}: {error}")),
                }
            }
        }
    }
    assert!(failures.is_empty(), "{} failures:\n{}", failures.len(), failures.join("\n"));
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
mod gpu {
    #![allow(clippy::too_many_arguments)]
    use makepad_ai_cuda::ptx_driver::PtxDevice;
    use makepad_ai_cuda::{cudaStream_t, GpuSamplingParams};
    use makepad_ai_loader::quant::{f16_to_f32, f32_to_f16_rn};
    use std::ffi::c_void;
    use std::ptr::{null, null_mut};
    use std::sync::Arc;

    /// The Splash entry points.
    mod splash {
        pub use makepad_ai_cuda::splash_affine::*;
        pub use makepad_ai_cuda::splash_aux::*;
    }

    // -----------------------------------------------------------------
    // Device buffers and data.

    fn device() -> Arc<PtxDevice> {
        let device = PtxDevice::primary(0).expect("CUDA device");
        device.make_current().unwrap();
        device
    }

    struct Buf {
        device: Arc<PtxDevice>,
        at: u64,
        bytes: usize,
    }

    fn raw<T: Copy>(values: &[T]) -> Vec<u8> {
        let bytes = std::mem::size_of_val(values);
        unsafe { std::slice::from_raw_parts(values.as_ptr().cast::<u8>(), bytes) }.to_vec()
    }

    impl Buf {
        /// `bytes` of 0xAB, a pattern no output of these tests produces.
        fn new(device: &Arc<PtxDevice>, bytes: usize) -> Self {
            let at = device.alloc(bytes.max(16)).unwrap();
            device.memset_u8(at, 0xAB, bytes.max(16), null_mut()).unwrap();
            Self { device: device.clone(), at, bytes }
        }
        fn of<T: Copy>(device: &Arc<PtxDevice>, values: &[T]) -> Self {
            let b = Self::new(device, std::mem::size_of_val(values));
            b.write(values);
            b
        }
        /// `values` placed `offset` bytes into a fresh buffer.
        fn at_offset<T: Copy>(device: &Arc<PtxDevice>, values: &[T], offset: usize) -> Self {
            let mut bytes = vec![0u8; offset];
            bytes.extend(raw(values));
            Self::of(device, &bytes)
        }
        fn write<T: Copy>(&self, values: &[T]) {
            self.device.upload(self.at, &raw(values), null_mut()).unwrap();
        }
        fn p<T>(&self) -> *mut T {
            self.at as usize as *mut T
        }
        fn off<T>(&self, bytes: usize) -> *mut T {
            (self.at as usize + bytes) as *mut T
        }
        fn bytes(&self) -> Vec<u8> {
            self.device.sync_stream(null_mut()).unwrap();
            let mut out = vec![0; self.bytes];
            self.device.download(&mut out, self.at, null_mut()).unwrap();
            out
        }
        fn f32s(&self) -> Vec<f32> {
            self.bytes().chunks_exact(4).map(|b| f32::from_le_bytes(b.try_into().unwrap())).collect()
        }
        fn u32s(&self) -> Vec<u32> {
            self.bytes().chunks_exact(4).map(|b| u32::from_le_bytes(b.try_into().unwrap())).collect()
        }
        fn u16s(&self) -> Vec<u16> {
            self.bytes().chunks_exact(2).map(|b| u16::from_le_bytes(b.try_into().unwrap())).collect()
        }
        /// bf16 words widened to f32.
        fn bf16s(&self) -> Vec<f32> {
            self.u16s().into_iter().map(bf).collect()
        }
    }

    impl Drop for Buf {
        fn drop(&mut self) {
            let _ = self.device.free(self.at);
        }
    }

    struct Rng(u64);

    impl Rng {
        fn u32(&mut self) -> u32 {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (self.0 >> 33) as u32
        }
        /// Uniform in [-1, 1).
        fn f(&mut self) -> f32 {
            (self.u32() >> 8) as f32 / 8388608.0 - 1.0
        }
        fn fs(&mut self, n: usize, scale: f32) -> Vec<f32> {
            (0..n).map(|_| self.f() * scale).collect()
        }
    }

    fn bf(h: u16) -> f32 {
        f32::from_bits((h as u32) << 16)
    }
    fn bf16_trunc(v: f32) -> u16 {
        (v.to_bits() >> 16) as u16
    }
    fn bf16_rn(v: f32) -> u16 {
        if v.is_nan() {
            return 0x7fc0;
        }
        let b = v.to_bits();
        (b.wrapping_add(0x7fff + ((b >> 16) & 1)) >> 16) as u16
    }
    fn round_bf16(v: f32) -> f32 {
        if v.to_bits() & 0x7f80_0000 == 0x7f80_0000 { v } else { bf(bf16_rn(v)) }
    }

    // -----------------------------------------------------------------
    // Checks.

    /// `got` within `tol * max(1, mag)` of `want`, NaN for NaN, equal at
    /// infinities.
    fn near(case: &str, got: &[f32], want: &[f64], mag: &[f64], tol: f64) {
        assert_eq!(got.len(), want.len(), "{case}: length");
        for (i, (&g, &w)) in got.iter().zip(want).enumerate() {
            let ok = if w.is_nan() {
                g.is_nan()
            } else if w.is_infinite() {
                g as f64 == w
            } else {
                ((g as f64) - w).abs() <= tol * mag[i].max(1.0)
            };
            assert!(ok, "{case} [{i}]: got {g:e} ({:#010x}), expected {w:e}, tolerance {tol:e} x {:e}",
                g.to_bits(), mag[i].max(1.0));
        }
    }

    fn abs_of(want: &[f64]) -> Vec<f64> {
        want.iter().map(|w| w.abs()).collect()
    }

    /// Bit-identical (NaN matches NaN) when `tol` is 0.
    fn same(case: &str, got: &[f32], want: &[f32], tol: f32) {
        assert_eq!(got.len(), want.len(), "{case}: length");
        for (i, (&g, &w)) in got.iter().zip(want).enumerate() {
            let ok = if g.is_nan() || w.is_nan() {
                g.is_nan() && w.is_nan()
            } else if tol == 0.0 {
                g.to_bits() == w.to_bits() || (g == 0.0 && w == 0.0)
            } else {
                (g - w).abs() <= tol * w.abs().max(1.0)
            };
            assert!(ok, "{case} [{i}]: got {g:e} ({:#010x}), expected {w:e} ({:#010x})", g.to_bits(), w.to_bits());
        }
    }

    /// Runs the Splash kernel and checks it against the CPU reference.
    fn verify(case: &str, run: &dyn Fn() -> Vec<f32>, want: &[f64], mag: &[f64], tol: f64) {
        near(&format!("{case}: Splash vs CPU"), &run(), want, mag, tol);
    }

    /// The Splash launcher's return code is `expected`.
    fn code(case: &str, run: &dyn Fn() -> i32, expected: i32) {
        assert_eq!(run(), expected, "{case}: return code");
    }

    fn s() -> cudaStream_t {
        null_mut()
    }

    // -----------------------------------------------------------------
    // Affine.

    struct Affine {
        bits: u32,
        n_in: u32,
        qpr: u32,
        wwpr: u32,
        out_rows: u32,
        planes: u32,
        input: Vec<u16>,
        weights: Vec<u32>,
        scales: Vec<u16>,
        biases: Vec<u16>,
    }

    impl Affine {
        fn new(bits: u32, n_in: u32, pad: u32, input_rows: u32, seed: u64) -> Self {
            let mut r = Rng(seed);
            let qpr = n_in.div_ceil(64);
            let gw = 2 * bits;
            let wwpr = qpr * gw + pad;
            let out_rows = 37;
            let planes = 3;
            let rows = (planes * out_rows) as usize;
            Self {
                bits, n_in, qpr, wwpr, out_rows, planes,
                input: (0..input_rows * n_in).map(|_| bf16_trunc(r.f() * 2.0)).collect(),
                weights: (0..rows * wwpr as usize).map(|_| r.u32()).collect(),
                scales: (0..rows * qpr as usize).map(|_| bf16_trunc(r.f() * 0.05)).collect(),
                biases: (0..rows * qpr as usize).map(|_| bf16_trunc(r.f() * 0.1)).collect(),
            }
        }
        fn wwpp(&self) -> u32 {
            self.out_rows * self.wwpr
        }
        fn qwpp(&self) -> u32 {
            self.out_rows * self.qpr
        }
        /// (value, magnitude) of one output row against one input row;
        /// `round` truncates each group's two products to bf16 first.
        fn reference(&self, x: &[u16], plane: u32, row: u32, round: bool) -> (f64, f64) {
            let per = 32 / self.bits;
            let mask = (1u32 << self.bits) - 1;
            let w = &self.weights[((plane * self.out_rows + row) * self.wwpr) as usize..];
            let q = ((plane * self.out_rows + row) * self.qpr) as usize;
            let (mut total, mut mag) = (0.0f64, 0.0f64);
            for g in 0..self.qpr {
                let (mut sx, mut sxq, mut ax, mut axq) = (0.0f64, 0.0f64, 0.0f64, 0.0f64);
                for i in 0..64 {
                    let e = g * 64 + i;
                    if e >= self.n_in {
                        break;
                    }
                    let word = w[(g * 2 * self.bits + i / per) as usize];
                    let qv = ((word >> ((i % per) * self.bits)) & mask) as f64;
                    let xv = bf(x[e as usize]) as f64;
                    sx += xv;
                    sxq += xv * qv;
                    ax += xv.abs();
                    axq += (xv * qv).abs();
                }
                let scale = bf(self.scales[q + g as usize]) as f64;
                let bias = bf(self.biases[q + g as usize]) as f64;
                if round {
                    let a = bf(bf16_trunc(scale as f32 * sxq as f32)) as f64;
                    let b = bf(bf16_trunc(bias as f32 * sx as f32)) as f64;
                    total += a + b;
                } else {
                    total += scale * sxq + bias * sx;
                }
                mag += scale.abs() * axq + bias.abs() * ax;
            }
            (total, mag)
        }
        fn row_input(&self, r: u32) -> &[u16] {
            &self.input[(r * self.n_in) as usize..((r + 1) * self.n_in) as usize]
        }
    }

    #[test]
    fn parity_affine_all_13_ops_4bit_and_8bit() {
        let device = device();
        for bits in [4u32, 8] {
            for (n_in, pad) in [(131u32, 0u32), (1024, 0), (2048, 1), (3072, 0), (6144, 0)] {
                let d = Affine::new(bits, n_in, pad, 11, (bits * 7919 + n_in) as u64);
                let case = format!("bits {bits} n_in {n_in} pad {pad}");
                let (w, sc, bi) = (Buf::of(&device, &d.weights), Buf::of(&device, &d.scales), Buf::of(&device, &d.biases));
                let (wp, sp, bp) = (w.p::<u32>(), sc.p::<u16>(), bi.p::<u16>());
                let out_rows = d.out_rows;
                for in_off in [0usize, 2] {
                    let x = Buf::at_offset(&device, &d.input, in_off);
                    let xp = x.off::<u16>(in_off);
                    let case = format!("{case} input +{in_off} B");
                    // Single-row GEMV, modes 0-2.
                    let rows: Vec<_> = (0..out_rows).map(|r| d.reference(d.row_input(0), 0, r, false)).collect();
                    let rounded: Vec<_> = (0..out_rows).map(|r| d.reference(d.row_input(0), 0, r, true)).collect();
                    let (want, mag): (Vec<_>, Vec<_>) = rows.iter().copied().unzip();
                    let (want_r, mag_r): (Vec<_>, Vec<_>) = rounded.iter().copied().unzip();
                    verify(&format!("qmv_f32_precise {case}"), &|| {
                        let o = Buf::new(&device, out_rows as usize * 4);
                        assert_eq!(unsafe { splash::affine_qmv_f32_precise(xp, wp, sp, bp, o.p(), n_in, d.wwpr, d.qpr, out_rows, bits, s()) }, 0);
                        o.f32s()
                    }, &want, &mag, 1e-5);
                    verify(&format!("qmv_f32 {case}"), &|| {
                        let o = Buf::new(&device, out_rows as usize * 4);
                        assert_eq!(unsafe { splash::affine_qmv_f32(xp, wp, sp, bp, o.p(), n_in, d.wwpr, d.qpr, out_rows, bits, s()) }, 0);
                        o.f32s()
                    }, &want_r, &mag_r, 8e-3);
                    verify(&format!("qmv_bf16 {case}"), &|| {
                        let o = Buf::new(&device, out_rows as usize * 2);
                        assert_eq!(unsafe { splash::affine_qmv_bf16(xp, wp, sp, bp, o.p(), n_in, d.wwpr, d.qpr, out_rows, bits, s()) }, 0);
                        o.bf16s()
                    }, &want_r, &mag_r, 1.6e-2);
                    // Up to eleven input rows.
                    for input_rows in [1u32, 5, 11] {
                        let mut want = Vec::new();
                        let mut mag = Vec::new();
                        for b in 0..input_rows {
                            for r in 0..out_rows {
                                let (v, m) = d.reference(d.row_input(b), 0, r, false);
                                want.push(v);
                                mag.push(m);
                            }
                        }
                        verify(&format!("qmv_f32_rows_precise {case} rows {input_rows}"), &|| {
                            let o = Buf::new(&device, (input_rows * out_rows) as usize * 4);
                            assert_eq!(unsafe { splash::affine_qmv_f32_rows_precise(xp, wp, sp, bp, o.p(), n_in, d.wwpr, d.qpr, out_rows, input_rows, bits, s()) }, 0);
                            o.f32s()
                        }, &want, &mag, 1e-5);
                    }
                    // One plane picked on device; index 9 is out of range.
                    let planes = Buf::of(&device, &[2u32, 0, 9, 1]);
                    for slot in [0u32, 1, 2] {
                        let plane = [2u32, 0, 9][slot as usize];
                        let (want, mag): (Vec<_>, Vec<_>) = (0..out_rows)
                            .map(|r| if plane < d.planes { d.reference(d.row_input(0), plane, r, false) } else { (0.0, 0.0) })
                            .unzip();
                        verify(&format!("select_plane {case} slot {slot}"), &|| {
                            let o = Buf::new(&device, out_rows as usize * 4);
                            assert_eq!(unsafe { splash::affine_qmv_f32_select_plane_precise(xp, wp, sp, bp, planes.p(), slot, o.p(),
                                n_in, d.wwpr, d.qpr, out_rows, d.wwpp(), d.qwpp(), d.planes, bits, s()) }, 0);
                            o.f32s()
                        }, &want, &mag, 1e-5);
                    }
                    // Per input row plane tables, stride 3.
                    let table = [1u32, 0, 2, 2, 9, 0, 0, 1, 1, 9, 2, 0, 1, 1, 2];
                    let tbuf = Buf::of(&device, &table);
                    for slot in [0u32, 1] {
                        let input_rows = 5;
                        let mut want = Vec::new();
                        let mut mag = Vec::new();
                        for b in 0..input_rows {
                            let plane = table[(b * 3 + slot) as usize];
                            for r in 0..out_rows {
                                let (v, m) = if plane < d.planes { d.reference(d.row_input(b), plane, r, false) } else { (0.0, 0.0) };
                                want.push(v);
                                mag.push(m);
                            }
                        }
                        verify(&format!("select_plane_rows {case} slot {slot}"), &|| {
                            let o = Buf::new(&device, (input_rows * out_rows) as usize * 4);
                            assert_eq!(unsafe { splash::affine_qmv_f32_select_plane_rows_precise(xp, wp, sp, bp, tbuf.p(), 3, slot, o.p(),
                                n_in, d.wwpr, d.qpr, out_rows, input_rows, d.wwpp(), d.qwpp(), d.planes, bits, s()) }, 0);
                            o.f32s()
                        }, &want, &mag, 1e-5);
                    }
                    // Up to eight selected planes of one input row, and of
                    // one input row per slot.
                    let picks = [2u32, 0, 1, 9, 1, 2, 0, 1];
                    let fixed = [2u32, 0, 1, 1, 2, 0, 0, 1];
                    let pbuf = Buf::of(&device, &picks);
                    let fbuf = Buf::of(&device, &fixed);
                    let iwps = n_in.next_multiple_of(8) + if in_off == 0 { 8 } else { 3 };
                    let slot_rows: Vec<u16> = (0..8u32).flat_map(|k| {
                        let mut row = d.row_input(k).to_vec();
                        row.resize(iwps as usize, 0x7fc0);
                        row
                    }).collect();
                    let sx = Buf::at_offset(&device, &slot_rows, in_off);
                    let sxp = sx.off::<u16>(in_off);
                    let expect = |sel: &[u32], per_slot: bool| -> (Vec<f64>, Vec<f64>) {
                        let mut want = Vec::new();
                        let mut mag = Vec::new();
                        for (k, &plane) in sel.iter().enumerate() {
                            for r in 0..out_rows {
                                let x = if per_slot { d.row_input(k as u32) } else { d.row_input(0) };
                                let (v, m) = if plane < d.planes { d.reference(x, plane, r, false) } else { (0.0, 0.0) };
                                want.push(v);
                                mag.push(m);
                            }
                        }
                        (want, mag)
                    };
                    for count in [1u32, 3, 4, 6, 8] {
                        let (want, mag) = expect(&picks[..count as usize], false);
                        verify(&format!("select_planes {case} count {count}"), &|| {
                            let o = Buf::new(&device, (count * out_rows) as usize * 4);
                            assert_eq!(unsafe { splash::affine_qmv_f32_select_planes_precise(xp, wp, sp, bp, pbuf.p(), count, o.p(),
                                n_in, d.wwpr, d.qpr, out_rows, d.wwpp(), d.qwpp(), d.planes, bits, s()) }, 0);
                            o.f32s()
                        }, &want, &mag, 1e-5);
                        let (want, mag) = expect(&picks[..count as usize], true);
                        verify(&format!("select_planes_input_offsets {case} count {count}"), &|| {
                            let o = Buf::new(&device, (count * out_rows) as usize * 4);
                            assert_eq!(unsafe { splash::affine_qmv_f32_select_planes_input_offsets_precise(sxp, iwps, wp, sp, bp, pbuf.p(), count, o.p(),
                                n_in, d.wwpr, d.qpr, out_rows, d.wwpp(), d.qwpp(), d.planes, bits, s()) }, 0);
                            o.f32s()
                        }, &want, &mag, 1e-5);
                    }
                    let (want, mag) = expect(&fixed, false);
                    verify(&format!("select_planes_fixed8 {case}"), &|| {
                        let o = Buf::new(&device, (8 * out_rows) as usize * 4);
                        assert_eq!(unsafe { splash::affine_qmv_f32_select_planes_fixed8_known_valid_precise(xp, wp, sp, bp, fbuf.p(), o.p(),
                            n_in, d.wwpr, d.qpr, out_rows, d.wwpp(), d.qwpp(), bits, s()) }, 0);
                        o.f32s()
                    }, &want, &mag, 1e-5);
                    let (want, mag) = expect(&fixed, true);
                    verify(&format!("select_planes_input_offsets_fixed8 {case}"), &|| {
                        let o = Buf::new(&device, (8 * out_rows) as usize * 4);
                        assert_eq!(unsafe { splash::affine_qmv_f32_select_planes_input_offsets_fixed8_known_valid_precise(sxp, iwps, wp, sp, bp, fbuf.p(), o.p(),
                            n_in, d.wwpr, d.qpr, out_rows, d.wwpp(), d.qwpp(), bits, s()) }, 0);
                        o.f32s()
                    }, &want, &mag, 1e-5);
                }
                // The q8_1 dot-product path: whole groups only.
                if n_in % 64 == 0 {
                    let x = Buf::of(&device, &d.input);
                    let mut r = Rng(n_in as u64 + 17);
                    let blocks = (n_in / 32) as usize;
                    let mut q8 = Vec::with_capacity(blocks * 36);
                    let mut qs = Vec::new();
                    let mut ds = Vec::new();
                    for _ in 0..blocks {
                        let dv = f32_to_f16_rn(0.01 + 0.04 * r.f().abs());
                        q8.extend(dv.to_le_bytes());
                        q8.extend(0u16.to_le_bytes());
                        ds.push(f16_to_f32(dv) as f64);
                        for _ in 0..32 {
                            let v = r.u32() as u8;
                            q8.push(v);
                            qs.push(v as i8 as f64);
                        }
                    }
                    let q8b = Buf::of(&device, &q8);
                    let zp = if bits == 8 { 128.0 } else { 8.0 };
                    let (want, mag): (Vec<f64>, Vec<f64>) = (0..out_rows).map(|row| {
                        let w = &d.weights[(row * d.wwpr) as usize..];
                        let q = (row * d.qpr) as usize;
                        let (mut total, mut mag) = (0.0, 0.0);
                        for g in 0..d.qpr as usize {
                            let sum_x: f64 = (0..64).map(|i| bf(d.input[g * 64 + i]) as f64).sum();
                            let mut acc = 0.0;
                            let mut amag = 0.0;
                            for b in 0..2 {
                                let blk = g * 2 + b;
                                let mut dot = 0.0;
                                let mut dmag = 0.0;
                                for e in 0..32usize {
                                    let wq = if bits == 8 {
                                        let word = w[g * 16 + b * 8 + e / 4];
                                        ((word >> (8 * (e % 4))) & 255) as f64
                                    } else {
                                        let (word_i, half, byte) = (e / 8, (e % 8) / 4, e % 4);
                                        let word = w[g * 8 + b * 4 + word_i];
                                        ((word >> (8 * byte + 4 * half)) & 15) as f64
                                    };
                                    dot += (wq - zp) * qs[blk * 32 + e];
                                    dmag += ((wq - zp) * qs[blk * 32 + e]).abs();
                                }
                                acc += ds[blk] * dot;
                                amag += ds[blk] * dmag;
                            }
                            let scale = bf(d.scales[q + g]) as f64;
                            let bias = bf(d.biases[q + g]) as f64;
                            total += scale * acc + (bias + zp * scale) * sum_x;
                            mag += scale.abs() * amag + (bias + zp * scale).abs() * sum_x.abs() + 1.0;
                        }
                        (total, mag)
                    }).unzip();
                    verify(&format!("q8_1_qmv {case}"), &|| {
                        let o = Buf::new(&device, out_rows as usize * 4);
                        assert_eq!(unsafe { splash::affine_q8_1_qmv_f32_precise(x.p(), q8b.p(), wp, sp, bp, o.p(), n_in, d.wwpr, d.qpr, out_rows, bits, s()) }, 0);
                        o.f32s()
                    }, &want, &mag, 1e-5);
                }
                // Dequantize one row, by host and by device index.
                if pad == 0 {
                    let row = 5u32;
                    let per = 32 / bits;
                    let cols = d.wwpr * per;
                    let want: Vec<f64> = (0..cols).map(|e| {
                        let (g, i) = (e / 64, e % 64);
                        let word = d.weights[(row * d.wwpr + g * 2 * bits + i / per) as usize];
                        let q = ((word >> ((i % per) * bits)) & ((1 << bits) - 1)) as f32;
                        let at = (row * d.qpr + g) as usize;
                        bf(bf16_trunc(bf(d.scales[at]) * q + bf(d.biases[at]))) as f64
                    }).collect();
                    let index = Buf::of(&device, &[row]);
                    verify(&format!("get_row {case}"), &|| {
                        let o = Buf::new(&device, cols as usize * 4);
                        assert_eq!(unsafe { splash::affine_get_row_f32(wp, sp, bp, o.p(), d.wwpr, d.qpr, row, bits, s()) }, 0);
                        o.f32s()
                    }, &want, &abs_of(&want), 0.0);
                    verify(&format!("get_row_device_u32 {case}"), &|| {
                        let o = Buf::new(&device, cols as usize * 4);
                        assert_eq!(unsafe { splash::affine_get_row_f32_device_u32(wp, sp, bp, o.p(), d.wwpr, d.qpr, index.p(), bits, s()) }, 0);
                        o.f32s()
                    }, &want, &abs_of(&want), 0.0);
                }
                let z: *mut f32 = null_mut();
                code(&format!("qmv zero rows {case}"), &|| unsafe { splash::affine_qmv_f32_precise(null(), wp, sp, bp, z, n_in, d.wwpr, d.qpr, 0, bits, s()) }, 1);
                code(&format!("qmv bad bits {case}"), &|| unsafe { splash::affine_qmv_f32_precise(null(), wp, sp, bp, z, n_in, d.wwpr, d.qpr, 1, 3, s()) }, 1);
                code(&format!("rows zero {case}"), &|| unsafe { splash::affine_qmv_f32_rows_precise(null(), wp, sp, bp, z, n_in, d.wwpr, d.qpr, 1, 0, bits, s()) }, 0);
            }
        }
    }

    // -----------------------------------------------------------------
    // Sequence operations, gather and sampling.

    fn rms_scale(v: &[f32], eps: f32) -> f64 {
        let sum: f64 = v.iter().map(|&x| x as f64 * x as f64).sum();
        1.0 / (sum / v.len() as f64 + eps as f64).sqrt()
    }

    fn philox(seed: u64, index: u64, counter: u64) -> f32 {
        let (mut v0, mut v1, mut v2, mut v3) = (counter as u32, (counter >> 32) as u32, index as u32, (index >> 32) as u32);
        let (mut k0, mut k1) = (seed as u32, (seed >> 32) as u32);
        for _ in 0..10 {
            let p0 = 0xd2511f53u64 * v0 as u64;
            let p1 = 0xcd9e8d57u64 * v2 as u64;
            let (hi0, lo0, hi1, lo1) = ((p0 >> 32) as u32, p0 as u32, (p1 >> 32) as u32, p1 as u32);
            v0 = hi1 ^ v1 ^ k0;
            v1 = lo1;
            v2 = hi0 ^ v3 ^ k1;
            v3 = lo0;
            k0 = k0.wrapping_add(0x9e3779b9);
            k1 = k1.wrapping_add(0xbb67ae85);
        }
        (v0 >> 8) as f32 * (1.0 / 16777216.0)
    }

    fn before(a: f32, ai: u32, b: f32, bi: u32) -> bool {
        a > b || (a == b && ai < bi)
    }

    /// The sampler on the host: f32 operations in the kernels' order.
    fn sample_cpu(logits: &[f32], uncond: Option<&[f32]>, allowed: &[u32], counts: &[u32], state: [u32; 4],
                  p: &GpuSamplingParams) -> u32 {
        let n = logits.len();
        let original: Vec<f32> = (0..n).map(|i| {
            let id = p.vocab_start + i as u32;
            if allowed[i] == 0 || (id == p.end_token && state[2] < p.min_tokens) {
                return f32::NEG_INFINITY;
            }
            let mut v = logits[i];
            if let Some(u) = uncond {
                v = u[i] + p.guidance * (v - u[i]);
            }
            if p.round_logits_bf16 != 0 && v.is_finite() {
                v = bf(bf16_rn(v));
            }
            if p.repetition_penalty != 1.0 && counts[i] != 0 {
                let (mut base, mut k, mut alpha) = (p.repetition_penalty, counts[i], 1.0f32);
                while k != 0 {
                    if k & 1 != 0 { alpha *= base; }
                    k >>= 1;
                    if k != 0 { base *= base; }
                }
                v = if v < 0.0 { v * alpha } else { v / alpha };
            }
            if p.temperature != 0.0 && p.temperature != 1.0 {
                v /= p.temperature;
            }
            v
        }).collect();
        let mut order: Vec<u32> = (0..n as u32).collect();
        order.sort_by(|&a, &b| {
            if before(original[a as usize], a, original[b as usize], b) { std::cmp::Ordering::Less }
            else { std::cmp::Ordering::Greater }
        });
        let sorted: Vec<f32> = order.iter().map(|&i| original[i as usize]).collect();
        if p.temperature == 0.0 {
            return p.vocab_start + order[0];
        }
        let threshold = sorted[(p.top_k.max(1) as usize).min(n) - 1];
        let mut begin = 0;
        while begin < n && !sorted[begin].is_finite() { begin += 1; }
        let mut count = 0;
        while begin + count < n && sorted[begin + count] >= threshold && sorted[begin + count].is_finite() { count += 1; }
        if count == 0 {
            return p.vocab_start;
        }
        let maximum = sorted[begin];
        let nucleus = p.top_p < 1.0;
        let length = if nucleus { count } else { n };
        let mut weights: Vec<f32> = (0..length).map(|i| {
            let v = if nucleus { sorted[begin + i] } else { original[i] };
            if v.is_finite() && v >= threshold { (v - maximum).exp() } else { 0.0 }
        }).collect();
        let mut total = 0.0f32;
        for &w in &weights { total += w; }
        if nucleus {
            let (mut cumsum, mut kept) = (0.0f32, 0.0f32);
            for i in 0..length {
                let prob = weights[i] / total;
                cumsum += prob;
                if i as u32 >= p.keep_first && cumsum - prob > p.top_p { weights[i] = 0.0; } else { kept += weights[i]; }
            }
            total = kept;
        }
        let counter = state[0] as u64 | (state[1] as u64) << 32;
        let (mut best, mut best_i) = (f32::NEG_INFINITY, u32::MAX);
        for i in 0..length {
            let prob = weights[i] / total;
            if !(prob > 0.0) { continue; }
            let id = p.vocab_start + if nucleus { order[begin + i] } else { i as u32 };
            let u = philox(p.seed, id as u64, counter).clamp(1.0e-12, 1.0 - 1.0e-7);
            let score = prob.ln() - (-u.ln()).ln();
            if before(score, i as u32, best, best_i) { best = score; best_i = i as u32; }
        }
        p.vocab_start + if nucleus { order[begin + best_i as usize] } else { best_i }
    }

    #[test]
    fn parity_sequence_ops_gather_and_sampling() {
        let device = device();
        let mut r = Rng(5);
        let eps = 1e-6f32;
        // Residual add + RMSNorm, with and without the update.
        for cols in [128u32, 256, 1536] {
            let rows = 3u32;
            let n = (rows * cols) as usize;
            let (x, u, w) = (r.fs(n, 2.0), r.fs(n, 1.0), r.fs(cols as usize, 1.5));
            let (xb, ub, wb) = (Buf::of(&device, &x), Buf::of(&device, &u), Buf::of(&device, &w));
            for update in [false, true] {
                let res: Vec<f32> = (0..n).map(|i| if update { x[i] + u[i] } else { x[i] }).collect();
                let mut want: Vec<f64> = res.iter().map(|&v| v as f64).collect();
                for row in 0..rows as usize {
                    let v = &res[row * cols as usize..(row + 1) * cols as usize];
                    let inv = rms_scale(v, eps);
                    want.extend(v.iter().enumerate().map(|(c, &e)| e as f64 * inv * w[c] as f64));
                }
                verify(&format!("add_rms_norm cols {cols} update {update}"), &|| {
                    let (res, norm) = (Buf::new(&device, n * 4), Buf::new(&device, n * 4));
                    let up = if update { ub.p::<f32>() as *const f32 } else { null() };
                    assert_eq!(unsafe { splash::add_rms_norm_into_f32(xb.p(), up, wb.p(), res.p(), norm.p(), rows, cols, eps, s()) }, 0);
                    let mut out = res.f32s();
                    out.extend(norm.f32s());
                    out
                }, &want, &abs_of(&want), 1e-5);
            }
        }
        // Q/K RMSNorm + RoPE into the cache, f32 and bf16; position 9 is past
        // the capacity and poisons the query.
        let (heads, kv, hd, cap) = (4u32, 2u32, 128u32, 8u32);
        let half = (hd / 2) as usize;
        let qkv = r.fs(((heads + 2 * kv) * hd) as usize, 2.0);
        let (qw, kw) = (r.fs(hd as usize, 1.5), r.fs(hd as usize, 1.5));
        let angles: Vec<f32> = (0..cap as usize * half).map(|i| (i as f32) * 0.37).collect();
        let (cos, sin): (Vec<f32>, Vec<f32>) = angles.iter().map(|a| (a.cos(), a.sin())).unzip();
        let bufs = [&qkv, &qw, &kw, &cos, &sin].map(|v| Buf::of(&device, v));
        for pos in [3u32, 9] {
            let pb = Buf::of(&device, &[pos]);
            let rope = |h: usize| -> Vec<f64> {
                let x = &qkv[h * hd as usize..(h + 1) * hd as usize];
                let w = if h >= heads as usize { &kw } else { &qw };
                let inv = rms_scale(x, eps);
                let mut out = vec![0.0; hd as usize];
                for i in 0..half {
                    let a = x[i] as f64 * inv * w[i] as f64;
                    let b = x[half + i] as f64 * inv * w[half + i] as f64;
                    let (c, s) = (cos[pos as usize * half + i] as f64, sin[pos as usize * half + i] as f64);
                    out[i] = a * c - b * s;
                    out[half + i] = b * c + a * s;
                }
                out
            };
            for bf16_cache in [false, true] {
                let elem = if bf16_cache { 2 } else { 4 };
                let cache_len = (cap * kv * hd) as usize;
                let mut want: Vec<f64> = Vec::new();
                for h in 0..heads as usize {
                    if pos >= cap { want.extend(std::iter::repeat_n(f64::NAN, hd as usize)); } else { want.extend(rope(h)); }
                }
                let mut key = vec![f64::NAN; cache_len];
                let mut value = vec![f64::NAN; cache_len];
                if pos < cap {
                    for lh in 0..kv as usize {
                        let base = ((pos * kv) as usize + lh) * hd as usize;
                        let k = rope(heads as usize + lh);
                        for i in 0..hd as usize {
                            let v = qkv[(heads as usize + kv as usize + lh) * hd as usize + i];
                            key[base + i] = if bf16_cache { bf(bf16_rn(k[i] as f32)) as f64 } else { k[i] };
                            value[base + i] = if bf16_cache { bf(bf16_rn(v)) as f64 } else { v as f64 };
                        }
                    }
                }
                // Untouched cache rows keep the 0xAB fill.
                let fill = if bf16_cache { bf(0xABAB) } else { f32::from_bits(0xABABABAB) } as f64;
                for v in key.iter_mut().chain(value.iter_mut()) { if v.is_nan() { *v = fill; } }
                want.extend(key);
                want.extend(value);
                let tol = if bf16_cache { 8e-3 } else { 1e-5 };
                verify(&format!("qk_rms_norm_rope_cache bf16 {bf16_cache} pos {pos}"), &|| {
                    let (q, kc, vc) = (Buf::new(&device, (heads * hd) as usize * 4), Buf::new(&device, cache_len * elem),
                                       Buf::new(&device, cache_len * elem));
                    let args = (bufs[0].p(), bufs[1].p(), bufs[2].p(), bufs[3].p(), bufs[4].p(), pb.p());
                    let rc = if bf16_cache {
                        unsafe { splash::qk_rms_norm_rope_cache_bf16(args.0, args.1, args.2, args.3, args.4, args.5, q.p(), kc.p(), vc.p(), heads, kv, hd, cap, cap, eps, s()) }
                    } else {
                        unsafe { splash::qk_rms_norm_rope_cache_f32(args.0, args.1, args.2, args.3, args.4, args.5, q.p(), kc.p(), vc.p(), heads, kv, hd, cap, cap, eps, s()) }
                    };
                    assert_eq!(rc, 0);
                    let mut out = q.f32s();
                    if bf16_cache { out.extend(kc.bf16s()); out.extend(vc.bf16s()); } else { out.extend(kc.f32s()); out.extend(vc.f32s()); }
                    out
                }, &want, &abs_of(&want), tol);
            }
        }
        // Increment.
        let start: Vec<u32> = (0..1000).map(|i| i * 3).collect();
        let want: Vec<f64> = start.iter().map(|&v| (v + 7) as f64).collect();
        verify("increment_u32", &|| {
            let b = Buf::of(&device, &start);
            assert_eq!(unsafe { splash::increment_u32(b.p(), 1000, 7, s()) }, 0);
            b.u32s().into_iter().map(|v| v as f32).collect()
        }, &want, &abs_of(&want), 0.0);
        // Token rows of Q|K|V into bf16, K/V after a two-row prefix.
        let (rows, heads, kv, dim, kv_off) = (3u32, 4u32, 2u32, 64u32, 2u32);
        let half = (dim / 2) as usize;
        let stride = ((heads + 2 * kv) * dim) as usize;
        let qkv = r.fs(rows as usize * stride, 2.0);
        let (qw, kw) = (r.fs(dim as usize, 1.5), r.fs(dim as usize, 1.5));
        let (cos, sin): (Vec<f32>, Vec<f32>) = (0..rows as usize * half).map(|i| ((i as f32 * 0.21).cos(), (i as f32 * 0.21).sin())).unzip();
        let bufs = [&qkv, &qw, &kw, &cos, &sin].map(|v| Buf::of(&device, v));
        let qn = (rows * heads * dim) as usize;
        let kn = ((rows + kv_off) * kv * dim) as usize;
        let mut want = vec![0.0f64; qn + 2 * kn];
        let fill = bf(0xABAB) as f64;
        want[qn..].fill(fill);
        for t in 0..rows as usize {
            for head in 0..(heads + kv) as usize {
                let x = &qkv[t * stride + head * dim as usize..][..dim as usize];
                let is_key = head >= heads as usize;
                let w = if is_key { &kw } else { &qw };
                let inv = rms_scale(x, eps);
                let h = if is_key { head - heads as usize } else { head };
                let dst = if is_key { qn + ((t + kv_off as usize) * kv as usize + h) * dim as usize } else { (t * heads as usize + h) * dim as usize };
                for c in 0..half {
                    let a = x[c] as f64 * inv * w[c] as f64;
                    let b = x[c + half] as f64 * inv * w[c + half] as f64;
                    let (co, si) = (cos[t * half + c] as f64, sin[t * half + c] as f64);
                    want[dst + c] = a * co - b * si;
                    want[dst + c + half] = b * co + a * si;
                }
                if is_key {
                    for c in 0..dim as usize {
                        want[dst + kn + c] = bf(bf16_rn(qkv[t * stride + (head + kv as usize) * dim as usize + c])) as f64;
                    }
                }
            }
        }
        verify("qkv_rms_rope_into_bf16", &|| {
            let (q, k, v) = (Buf::new(&device, qn * 2), Buf::new(&device, kn * 2), Buf::new(&device, kn * 2));
            assert_eq!(unsafe { splash::qkv_rms_rope_into_bf16(bufs[0].p(), bufs[1].p(), bufs[2].p(), bufs[3].p(), bufs[4].p(),
                q.p(), k.p(), v.p(), rows, heads, kv, dim, kv_off, eps, s()) }, 0);
            let mut out = q.bf16s();
            out.extend(k.bf16s());
            out.extend(v.bf16s());
            out
        }, &want, &abs_of(&want), 8e-3);
        // Row + position add, aligned and not.
        for cols in [1536u32, 131] {
            let rows = 5u32;
            let n = (rows * cols) as usize;
            let (x, row, pos) = (r.fs(n, 3.0), r.fs(cols as usize, 1.0), r.fs(n, 1.0));
            let want: Vec<f64> = (0..n).map(|i| ((x[i] + row[i % cols as usize]) + pos[i]) as f64).collect();
            let bufs = [&x, &row, &pos].map(|v| Buf::of(&device, v));
            verify(&format!("add_row_position cols {cols}"), &|| {
                let o = Buf::new(&device, n * 4);
                assert_eq!(unsafe { splash::add_row_position_into_f32(bufs[0].p(), bufs[1].p(), bufs[2].p(), o.p(), rows, cols, s()) }, 0);
                o.f32s()
            }, &want, &abs_of(&want), 0.0);
        }
        // bf16 Euler step, keeping non-finite values.
        let n = 1031usize;
        let mut state = r.fs(n, 4.0);
        let mut vel = r.fs(n, 4.0);
        for (i, v) in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY].into_iter().enumerate() {
            state[i * 3] = v;
            vel[i * 3 + 1] = v;
        }
        let step = 0.0625f32;
        let want: Vec<f64> = (0..n).map(|i| round_bf16(state[i] - round_bf16(round_bf16(vel[i]) * step)) as f64).collect();
        let (sb, vb) = (Buf::of(&device, &state), Buf::of(&device, &vel));
        verify("scaled_sub_bf16", &|| {
            let o = Buf::new(&device, n * 4);
            assert_eq!(unsafe { splash::scaled_sub_into_bf16_f32(sb.p(), vb.p(), o.p(), n as u32, step, s()) }, 0);
            o.f32s()
        }, &want, &abs_of(&want), 0.0);
        // Time-major im2col into f16.
        for dilation in [1u32, 3, 9] {
            let (len, ch, taps) = (50u32, 24u32, 3u32);
            let padding = (taps - 1) * dilation / 2;
            let out_len = len;
            let x = r.fs((len * ch) as usize, 3.0);
            let xb = Buf::of(&device, &x);
            let mut want = Vec::new();
            for t in 0..out_len as i64 {
                for tap in 0..taps as i64 {
                    for c in 0..ch as usize {
                        let src = t + tap * dilation as i64 - padding as i64;
                        let v = if src >= 0 && src < len as i64 { x[src as usize * ch as usize + c] } else { 0.0 };
                        want.push(f16_to_f32(f32_to_f16_rn(v)) as f64);
                    }
                }
            }
            verify(&format!("conv1d_im2col_f16 dilation {dilation}"), &|| {
                let o = Buf::new(&device, want.len() * 2);
                assert_eq!(unsafe { splash::conv1d_im2col_f16(xb.p(), o.p(), len, out_len, ch, taps, dilation, padding, s()) }, 0);
                o.u16s().into_iter().map(f16_to_f32).collect()
            }, &want, &abs_of(&want), 0.0);
        }
        // bf16 embedding gather; index 99 is out of range.
        for (cols, off) in [(256u32, 0usize), (264, 0), (131, 0), (256, 2)] {
            let table: Vec<u16> = (0..10 * cols).map(|_| bf16_trunc(r.f() * 3.0)).collect();
            let indices = [4u32, 0, 99, 9, 4];
            let tb = Buf::at_offset(&device, &table, off);
            let ib = Buf::of(&device, &indices);
            let want: Vec<f64> = indices.iter().flat_map(|&i| (0..cols).map(move |c| (i, c)))
                .map(|(i, c)| if i < 10 { bf(table[(i * cols + c) as usize]) as f64 } else { f64::NAN }).collect();
            verify(&format!("gather_rows_bf16 cols {cols} +{off} B"), &|| {
                let o = Buf::new(&device, want.len() * 4);
                assert_eq!(unsafe { splash::gather_rows_bf16_f32(tb.off(off), ib.p(), o.p(), 10, cols, 5, s()) }, 0);
                o.f32s()
            }, &want, &abs_of(&want), 0.0);
        }
        // Repetition history: a ring of four over a vocabulary of 6 at 10.
        {
            let (n, start, window) = (6u32, 10u32, 4u32);
            let tokens = [12u32, 12, 3, 15, 12, 11, 14, 99];
            let mut cpu_counts = [0u32; 6];
            let mut cpu_hist = [u32::MAX; 4];
            let mut cpu_state = [0u32, 0, 1, 0];
            let mut want = Vec::new();
            for &t in &tokens {
                let slot = cpu_state[3];
                let old = cpu_hist[slot as usize];
                cpu_state[3] = if slot + 1 == window { 0 } else { slot + 1 };
                if old != t {
                    if old >= start && old - start < n { cpu_counts[(old - start) as usize] -= 1; }
                    cpu_hist[slot as usize] = t;
                    if t >= start && t - start < n { cpu_counts[(t - start) as usize] += 1; }
                }
                want.extend(cpu_counts.iter().chain(&cpu_hist).chain(&cpu_state).map(|&v| v as f32 as f64));
            }
            verify("sample_history_push", &|| {
                let counts = Buf::of(&device, &[0u32; 6]);
                let hist = Buf::of(&device, &[u32::MAX; 4]);
                let state = Buf::of(&device, &[0u32, 0, 0, 0]);
                let token = Buf::new(&device, 4);
                // No draw yet: nothing moves.
                token.write(&[12u32]);
                assert_eq!(unsafe { splash::sample_history_push(counts.p(), hist.p(), state.p(), token.p(), n, start, window, s()) }, 0);
                assert_eq!(state.u32s(), [0, 0, 0, 0]);
                state.write(&[0u32, 0, 1, 0]);
                let mut out = Vec::new();
                for &t in &tokens {
                    token.write(&[t]);
                    assert_eq!(unsafe { splash::sample_history_push(counts.p(), hist.p(), state.p(), token.p(), n, start, window, s()) }, 0);
                    out.extend(counts.u32s().into_iter().chain(hist.u32s()).chain(state.u32s()).map(|v| v as f32));
                }
                out
            }, &want, &abs_of(&want), 0.0);
        }
        // Greedy and stochastic sampling.
        for n in [17u32, 257, 4096] {
            let mut logits = r.fs(n as usize, 6.0);
            logits[n as usize / 2] = 9.5;
            logits[n as usize / 3] = 9.5;
            let uncond = r.fs(n as usize, 6.0);
            let allowed: Vec<u32> = (0..n).map(|i| u32::from(i % 7 != 3)).collect();
            let counts: Vec<u32> = (0..n).map(|i| [0, 0, 1, 3][(i % 4) as usize]).collect();
            let lb = Buf::of(&device, &logits);
            let ub = Buf::of(&device, &uncond);
            let ab = Buf::of(&device, &allowed);
            let cb = Buf::of(&device, &counts);
            let base = GpuSamplingParams {
                vocab_start: 5, end_token: 5 + n / 2, min_tokens: 3, top_k: 40, penalty_window: 8, keep_first: 1,
                round_logits_bf16: 1, temperature: 0.8, top_p: 0.9, repetition_penalty: 1.3, guidance: 1.5, seed: 0x1234_5678_9abc,
            };
            let configs = [
                ("greedy", GpuSamplingParams { temperature: 0.0, ..base }, false),
                ("greedy cfg", GpuSamplingParams { temperature: 0.0, min_tokens: 0, ..base }, true),
                ("top-k top-p cfg", base, true),
                ("top-k", GpuSamplingParams { top_p: 1.0, round_logits_bf16: 0, ..base }, false),
                ("plain", GpuSamplingParams { top_k: n, top_p: 1.0, repetition_penalty: 1.0, temperature: 1.0, ..base }, false),
            ];
            for (label, params, cfg) in configs {
                let mut want = Vec::new();
                let mut state = [7u32, 0, 1, 0];
                for _ in 0..6 {
                    want.push(sample_cpu(&logits, cfg.then_some(&uncond[..]), &allowed, &counts, state, &params) as f64);
                    state[0] += 1;
                    state[2] += 1;
                }
                want.extend(state.iter().map(|&v| v as f64));
                verify(&format!("sample {label} n {n}"), &|| {
                    let st = Buf::of(&device, &[7u32, 0, 1, 0]);
                    let out = Buf::new(&device, 4);
                    let ws = Buf::new(&device, 5 * n as usize * 4);
                    let up = if cfg { ub.p::<f32>() as *const f32 } else { null() };
                    let mut got = Vec::new();
                    for _ in 0..6 {
                        assert_eq!(unsafe { splash::sample_top_k_top_p_f32(lb.p(), up, ab.p(), cb.p(), st.p(), out.p(), ws.p(), n, &params, s()) }, 0);
                        got.push(out.u32s()[0] as f32);
                    }
                    got.extend(st.u32s().into_iter().map(|v| v as f32));
                    got
                }, &want, &abs_of(&want), 0.0);
            }
            code(&format!("sample null params n {n}"), &|| unsafe { splash::sample_top_k_top_p_f32(lb.p(), null(), ab.p(), cb.p(), null_mut(), null_mut(), null_mut(), n, null(), s()) }, 1);
        }
    }

    // -----------------------------------------------------------------
    // RoFormer.

    #[test]
    fn parity_roformer_attn_and_rope_all_dims() {
        let device = device();
        let mut r = Rng(11);
        let (heads, kv_heads, batch) = (8usize, 2usize, 2usize);
        for d in [32usize, 64, 72] {
            for (n_q, kc, padded) in [(19usize, 17usize, true), (65, 64, true), (130, 129, true), (65, 64, false)] {
                // Rows and planes in bytes, padded or packed (16-byte V rows
                // for the tiled kernel's quad loads); dst is [B][n_q][H][D].
                let pad = usize::from(padded);
                let (q1, k1, d1) = ((d + 3 * pad) * 4, (d + pad) * 4, (d + 2 * pad) * 4);
                let (q2, k2, d2) = (n_q * q1 + 16 * pad, kc * k1 + 32 * pad, heads * d1 + 8 * pad);
                let (q3, k3, d3) = (heads * q2 + 64 * pad, kv_heads * k2, n_q * d2);
                let q = r.fs(batch * q3 / 4, 1.0);
                let k = r.fs(batch * k3 / 4, 1.0);
                let v = r.fs(batch * k3 / 4, 1.0);
                let scale = 1.0 / (d as f32).sqrt();
                let at = |x: &[f32], bytes: usize| x[bytes / 4] as f64;
                let mut want = vec![f64::NAN; batch * d3 / 4];
                for b in 0..batch {
                    for h in 0..heads {
                        let kh = h / (heads / kv_heads);
                        for i in 0..n_q {
                            let s: Vec<f64> = (0..kc).map(|j| {
                                (0..d).map(|c| at(&q, b * q3 + h * q2 + i * q1 + c * 4) * at(&k, b * k3 + kh * k2 + j * k1 + c * 4))
                                    .sum::<f64>() * scale as f64
                            }).collect();
                            let m = s.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
                            let e: Vec<f64> = s.iter().map(|x| (x - m).exp()).collect();
                            let l: f64 = e.iter().sum();
                            for c in 0..d {
                                let o: f64 = (0..kc).map(|j| e[j] * at(&v, b * k3 + kh * k2 + j * k1 + c * 4)).sum();
                                want[(b * d3 + i * d2 + h * d1) / 4 + c] = o / l;
                            }
                        }
                    }
                }
                // Padding words keep the fill.
                let fill = f32::from_bits(0xABABABAB) as f64;
                for w in want.iter_mut() { if w.is_nan() { *w = fill; } }
                let (qb, kb, vb) = (Buf::of(&device, &q), Buf::of(&device, &k), Buf::of(&device, &v));
                let mut outputs = Vec::new();
                for tiled in [false, true] {
                    let run = || {
                        let o = Buf::new(&device, batch * d3);
                        let args = (qb.p::<c_void>() as *const c_void, kb.p::<c_void>() as *const c_void, vb.p::<c_void>() as *const c_void, o.p::<c_void>());
                        let dims = (d as i32, n_q as i32, kc as i32, heads as i32, kv_heads as i32, batch as i32);
                        let rc = if tiled {
                            unsafe { splash::roformer_attn_f32_tiled(args.0, args.1, args.2, args.3, dims.0, dims.1, dims.2, dims.3, dims.4, dims.5, scale,
                                q1, q2, q3, k1, k2, k3, k1, k2, k3, d1, d2, d3, s()) }
                        } else {
                            unsafe { splash::roformer_attn_f32(args.0, args.1, args.2, args.3, dims.0, dims.1, dims.2, dims.3, dims.4, dims.5, scale,
                                q1, q2, q3, k1, k2, k3, k1, k2, k3, d1, d2, d3, s()) }
                        };
                        assert_eq!(rc, 0);
                        o.f32s()
                    };
                    verify(&format!("roformer_attn tiled {tiled} D {d} n_q {n_q} kc {kc} padded {padded}"), &run, &want, &abs_of(&want), 1e-5);
                    outputs.push(run());
                }
                same(&format!("roformer_attn vs tiled D {d} n_q {n_q} kc {kc} padded {padded}"), &outputs[0], &outputs[1], 1e-6);
            }
        }
        // NORMAL RoPE over [64, 3, 5, 2] with 32 rotated dims.
        let (ne0, ne1, ne2, ne3, n_dims) = (64usize, 3usize, 5usize, 2usize, 32usize);
        let (s1, d1) = (ne0 * 4 + 8, ne0 * 4);
        let (s2, d2) = (ne1 * s1, ne1 * d1 + 4);
        let (s3, d3) = (ne2 * s2, ne2 * d2);
        let src = r.fs(ne3 * s3 / 4, 1.0);
        let pos = [0i32, 1, 7, 33, 100];
        let (sb, pb) = (Buf::of(&device, &src), Buf::of(&device, &pos));
        for freq_scale in [1.0f32, 0.5] {
            let base = 10000.0f32;
            let fill = f32::from_bits(0xABABABAB) as f64;
            let mut want = vec![fill; ne3 * d3 / 4];
            for i3 in 0..ne3 {
                for i2 in 0..ne2 {
                    for i1 in 0..ne1 {
                        for i0 in (0..ne0).step_by(2) {
                            let x0 = src[(i3 * s3 + i2 * s2 + i1 * s1) / 4 + i0] as f64;
                            let x1 = src[(i3 * s3 + i2 * s2 + i1 * s1) / 4 + i0 + 1] as f64;
                            let o = (i3 * d3 + i2 * d2 + i1 * d1) / 4 + i0;
                            if i0 < n_dims {
                                let power = (base as f64).powf(-(i0 as f64) / n_dims as f64) as f32;
                                let theta = (freq_scale * pos[i2] as f32 * power) as f64;
                                want[o] = x0 * theta.cos() - x1 * theta.sin();
                                want[o + 1] = x0 * theta.sin() + x1 * theta.cos();
                            } else {
                                want[o] = x0;
                                want[o + 1] = x1;
                            }
                        }
                    }
                }
            }
            verify(&format!("roformer_rope_normal freq_scale {freq_scale}"), &|| {
                let o = Buf::new(&device, ne3 * d3);
                assert_eq!(unsafe { splash::roformer_rope_normal_f32(sb.p::<c_void>() as *const c_void, pb.p(), o.p(), ne0 as i32, ne1 as i32, ne2 as i32,
                    ne3 as i32, n_dims as i32, base, freq_scale, 4, s1, s2, s3, 4, d1, d2, d3, s()) }, 0);
                o.f32s()
            }, &want, &abs_of(&want), 1e-5);
        }
    }

    // -----------------------------------------------------------------
    // Whisper encoder and Kokoro.

    fn sigmoid(x: f32) -> f32 {
        1.0 / (1.0 + (-x).exp())
    }

    #[test]
    fn parity_whisper_and_kokoro() {
        let device = device();
        let mut r = Rng(23);
        for rows in [0usize, 1, 17] {
            for cols in [31usize, 384, 1280] {
                let n = rows * cols;
                let x = r.fs(n, 3.0);
                let y0 = r.fs(n, 2.0);
                let (w, b) = (r.fs(cols, 1.5), r.fs(cols, 0.5));
                let (xb, wb, bb) = (Buf::of(&device, &x), Buf::of(&device, &w), Buf::of(&device, &b));
                let (ri, ci) = (rows as i32, cols as i32);
                let case = format!("rows {rows} cols {cols}");
                let mut ln = Vec::new();
                for row in x.chunks(cols) {
                    let mean = row.iter().map(|&v| v as f64).sum::<f64>() / cols as f64;
                    let var = row.iter().map(|&v| (v as f64 - mean).powi(2)).sum::<f64>() / cols as f64;
                    let inv = 1.0 / (var + 1e-5).sqrt();
                    ln.extend(row.iter().enumerate().map(|(c, &v)| (v as f64 - mean) * inv * w[c] as f64 + b[c] as f64));
                }
                verify(&format!("mkwe_layer_norm {case}"), &|| {
                    let o = Buf::new(&device, n * 4);
                    assert_eq!(unsafe { splash::mkwe_layer_norm(xb.p(), wb.p(), bb.p(), o.p(), ri, ci, s()) }, 0);
                    o.f32s()
                }, &ln, &abs_of(&ln), 1e-5);
                let added: Vec<f64> = (0..n).map(|i| (y0[i] + b[i % cols]) as f64).collect();
                verify(&format!("mkwe_bias_add {case}"), &|| {
                    let y = Buf::of(&device, &y0);
                    assert_eq!(unsafe { splash::mkwe_bias_add(y.p(), bb.p(), ri, ci, s()) }, 0);
                    y.f32s()
                }, &added, &abs_of(&added), 0.0);
                let gelu: Vec<f64> = added.iter().map(|&v| 0.5 * v * (1.0 + (0.7978845608 * (v + 0.044715 * v * v * v)).tanh())).collect();
                verify(&format!("mkwe_bias_gelu_tanh {case}"), &|| {
                    let y = Buf::of(&device, &y0);
                    assert_eq!(unsafe { splash::mkwe_bias_gelu_tanh(y.p(), bb.p(), ri, ci, s()) }, 0);
                    y.f32s()
                }, &gelu, &abs_of(&gelu), 1e-5);
                let res: Vec<f64> = (0..n).map(|i| (y0[i] + x[i]) as f64).collect();
                verify(&format!("mkwe_residual_add {case}"), &|| {
                    let y = Buf::of(&device, &y0);
                    assert_eq!(unsafe { splash::mkwe_residual_add(y.p(), xb.p(), ri, ci, s()) }, 0);
                    y.f32s()
                }, &res, &abs_of(&res), 0.0);
                let mut soft = Vec::new();
                for row in x.chunks(cols) {
                    let m = row.iter().cloned().fold(f32::NEG_INFINITY, f32::max) as f64;
                    let e: Vec<f64> = row.iter().map(|&v| (v as f64 - m).exp()).collect();
                    let sum: f64 = e.iter().sum();
                    soft.extend(e.iter().map(|v| v / sum));
                }
                verify(&format!("mkwe_softmax {case}"), &|| {
                    let y = Buf::of(&device, &x);
                    assert_eq!(unsafe { splash::mkwe_softmax(y.p(), ri, ci, s()) }, 0);
                    y.f32s()
                }, &soft, &abs_of(&soft), 1e-5);
            }
        }
        // Conv1d: padded, strided, dilated; then a wide one.
        for (in_ch, time, out_ch, kernel, pad, stride, dilation) in
            [(5usize, 40usize, 37usize, 3usize, 2usize, 2usize, 2usize), (40, 100, 70, 7, 3, 1, 1)] {
            let out_time = (time + 2 * pad - dilation * (kernel - 1) - 1) / stride + 1;
            let width = in_ch * kernel;
            let x = r.fs(in_ch * time, 2.0);
            let mut w = r.fs(out_ch * width, 0.5);
            w[3] = 0.0;
            let b = r.fs(out_ch, 0.5);
            let mut want = Vec::new();
            for oc in 0..out_ch {
                for t in 0..out_time {
                    let mut acc = b[oc];
                    for q in 0..width {
                        let position = t * stride + (q % kernel) * dilation;
                        let tap = w[oc * width + q];
                        if tap != 0.0 && position >= pad && position - pad < time {
                            acc += tap * x[(q / kernel) * time + position - pad];
                        }
                    }
                    want.push(acc as f64);
                }
            }
            let bufs = [&x, &w, &b].map(|v| Buf::of(&device, v));
            verify(&format!("mkko_conv1d in {in_ch} k {kernel} stride {stride} dilation {dilation}"), &|| {
                let o = Buf::new(&device, want.len() * 4);
                assert_eq!(unsafe { splash::mkko_conv1d(bufs[0].p(), bufs[1].p(), bufs[2].p(), o.p(), in_ch as i32, time as i32, out_ch as i32,
                    kernel as i32, out_time as i32, pad as i32, stride as i32, dilation as i32, s()) }, 0);
                o.f32s()
            }, &want, &abs_of(&want), 1e-5);
        }
        // LSTM input projection, then the recurrence both ways.
        let (time, input, hidden) = (70usize, 45usize, 20usize);
        let gates_n = 4 * hidden;
        let x = r.fs(time * input, 1.0);
        let w = r.fs(gates_n * input, 0.3);
        let (bih, bhh) = (r.fs(gates_n, 0.2), r.fs(gates_n, 0.2));
        let mut gates = Vec::new();
        for t in 0..time {
            for g in 0..gates_n {
                let mut acc = bih[g] + bhh[g];
                for k in 0..input { acc += w[g * input + k] * x[t * input + k]; }
                gates.push(acc);
            }
        }
        let want: Vec<f64> = gates.iter().map(|&v| v as f64).collect();
        let bufs = [&x, &w, &bih, &bhh].map(|v| Buf::of(&device, v));
        verify("mkko_lstm_input", &|| {
            let o = Buf::new(&device, time * gates_n * 4);
            assert_eq!(unsafe { splash::mkko_lstm_input(bufs[0].p(), bufs[1].p(), bufs[2].p(), bufs[3].p(), o.p(), time as i32, input as i32, hidden as i32, s()) }, 0);
            o.f32s()
        }, &want, &abs_of(&want), 1e-5);
        let (steps, hidden) = (6usize, 37usize);
        let gates = r.fs(steps * 4 * hidden, 1.5);
        let wr = r.fs(4 * hidden * hidden, 0.3);
        let (gb, wb) = (Buf::of(&device, &gates), Buf::of(&device, &wr));
        for reverse in [0i32, 1] {
            let mut c = vec![0.0f32; hidden];
            let mut y = vec![0.0f32; steps * hidden];
            let mut prev: Option<usize> = None;
            for step in 0..steps {
                let t = if reverse == 1 { steps - 1 - step } else { step };
                let mut next = vec![0.0f32; hidden];
                for j in 0..hidden {
                    let mut sum = [0.0f32; 4];
                    for g in 0..4 {
                        sum[g] = gates[t * 4 * hidden + g * hidden + j];
                        if let Some(pt) = prev {
                            for k in 0..hidden { sum[g] += wr[(g * hidden + j) * hidden + k] * y[pt * hidden + k]; }
                        }
                    }
                    let cell = sigmoid(sum[1]) * if prev.is_some() { c[j] } else { 0.0 } + sigmoid(sum[0]) * sum[2].tanh();
                    next[j] = cell;
                    y[t * hidden + j] = sigmoid(sum[3]) * cell.tanh();
                }
                c = next;
                prev = Some(t);
            }
            let mut want: Vec<f64> = c.iter().map(|&v| v as f64).collect();
            want.extend(y.iter().map(|&v| v as f64));
            verify(&format!("mkko_lstm_recurrent reverse {reverse}"), &|| {
                let (cb, yb) = (Buf::new(&device, hidden * 4), Buf::new(&device, steps * hidden * 4));
                assert_eq!(unsafe { splash::mkko_lstm_recurrent(gb.p(), wb.p(), cb.p(), yb.p(), steps as i32, hidden as i32, reverse, s()) }, 0);
                let mut out = cb.f32s();
                out.extend(yb.f32s());
                out
            }, &want, &abs_of(&want), 1e-5);
        }
        code("mkwe_layer_norm rows 0", &|| unsafe { splash::mkwe_layer_norm(null(), null(), null(), null_mut(), 0, 8, s()) }, 0);
        code("mkko_lstm_input time 0", &|| unsafe { splash::mkko_lstm_input(null(), null(), null(), null(), null_mut(), 0, 8, 8, s()) }, 0);
    }

    // -----------------------------------------------------------------
    // RIFE, Splat and Pixal.

    #[test]
    fn parity_rife_splat_and_pixal() {
        let device = device();
        let mut r = Rng(31);
        // Bilinear warp.
        let (w, h, ch) = (37usize, 23usize, 3usize);
        let plane = w * h;
        let input = r.fs(plane * ch, 1.0);
        let flow = r.fs(plane * 2, 6.0);
        let mut want = vec![0.0f64; plane * ch];
        for i in 0..plane {
            let (py, px) = (i / w, i % w);
            let fx = (px as f32 + flow[i]).clamp(0.0, (w - 1) as f32) as f64;
            let fy = (py as f32 + flow[plane + i]).clamp(0.0, (h - 1) as f32) as f64;
            let (x0, y0) = (fx.floor() as usize, fy.floor() as usize);
            let (x1, y1) = ((x0 + 1).min(w - 1), (y0 + 1).min(h - 1));
            let (lx, ly) = (fx - x0 as f64, fy - y0 as f64);
            for c in 0..ch {
                let s = |y: usize, x: usize| input[c * plane + y * w + x] as f64;
                let top = s(y0, x0) * (1.0 - lx) + s(y0, x1) * lx;
                let bot = s(y1, x0) * (1.0 - lx) + s(y1, x1) * lx;
                want[c * plane + i] = top * (1.0 - ly) + bot * ly;
            }
        }
        let (ib, fb) = (Buf::of(&device, &input), Buf::of(&device, &flow));
        verify("rife_warp", &|| {
            let o = Buf::new(&device, plane * ch * 4);
            assert_eq!(unsafe { splash::rife_warp_f32(ib.p(), fb.p(), o.p(), w as u32, h as u32, ch as u32, s()) }, 0);
            o.f32s()
        }, &want, &abs_of(&want), 1e-5);
        // Transposed convolution, strides 1-3, with and without bias.
        let (iw, ih, ic, oc, k, pad) = (9usize, 7usize, 3usize, 4usize, 4usize, 1usize);
        let input = r.fs(iw * ih * ic, 1.0);
        let weight = r.fs(ic * oc * k * k, 0.5);
        let bias = r.fs(oc, 0.5);
        let bufs = [&input, &weight, &bias].map(|v| Buf::of(&device, v));
        for stride in [1usize, 2, 3] {
            let (ow, oh) = ((iw - 1) * stride + k - 2 * pad, (ih - 1) * stride + k - 2 * pad);
            for with_bias in [false, true] {
                let mut want = Vec::new();
                for o in 0..oc {
                    for oy in 0..oh {
                        for ox in 0..ow {
                            let mut sum = if with_bias { bias[o] as f64 } else { 0.0 };
                            for c in 0..ic {
                                for ky in 0..k {
                                    let sy = oy as i64 + pad as i64 - ky as i64;
                                    if sy < 0 || sy % stride as i64 != 0 || sy / stride as i64 >= ih as i64 { continue; }
                                    for kx in 0..k {
                                        let sx = ox as i64 + pad as i64 - kx as i64;
                                        if sx < 0 || sx % stride as i64 != 0 || sx / stride as i64 >= iw as i64 { continue; }
                                        sum += input[c * iw * ih + (sy as usize / stride) * iw + sx as usize / stride] as f64
                                            * weight[(c * oc + o) * k * k + ky * k + kx] as f64;
                                    }
                                }
                            }
                            want.push(sum);
                        }
                    }
                }
                verify(&format!("rife_conv_transpose2d stride {stride} bias {with_bias}"), &|| {
                    let out = Buf::new(&device, want.len() * 4);
                    let b = if with_bias { bufs[2].p::<f32>() as *const f32 } else { null() };
                    assert_eq!(unsafe { splash::rife_conv_transpose2d_f32(bufs[0].p(), bufs[1].p(), b, out.p(), iw as u32, ih as u32, ow as u32, oh as u32,
                        ic as u32, oc as u32, k as u32, k as u32, pad as u32, stride as u32, s()) }, 0);
                    out.f32s()
                }, &want, &abs_of(&want), 1e-5);
            }
        }
        // Residual conv tail, scale, fill.
        let (plane, n) = (50usize, 200usize);
        let (conv, resid, beta) = (r.fs(n, 2.0), r.fs(n, 2.0), r.fs(n / plane, 1.0));
        let want: Vec<f64> = (0..n).map(|i| {
            let v = conv[i] as f64 * beta[i / plane] as f64 + resid[i] as f64;
            if v < 0.0 { v * 0.2f32 as f64 } else { v }
        }).collect();
        let bufs = [&conv, &resid, &beta].map(|v| Buf::of(&device, v));
        verify("rife_res_conv", &|| {
            let o = Buf::new(&device, n * 4);
            assert_eq!(unsafe { splash::rife_res_conv_f32(bufs[0].p(), bufs[1].p(), bufs[2].p(), o.p(), plane, n, 0.2, s()) }, 0);
            o.f32s()
        }, &want, &abs_of(&want), 1e-6);
        let want: Vec<f64> = conv.iter().map(|&v| (v * 0.75) as f64).collect();
        verify("rife_scale", &|| {
            let o = Buf::new(&device, n * 4);
            assert_eq!(unsafe { splash::rife_scale_f32(bufs[0].p(), o.p(), n, 0.75, s()) }, 0);
            o.f32s()
        }, &want, &abs_of(&want), 0.0);
        let want = vec![-3.5f64; 1027];
        verify("rife_fill", &|| {
            let o = Buf::new(&device, 1027 * 4);
            assert_eq!(unsafe { splash::rife_fill_f32(o.p(), 1027, -3.5, s()) }, 0);
            o.f32s()
        }, &want, &abs_of(&want), 0.0);
        // Mask blend to RGB8 with a crop; saturated masks pin exact ties.
        // Width 37 takes the per-pixel kernel, width 40 the four-pixel one.
        let (pw, ph, h) = (40usize, 30usize, 23usize);
        let pplane = pw * ph;
        let mut w0 = r.fs(pplane * 3, 0.7);
        let w1 = r.fs(pplane * 3, 0.7);
        let mut mask = r.fs(pplane, 4.0);
        for (i, v) in [0.5f32, 0.25, 0.75, 1.5, -0.25, 1.0, 0.0, 0.998].into_iter().enumerate() {
            mask[i] = f32::INFINITY;
            for c in 0..3 { w0[c * pplane + i] = v; }
        }
        let bufs = [&w0, &w1, &mask].map(|v| Buf::of(&device, v));
        for w in [37usize, 40] {
            let mut want = Vec::new();
            for y in 0..h {
                for x in 0..w {
                    let src = y * pw + x;
                    let m = sigmoid(mask[src]);
                    for c in 0..3 {
                        let v = w0[c * pplane + src].mul_add(m, w1[c * pplane + src] * (1.0 - m));
                        want.push((v.clamp(0.0, 1.0) * 255.0).round() as f64);
                    }
                }
            }
            verify(&format!("rife_merge_rgb8 width {w}"), &|| {
                let o = Buf::new(&device, w * h * 3);
                assert_eq!(unsafe { splash::rife_merge_rgb8_f32(bufs[0].p(), bufs[1].p(), bufs[2].p(), o.p(), pw as u32, ph as u32, w as u32, h as u32, s()) }, 0);
                o.bytes().into_iter().map(|b| b as f32).collect()
            }, &want, &abs_of(&want), 0.0);
        }
        // Splat 3D RoPE tables and their per-head rotation.
        for pairs in [32usize, 64] {
            let (tokens, heads, dim0, dim1) = (5usize, 3usize, 10u32, 12u32);
            let delta = r.fs(tokens * heads * 3, 1.0);
            let freqs = r.fs(pairs, 0.6);
            let mut cos = Vec::new();
            let mut sin = Vec::new();
            for t in 0..tokens * heads {
                for p in 0..pairs {
                    let value = if (p as u32) < dim0 { delta[t * 3] } else if (p as u32) < dim0 + dim1 { delta[t * 3 + 1] } else { delta[t * 3 + 2] };
                    let angle = (value * freqs[p] * std::f32::consts::PI) as f64;
                    cos.push(angle.cos());
                    sin.push(angle.sin());
                }
            }
            let mut want = cos.clone();
            want.extend(&sin);
            let (db, fb) = (Buf::of(&device, &delta), Buf::of(&device, &freqs));
            verify(&format!("splat_repo3d_tables pairs {pairs}"), &|| {
                let (c, sn) = (Buf::new(&device, cos.len() * 4), Buf::new(&device, cos.len() * 4));
                assert_eq!(unsafe { splash::splat_repo3d_tables_f32(db.p(), fb.p(), c.p(), sn.p(), tokens as u32, heads as u32, pairs as u32, dim0, dim1, s()) }, 0);
                let mut out = c.f32s();
                out.extend(sn.f32s());
                out
            }, &want, &abs_of(&want), 1e-6);
            let input = r.fs(tokens * heads * pairs * 2, 1.0);
            let (cf, sf): (Vec<f32>, Vec<f32>) = cos.iter().zip(&sin).map(|(&c, &s)| (c as f32, s as f32)).unzip();
            let mut want = Vec::new();
            for t in 0..tokens * heads {
                for p in 0..pairs {
                    let (re, im) = (input[(t * pairs + p) * 2] as f64, input[(t * pairs + p) * 2 + 1] as f64);
                    let (c, sn) = (cf[t * pairs + p] as f64, sf[t * pairs + p] as f64);
                    want.push(re * c - im * sn);
                    want.push(re * sn + im * c);
                }
            }
            let bufs = [&input, &cf, &sf].map(|v| Buf::of(&device, v));
            verify(&format!("splat_rope_pairs pairs {pairs}"), &|| {
                let o = Buf::new(&device, input.len() * 4);
                assert_eq!(unsafe { splash::splat_rope_pairs_per_head_f32(bufs[0].p(), bufs[1].p(), bufs[2].p(), o.p(), tokens as u32, heads as u32, pairs as u32, s()) }, 0);
                o.f32s()
            }, &want, &abs_of(&want), 1e-6);
        }
        // Neighbourhood attention upsampling: power-of-two cells, vec4 Q/K
        // and the half-warp V path (vd 3); then 3-pixel cells, scalar Q/K
        // and the per-column V path (vd 20).
        for (w, h, lw, lh, heads, qc, vc) in [(16usize, 12usize, 8usize, 6usize, 2usize, 8usize, 6usize), (24, 12, 8, 6, 2, 6, 40)] {
            let count = 9usize;
            let (qd, vd) = (qc / heads, vc / heads);
            let q = r.fs(w * h * qc, 1.0);
            let k = r.fs(lw * lh * qc, 1.0);
            let v = r.fs(lw * lh * vc, 1.0);
            let uv: Vec<f32> = (0..count * 2).map(|_| (r.f() + 1.0) * 0.5).collect();
            let bufs = [&q, &k, &v, &uv].map(|x| Buf::of(&device, x));
            // 17 takes the large variant's tables.
            for kernel in [3usize, 7, 15, 17] {
                let kk = kernel * kernel;
                let (dx, dy, radius) = ((w / lw) as i64, (h / lh) as i64, (kernel / 2) as i64);
                let mut want = vec![0.0f64; count * vc];
                for t in 0..count {
                    let x = (uv[2 * t] * w as f32 - 0.5).clamp(0.0, (w - 1) as f32);
                    let y = (uv[2 * t + 1] * h as f32 - 0.5).clamp(0.0, (h - 1) as f32);
                    let (x0, y0) = (x.floor() as i64, y.floor() as i64);
                    let (tx, ty) = ((x - x0 as f32) as f64, (y - y0 as f32) as f64);
                    for head in 0..heads {
                        let mut weights = vec![0.0f64; 4 * kk];
                        let mut index = vec![-1i64; 4 * kk];
                        for corner in 0..4 {
                            let px = (x0 + (corner & 1) as i64).min(w as i64 - 1);
                            let py = (y0 + (corner >> 1) as i64).min(h as i64 - 1);
                            let mut scores = vec![0.0f64; kk];
                            for tap in 0..kk {
                                let nx = px + ((tap % kernel) as i64 - radius) * dx;
                                let ny = py + ((tap / kernel) as i64 - radius) * dy;
                                if nx >= 0 && ny >= 0 && nx < w as i64 && ny < h as i64 {
                                    let pidx = (ny / dy) * lw as i64 + nx / dx;
                                    index[corner * kk + tap] = pidx;
                                    scores[tap] = (0..qd).map(|c| q[(py as usize * w + px as usize) * qc + head * qd + c] as f64
                                        * k[pidx as usize * qc + head * qd + c] as f64).sum::<f64>() / (qd as f64).sqrt();
                                }
                            }
                            let m = scores.iter().cloned().fold(f64::MIN, f64::max);
                            let e: Vec<f64> = scores.iter().map(|s| (s - m).exp()).collect();
                            let sum: f64 = e.iter().sum();
                            let wgt = (if corner & 1 != 0 { tx } else { 1.0 - tx }) * (if corner & 2 != 0 { ty } else { 1.0 - ty });
                            for tap in 0..kk { weights[corner * kk + tap] = e[tap] * wgt / sum; }
                        }
                        for c in 0..vd {
                            want[t * vc + head * vd + c] = (0..4 * kk).filter(|&i| index[i] >= 0)
                                .map(|i| weights[i] * v[index[i] as usize * vc + head * vd + c] as f64).sum();
                        }
                    }
                }
                verify(&format!("pixal_naf_sample {w}x{h} vd {vd} kernel {kernel}"), &|| {
                    let o = Buf::new(&device, count * vc * 4);
                    assert_eq!(unsafe { splash::pixal_naf_sample_f32(bufs[0].p(), bufs[1].p(), bufs[2].p(), bufs[3].p(), o.p(), count as u32, w as u32, h as u32,
                        lw as u32, lh as u32, heads as u32, qc as u32, vc as u32, kernel as u32, s()) }, 0);
                    o.f32s()
                }, &want, &abs_of(&want), 1e-5);
            }
        }
        // Adaptive average pool with uneven windows.
        let (w, h, ow, oh, ch) = (37usize, 29usize, 8usize, 6usize, 3usize);
        let x = r.fs(w * h * ch, 2.0);
        let mut want = Vec::new();
        for c in 0..ch {
            for py in 0..oh {
                for px in 0..ow {
                    let (x0, x1) = (px * w / ow, ((px + 1) * w).div_ceil(ow));
                    let (y0, y1) = (py * h / oh, ((py + 1) * h).div_ceil(oh));
                    let mut sum = 0.0f64;
                    for y in y0..y1 { for xx in x0..x1 { sum += x[(c * h + y) * w + xx] as f64; } }
                    want.push(sum / ((x1 - x0) * (y1 - y0)) as f64);
                }
            }
        }
        let xb = Buf::of(&device, &x);
        verify("pixal_pool", &|| {
            let o = Buf::new(&device, want.len() * 4);
            assert_eq!(unsafe { splash::pixal_pool_f32(xb.p(), o.p(), w as u32, h as u32, ow as u32, oh as u32, ch as u32, s()) }, 0);
            o.f32s()
        }, &want, &abs_of(&want), 1e-5);
        // Axial RoPE over 256 channels, planar in, pixel-major out.
        let (w, h) = (64usize, 48usize);
        let pixels = w * h;
        let x = r.fs(256 * pixels, 1.0);
        let periods: Vec<f32> = (0..16).map(|i| 1.0 + i as f32 * 2.5).collect();
        let mut want = vec![0.0f64; pixels * 256];
        for pixel in 0..pixels {
            for pair in 0..32 {
                let coord = if pair < 16 { (pixel / w) as f32 } else { (pixel % w) as f32 };
                let side = if pair < 16 { h as f32 } else { w as f32 };
                let pos = 2.0 * (coord + 0.5) / side - 1.0;
                let angle = (6.283185307179586f32 * pos / periods[pair % 16]) as f64;
                for head in 0..4 {
                    let channel = head * 64 + pair;
                    let (a, b) = (x[channel * pixels + pixel] as f64, x[(channel + 32) * pixels + pixel] as f64);
                    want[pixel * 256 + channel] = a * angle.cos() - b * angle.sin();
                    want[pixel * 256 + channel + 32] = b * angle.cos() + a * angle.sin();
                }
            }
        }
        let (xb, pb) = (Buf::of(&device, &x), Buf::of(&device, &periods));
        verify("pixal_rope", &|| {
            let o = Buf::new(&device, pixels * 256 * 4);
            assert_eq!(unsafe { splash::pixal_rope_f32(xb.p(), pb.p(), o.p(), w as u32, h as u32, s()) }, 0);
            o.f32s()
        }, &want, &abs_of(&want), 1e-5);
    }

    // -----------------------------------------------------------------
    // CUDA Graph capture and launch profiling.

    #[cfg(makepad_ai_cuda_kernels)]
    use makepad_ai_cuda::launch_profile as profile;

    #[cfg(makepad_ai_cuda_kernels)]
    struct Stream(cudaStream_t);

    #[cfg(makepad_ai_cuda_kernels)]
    impl Stream {
        fn new() -> Self {
            Self(makepad_ai_cuda::driver::create_non_blocking_stream().unwrap())
        }
        fn sync(&self) {
            makepad_ai_cuda::driver::synchronize_stream(self.0).unwrap();
        }
        fn capture(&self, launch: impl FnOnce()) -> makepad_ai_cuda::CudaGraphExec {
            use makepad_ai_cuda::driver as cuda;
            cuda::begin_stream_capture(self.0, cuda::CUDA_STREAM_CAPTURE_MODE_THREAD_LOCAL).unwrap();
            launch();
            cuda::end_stream_capture(self.0).unwrap().instantiate().unwrap()
        }
    }

    #[cfg(makepad_ai_cuda_kernels)]
    impl Drop for Stream {
        fn drop(&mut self) {
            let _ = makepad_ai_cuda::driver::destroy_stream(self.0);
        }
    }

    #[test]
    fn parity_5c_cuda_graph_capture_and_launch_profile() {
        let device = device();
        splash::preload_affine_kernels(0).unwrap();
        splash::preload_aux_kernels(0).unwrap();
        #[cfg(makepad_ai_cuda_kernels)]
        graph_and_profile(&device);
        #[cfg(not(makepad_ai_cuda_kernels))]
        drop(device);
    }

    /// One decode-shaped step captured after preload, replayed, and
    /// compared byte for byte with the same step run eagerly.
    #[cfg(makepad_ai_cuda_kernels)]
    fn graph_and_profile(device: &Arc<PtxDevice>) {
        let mut r = Rng(41);
        let (rows, cols) = (4u32, 256u32);
        let x = r.fs((rows * cols) as usize, 2.0);
        let u = r.fs(x.len(), 1.0);
        let w = r.fs(cols as usize, 1.0);
        let (heads, kv, hd, cap) = (4u32, 2u32, 64u32, 8u32);
        let qkv = r.fs(((heads + 2 * kv) * hd) as usize, 2.0);
        let (qw, kw) = (r.fs(hd as usize, 1.0), r.fs(hd as usize, 1.0));
        let table_n = (cap * hd / 2) as usize;
        let (cos, sin) = (r.fs(table_n, 1.0), r.fs(table_n, 1.0));
        let embed: Vec<u16> = (0..16 * cols).map(|_| bf16_trunc(r.f())).collect();
        let n = 300u32;
        let logits = r.fs(n as usize, 5.0);
        let allowed = vec![1u32; n as usize];
        let a = Affine::new(4, 1024, 0, 1, 99);
        let inputs: Vec<Buf> = [&x, &u, &w, &qkv, &qw, &kw, &cos, &sin, &logits].iter().map(|v| Buf::of(device, v)).collect();
        let pos = Buf::of(device, &[3u32]);
        let embed_b = Buf::of(device, &embed);
        let ids = Buf::of(device, &[3u32, 15, 0, 7]);
        let allowed_b = Buf::of(device, &allowed);
        let token = Buf::of(device, &[42u32]);
        let (ax, aw, asc, abi) = (Buf::of(device, &a.input), Buf::of(device, &a.weights), Buf::of(device, &a.scales), Buf::of(device, &a.biases));
        let picks = Buf::of(device, &[2u32, 0, 1, 1, 2, 0, 0, 1]);
        let params = GpuSamplingParams {
            vocab_start: 0, end_token: u32::MAX, min_tokens: 0, top_k: 1, penalty_window: 4, keep_first: 1,
            round_logits_bf16: 0, temperature: 0.0, top_p: 1.0, repetition_penalty: 1.1, guidance: 1.0, seed: 7,
        };
        struct Outputs {
            all: Vec<Buf>,
        }
        let outputs = || Outputs {
            all: vec![
                Buf::new(device, x.len() * 4), Buf::new(device, x.len() * 4),
                Buf::new(device, (heads * hd) as usize * 4), Buf::new(device, (cap * kv * hd) as usize * 2), Buf::new(device, (cap * kv * hd) as usize * 2),
                Buf::new(device, 4 * cols as usize * 4),
                Buf::of(device, &[1u32, 2, 3]),
                Buf::of(device, &vec![0u32; n as usize]), Buf::of(device, &[u32::MAX; 4]), Buf::of(device, &[0u32, 0, 1, 0]),
                Buf::new(device, 4), Buf::new(device, 5 * n as usize * 4),
                Buf::new(device, 8 * a.out_rows as usize * 4),
            ],
        };
        let step = |o: &Outputs, st: cudaStream_t| unsafe {
            let b = &o.all;
            let i = &inputs;
            assert_eq!(splash::add_rms_norm_into_f32(i[0].p(), i[1].p(), i[2].p(), b[0].p(), b[1].p(), rows, cols, 1e-6, st), 0);
            assert_eq!(splash::qk_rms_norm_rope_cache_bf16(i[3].p(), i[4].p(), i[5].p(), i[6].p(), i[7].p(), pos.p(), b[2].p(), b[3].p(), b[4].p(),
                heads, kv, hd, cap, cap, 1e-6, st), 0);
            assert_eq!(splash::gather_rows_bf16_f32(embed_b.p(), ids.p(), b[5].p(), 16, cols, 4, st), 0);
            assert_eq!(splash::increment_u32(b[6].p(), 3, 5, st), 0);
            assert_eq!(splash::sample_history_push(b[7].p(), b[8].p(), b[9].p(), token.p(), n, 0, 4, st), 0);
            assert_eq!(splash::sample_top_k_top_p_f32(i[8].p(), null(), allowed_b.p(), b[7].p(), b[9].p(), b[10].p(), b[11].p(), n, &params, st), 0);
            assert_eq!(splash::affine_qmv_f32_select_planes_fixed8_known_valid_precise(ax.p(), aw.p(), asc.p(), abi.p(), picks.p(), b[12].p(),
                a.n_in, a.wwpr, a.qpr, a.out_rows, a.wwpp(), a.qwpp(), 4, st), 0);
        };
        let stream = Stream::new();
        let eager = outputs();
        step(&eager, stream.0);
        stream.sync();
        let graphed = outputs();
        profile::clear();
        assert_eq!(profile::begin(32, stream.0), 0);
        let graph = stream.capture(|| {
            assert_eq!(profile::capture_start(), 0);
            step(&graphed, stream.0);
            assert_eq!(profile::capture_stop(), 0);
        });
        graph.launch(stream.0).unwrap();
        stream.sync();
        let mut span = 0.0f64;
        let mut count = 0usize;
        let mut names = Vec::new();
        assert_eq!(profile::end(&mut span, &mut count), 0);
        for k in 0..count {
            let t = profile::read(k).unwrap();
            assert!(t.microseconds >= 0.0);
            names.push(t.name.to_string_lossy().into_owned());
        }
        profile::clear();
        for want in ["add_rms_norm", "qk_norm_rope_cache_bf16", "gather_bf16", "increment", "sampler.history", "sampler.prepare", "sampler.greedy"] {
            assert!(names.iter().any(|n| n == want), "launch profile lacks {want}: {names:?}");
        }
        for (k, (e, g)) in eager.all.iter().zip(&graphed.all).enumerate() {
            assert_eq!(e.bytes(), g.bytes(), "graph replay output {k} differs from the eager step");
        }
    }
}
