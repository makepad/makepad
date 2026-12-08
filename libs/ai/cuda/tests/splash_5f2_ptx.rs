//! Slice 5f2 diffusion and vision kernels (`kernels/splash/diff_spatial.splash`,
//! `diff_vision_softmax.splash`): offline PTX emission checks for every variant
//! the entry points launch, then (Linux/Windows with a driver) parity of every
//! entry point against CPU references, their invalid-shape codes, and a CUDA
//! graph capture after preload.
use makepad_ai_cuda::ptx_library::Library;
use makepad_ai_cuda::splash_diff_vision::{diff_vision_variants, DIFF_VISION_SOURCES};
use makepad_script::shader_ir_compute::PtxArch;
use std::collections::BTreeSet;

#[test]
fn emit_all_5f2_kernels_clean_ptx() {
    let mut lib = Library::new(DIFF_VISION_SOURCES).unwrap();
    let variants = diff_vision_variants();
    let launched: BTreeSet<String> = variants.iter().map(|(n, _)| n.to_string()).collect();
    let exported: BTreeSet<String> = lib.names().into_iter().filter(|n| n.starts_with("diff_")).collect();
    assert_eq!(launched, exported, "every exported kernel is launched");
    for arch in [PtxArch::Sm89, PtxArch::Sm120] {
        for &(name, constants) in &variants {
            let compiled = lib
                .compile_constants(name, arch, constants)
                .unwrap_or_else(|e| panic!("{name} {constants:?} {arch:?}: {e}"));
            let ptx = compiled.code.as_text().unwrap();
            let what = format!("{name} {constants:?} {arch:?}");
            assert!(!ptx.contains(".local ") && !ptx.contains("ld.local") && !ptx.contains("st.local"), "{what}: .local");
            assert!(!ptx.contains(".f64"), "{what}: f64 arithmetic");
            assert!(!ptx.contains("div.u64") && !ptx.contains("rem.u64"), "{what}: 64-bit division");
            assert!(!ptx.contains("div.s64") && !ptx.contains("rem.s64"), "{what}: 64-bit division");
            for line in ptx.lines().filter(|l| l.contains(".shared.") && l.contains('[')) {
                assert!(!line.contains("[%rd"), "{what}: 64-bit shared address: {line}");
            }
            let reduces = ["diff_gn_", "diff_birefnet_global_avg_pool", "diff_softmax_rows", "diff_birefnet_swin"];
            if reduces.iter().any(|p| name.starts_with(p)) {
                assert!(!ptx.contains("activemask") && !ptx.contains("vote."), "{what}: partial-warp reduction");
            }
            if name.starts_with("diff_gn_") && name != "diff_gn_apply" {
                assert!(ptx.contains("add.rn.f32"), "{what}: double-single sums not rounded on their own");
            }
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
mod gpu {
    use makepad_ai_cuda::ptx_driver::{CUdeviceptr, PtxDevice};
    use makepad_ai_cuda::splash_diff_vision as sv;
    use std::ptr::{null, null_mut};
    use std::sync::{Arc, Mutex, MutexGuard};

    /// One parity test at a time on the shared primary context.
    static SERIAL: Mutex<()> = Mutex::new(());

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
        fn bytes(&self, data: &[u8]) -> Buf {
            let address = self.device.alloc(data.len().max(16)).unwrap();
            self.device.upload(address, data, null_mut()).unwrap();
            Buf { device: self.device.clone(), address, len: data.len() }
        }
        fn f32s(&self, data: &[f32]) -> Buf {
            self.bytes(&data.iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<_>>())
        }
        fn u32s(&self, data: &[u32]) -> Buf {
            self.bytes(&data.iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<_>>())
        }
        fn u16s(&self, data: &[u16]) -> Buf {
            self.bytes(&data.iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<_>>())
        }
        /// `len` bytes of 0xff, so unwritten outputs show as NaN.
        fn out(&self, len: usize) -> Buf {
            self.bytes(&vec![0xff; len])
        }
    }

    struct Buf {
        device: Arc<PtxDevice>,
        address: CUdeviceptr,
        len: usize,
    }

    impl Buf {
        fn f(&self) -> *mut f32 {
            self.address as usize as *mut f32
        }
        fn p<T>(&self) -> *mut T {
            self.address as usize as *mut T
        }
        /// The address `bytes` in, for misaligned views.
        fn at<T>(&self, bytes: usize) -> *mut T {
            (self.address as usize + bytes) as *mut T
        }
        fn read(&self) -> Vec<u8> {
            let mut out = vec![0; self.len];
            self.device.download(&mut out, self.address, null_mut()).unwrap();
            out
        }
        fn f32s(&self) -> Vec<f32> {
            self.read().chunks_exact(4).map(|c| f32::from_le_bytes(c.try_into().unwrap())).collect()
        }
        fn u16s(&self) -> Vec<u16> {
            self.read().chunks_exact(2).map(|c| u16::from_le_bytes(c.try_into().unwrap())).collect()
        }
    }

    impl Drop for Buf {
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
        fn fs(&mut self, n: usize, scale: f32) -> Vec<f32> {
            (0..n).map(|_| self.unit() * scale).collect()
        }
    }

    fn ok(what: &str, status: i32) {
        assert_eq!(status, 0, "{what}: status");
    }

    /// `got` within `tol` of `want`, relative to `mag` (at least 1).
    fn close(what: &str, got: &[f32], want: &[f64], mag: &[f64], tol: f64) {
        assert_eq!(got.len(), want.len(), "{what}: length");
        for (i, ((&g, &w), &m)) in got.iter().zip(want).zip(mag).enumerate() {
            let err = (g as f64 - w).abs();
            assert!(err <= tol * m.max(1.0), "{what}[{i}]: got {g} want {w} err {err}");
        }
    }

    fn exact(what: &str, got: &[f32], want: &[f32]) {
        assert_eq!(got.len(), want.len(), "{what}: length");
        for (i, (g, w)) in got.iter().zip(want).enumerate() {
            assert!(g.to_bits() == w.to_bits(), "{what}[{i}]: got {g} want {w}");
        }
    }

    fn ones(n: usize) -> Vec<f64> {
        vec![1.0; n]
    }

    /// f32 to f16 bits, round to nearest even.
    fn f16(x: f32) -> u16 {
        let b = x.to_bits();
        let sign = ((b >> 16) & 0x8000) as u16;
        let exp = ((b >> 23) & 0xff) as i32;
        let man = b & 0x7f_ffff;
        if exp == 0xff {
            return sign | 0x7c00 | if man != 0 { 0x200 } else { 0 };
        }
        let e = exp - 127 + 15;
        if e >= 31 {
            return sign | 0x7c00;
        }
        let (m, shift) = if e <= 0 { (man | 0x80_0000, (14 - e) as u32) } else { (man, 13) };
        if shift > 24 {
            return sign;
        }
        let base = if e <= 0 { 0 } else { (e as u32) << 10 };
        let q = m >> shift;
        let rem = m & ((1 << shift) - 1);
        let half = 1 << (shift - 1);
        let mut v = base + q;
        if rem > half || (rem == half && (q & 1) == 1) {
            v += 1;
        }
        sign | v as u16
    }

    fn f16_to_f32(h: u16) -> f32 {
        let sign = if h & 0x8000 != 0 { -1.0 } else { 1.0 };
        let e = (h >> 10) & 31;
        let m = (h & 1023) as f32;
        sign * match e {
            0 => m * 2f32.powi(-24),
            31 => f32::INFINITY,
            _ => (1.0 + m / 1024.0) * 2f32.powi(e as i32 - 15),
        }
    }

    // ---- convolutions and im2col ------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    fn conv_ref(
        x: &[f32], w: &[f32], b: &[f32], dims: [usize; 6], k: [usize; 2], pad: [usize; 2], s: [usize; 2],
    ) -> (Vec<f64>, Vec<f64>) {
        let [iw, ih, ow, oh, ic, oc] = dims;
        let (mut out, mut mag) = (Vec::new(), Vec::new());
        for o in 0..oc {
            for y in 0..oh {
                for xo in 0..ow {
                    let (mut acc, mut m) = (b[o] as f64, (b[o] as f64).abs());
                    for c in 0..ic {
                        for ky in 0..k[1] {
                            for kx in 0..k[0] {
                                let (sy, sx) = ((y * s[1] + ky) as isize - pad[1] as isize, (xo * s[0] + kx) as isize - pad[0] as isize);
                                if sy < 0 || sx < 0 || sy >= ih as isize || sx >= iw as isize {
                                    continue;
                                }
                                let v = x[(c * ih + sy as usize) * iw + sx as usize] as f64
                                    * w[((o * ic + c) * k[1] + ky) * k[0] + kx] as f64;
                                acc += v;
                                m += v.abs();
                            }
                        }
                    }
                    out.push(acc);
                    mag.push(m);
                }
            }
        }
        (out, mag)
    }

    #[test]
    fn parity_5f2_conv_and_im2col() {
        let f = Fixture::new();
        let mut r = Rng(0x5f2c);
        // (in w, h, out w, h, ic, oc), kernel, pad, stride: 3x3 stride 1 and 2
        // (shared-tile kernels, partial channel quads and chunks), 5x5, 1x1
        // and an uneven stride (direct kernel).
        let cases: [([usize; 6], [usize; 2], [usize; 2], [usize; 2]); 5] = [
            ([37, 21, 37, 21, 11, 6], [3, 3], [1, 1], [1, 1]),
            ([41, 29, 21, 15, 5, 9], [3, 3], [1, 1], [2, 2]),
            ([19, 13, 19, 13, 3, 4], [5, 5], [2, 2], [1, 1]),
            ([17, 9, 17, 9, 7, 5], [1, 1], [0, 0], [1, 1]),
            ([23, 11, 11, 11, 3, 2], [3, 3], [1, 1], [2, 1]),
        ];
        for (i, &(dims, k, pad, s)) in cases.iter().enumerate() {
            let [iw, ih, ow, oh, ic, oc] = dims;
            let x = r.fs(ic * iw * ih, 1.0);
            let w = r.fs(oc * ic * k[0] * k[1], 0.5);
            let b = r.fs(oc, 0.5);
            let (xb, wb, bb, out) = (f.f32s(&x), f.f32s(&w), f.f32s(&b), f.out(oc * ow * oh * 4));
            let u = |v: usize| v as u32;
            let status = unsafe {
                if s == [1, 1] && (iw, ih) == (ow, oh) && i != 3 {
                    sv::conv2d_planar_f32(xb.f(), wb.f(), bb.f(), out.f(), u(iw), u(ih), u(ic), u(oc), u(k[0]), u(k[1]),
                        u(pad[0]), u(pad[1]), null_mut())
                } else {
                    sv::conv2d_planar_strided_f32(xb.f(), wb.f(), bb.f(), out.f(), u(iw), u(ih), u(ow), u(oh), u(ic),
                        u(oc), u(k[0]), u(k[1]), u(pad[0]), u(pad[1]), u(s[0]), u(s[1]), null_mut())
                }
            };
            ok("conv", status);
            let (want, mag) = conv_ref(&x, &w, &b, dims, k, pad, s);
            close(&format!("conv case {i}"), &out.f32s(), &want, &mag, 1e-5);
        }
        unsafe {
            let p = null_mut::<f32>();
            assert_eq!(sv::conv2d_planar_f32(p, p, p, p, 0, 4, 1, 1, 3, 3, 1, 1, null_mut()), 0);
            assert_eq!(sv::conv2d_planar_strided_f32(p, p, p, p, 4, 4, 2, 2, 1, 1, 3, 3, 1, 1, 0, 2, null_mut()), 1);
            assert_eq!(sv::conv2d_planar_strided_f32(p, p, p, p, 4, 4, 0, 2, 1, 1, 3, 3, 1, 1, 0, 2, null_mut()), 0);
        }
        // im2col: odd and even row counts (single and paired f16 stores).
        let (w, h, c, kw, kh) = (13usize, 7usize, 3usize, 3usize, 3usize);
        let x = r.fs(c * w * h, 2.0);
        let xb = f.f32s(&x);
        for (p0, m_chunk) in [(5usize, 41usize), (0, 64)] {
            let k_total = c * kh * kw;
            let out = f.out(m_chunk * k_total * 2);
            ok("im2col", unsafe {
                sv::im2col_planar_f32_to_f16(xb.f(), out.p(), w as u32, h as u32, kw as u32, kh as u32, 1, 1,
                    p0 as u32, m_chunk as u32, k_total as u32, null_mut())
            });
            let mut want = Vec::new();
            for col in 0..k_total {
                let (ic, ky, kx) = (col / (kh * kw), col / kw % kh, col % kw);
                for row in 0..m_chunk {
                    let p = p0 + row;
                    let (y, xo) = ((p / w + ky) as isize - 1, (p % w + kx) as isize - 1);
                    let v = if y < 0 || xo < 0 || y >= h as isize || xo >= w as isize { 0.0 } else { x[(ic * h + y as usize) * w + xo as usize] };
                    want.push(f16(v));
                }
            }
            assert_eq!(out.u16s(), want, "im2col m_chunk {m_chunk}");
        }
        assert_eq!(unsafe { sv::im2col_planar_f32_to_f16(null(), null_mut(), 4, 4, 3, 3, 1, 1, 0, 0, 9, null_mut()) }, 0);
    }

    // ---- GroupNorm ---------------------------------------------------------------

    #[test]
    fn parity_5f2_group_norm_double_single() {
        let f = Fixture::new();
        let mut r = Rng(0x5f26);
        // Odd group size (scalar path) and a multiple of four (vec4 path); a
        // large common offset makes f32 sums of squares lose the variance.
        for &(w, h, c, g) in &[(33usize, 17usize, 12usize, 4usize), (32, 16, 8, 2)] {
            let plane = w * h;
            let x: Vec<f32> = (0..c * plane).map(|_| 100.0 + r.unit() * 3.0).collect();
            let gamma = r.fs(c, 1.0);
            let beta = r.fs(c, 1.0);
            let (xb, gb, bb) = (f.f32s(&x), f.f32s(&gamma), f.f32s(&beta));
            let cpg = c / g;
            // CUDA's finish: exact sums, mean and E[x^2] rounded to f32, the
            // variance from those two in f32.
            let mut stats_want = Vec::new();
            for grp in 0..g {
                let s = &x[grp * cpg * plane..(grp + 1) * cpg * plane];
                let n = s.len() as f64;
                let mean = (s.iter().map(|&v| v as f64).sum::<f64>() / n) as f32;
                let ex2 = (s.iter().map(|&v| v as f64 * v as f64).sum::<f64>() / n) as f32;
                let var = (-mean).mul_add(mean, ex2).max(0.0);
                stats_want.extend([mean as f64, 1.0 / ((var + 1e-5) as f64).sqrt()]);
            }
            let want: Vec<f64> = (0..c * plane).map(|i| {
                let (ch, grp) = (i / plane, i / plane / cpg);
                (x[i] as f64 - stats_want[2 * grp]) * stats_want[2 * grp + 1] * gamma[ch] as f64 + beta[ch] as f64
            }).collect();
            for chunks in [0u32, 5] {
                let (stats, out) = (f.out(g * 8), f.out(c * plane * 4));
                let partials = f.out(g * chunks.max(1) as usize * 16);
                ok("group norm", unsafe {
                    if chunks == 0 {
                        sv::group_norm_planar_f32(xb.f(), gb.f(), bb.f(), stats.f(), out.f(), w as u32, h as u32,
                            c as u32, g as u32, 1e-5, null_mut())
                    } else {
                        sv::group_norm_planar_multi_f32(xb.f(), gb.f(), bb.f(), partials.p(), stats.f(), out.f(),
                            w as u32, h as u32, c as u32, g as u32, chunks, 1e-5, null_mut())
                    }
                });
                let what = format!("group norm {w}x{h}x{c}/{g} chunks {chunks}");
                let got = stats.f32s();
                for grp in 0..g {
                    let (m, inv) = (stats_want[2 * grp], stats_want[2 * grp + 1]);
                    assert!((got[2 * grp] as f64 - m).abs() <= 2e-5 * m.abs(), "{what}: mean {} want {m}", got[2 * grp]);
                    assert!((got[2 * grp + 1] as f64 - inv).abs() <= 2e-5 * inv, "{what}: inv_std {} want {inv}", got[2 * grp + 1]);
                }
                close(&what, &out.f32s(), &want, &ones(want.len()), 1e-4);
            }
        }
        unsafe {
            let p = null_mut::<f32>();
            assert_eq!(sv::group_norm_planar_f32(p, p, p, p, p, 4, 4, 6, 4, 1e-5, null_mut()), 1);
            assert_eq!(sv::group_norm_planar_f32(p, p, p, p, p, 4, 0, 6, 4, 1e-5, null_mut()), 0);
            assert_eq!(sv::group_norm_planar_multi_f32(p, p, p, null_mut(), p, p, 4, 4, 6, 4, 2, 1e-5, null_mut()), 1);
            assert_eq!(sv::group_norm_planar_multi_f32(p, p, p, null_mut(), p, p, 4, 4, 8, 4, 0, 1e-5, null_mut()), 0);
            // Partials off a 16-byte boundary are refused before any launch.
            let (q, odd) = (4096usize as *mut f32, 4104usize as *mut f64);
            assert_eq!(sv::group_norm_planar_multi_f32(q, q, q, odd, q, q, 4, 4, 8, 4, 2, 1e-5, null_mut()), 1);
        }
    }

    // ---- layout and gathers ------------------------------------------------------

    #[test]
    fn parity_5f2_layout_and_gathers() {
        let f = Fixture::new();
        let mut r = Rng(0x5f2a);
        // Upsample 2x: two inputs per thread (one group, two groups, a width
        // that is even but not a multiple of four) and one.
        for &(w, h, c) in &[(8usize, 3usize, 2usize), (6, 3, 2), (1040, 2, 1), (5, 4, 3)] {
            let x = r.fs(w * h * c, 1.0);
            let (xb, out) = (f.f32s(&x), f.out(4 * w * h * c * 4));
            ok("upsample", unsafe { sv::upsample2x_planar_f32(xb.f(), out.f(), w as u32, h as u32, c as u32, null_mut()) });
            let want: Vec<f32> = (0..4 * w * h * c).map(|i| {
                let (ch, y, xo) = (i / (4 * w * h), i / (2 * w) % (2 * h), i % (2 * w));
                x[(ch * h + y / 2) * w + xo / 2]
            }).collect();
            exact(&format!("upsample {w}x{h}"), &out.f32s(), &want);
        }
        // Pixel shuffle with bias.
        let (iw, ih, oc, s) = (5usize, 3usize, 2usize, 2usize);
        let x = r.fs(oc * s * s * iw * ih, 1.0);
        let b = r.fs(oc, 1.0);
        let (xb, bb, out) = (f.f32s(&x), f.f32s(&b), f.out(oc * iw * s * ih * s * 4));
        ok("pixel shuffle", unsafe {
            sv::pixel_shuffle_planar_f32(xb.f(), bb.f(), out.f(), iw as u32, ih as u32, oc as u32, s as u32, null_mut())
        });
        let (ow, oh) = (iw * s, ih * s);
        let want: Vec<f32> = (0..oc * ow * oh).map(|i| {
            let (c, oy, ox) = (i / (ow * oh), i / ow % oh, i % ow);
            x[((c * s + oy % s) * s + ox % s) * iw * ih + (oy / s) * iw + ox / s] + b[c]
        }).collect();
        exact("pixel shuffle", &out.f32s(), &want);
        assert_eq!(unsafe { sv::pixel_shuffle_planar_f32(null(), null(), null_mut(), 4, 4, 2, 0, null_mut()) }, 1);
        // Row gather with and without column blocks, the sentinel row, both widths.
        let (stride, rows_in) = (24usize, 6usize);
        let src = r.fs(stride * rows_in, 1.0);
        let sb = f.f32s(&src);
        let row_idx = [3u32, u32::MAX, 0, 5, 1];
        let blocks = [1u32, 0, 2, 0, 1];
        let (rb, cb) = (f.u32s(&row_idx), f.u32s(&blocks));
        for (block_cols, with_blocks) in [(8usize, true), (8, false), (6, true), (5, false)] {
            let out = f.out(row_idx.len() * block_cols * 4);
            let cbp = if with_blocks { cb.p() } else { null_mut() };
            ok("gather rows", unsafe {
                sv::gather_rows_colblock_f32(sb.f(), rb.p(), cbp, out.f(), row_idx.len() as u32, stride as u32,
                    block_cols as u32, null_mut())
            });
            let want: Vec<f32> = (0..row_idx.len() * block_cols).map(|i| {
                let (o, j) = (i / block_cols, i % block_cols);
                let blk = if with_blocks { blocks[o] as usize } else { 0 };
                if row_idx[o] == u32::MAX { 0.0 } else { src[row_idx[o] as usize * stride + blk * block_cols + j] }
            }).collect();
            exact(&format!("gather rows {block_cols} {with_blocks}"), &out.f32s(), &want);
        }
        // Column gather, vec4 and scalar.
        for out_cols in [8usize, 7] {
            let (rows, src_cols) = (3usize, 11usize);
            let src = r.fs(rows * src_cols, 1.0);
            let idx: Vec<u32> = (0..out_cols).map(|j| ((j * 7 + 3) % src_cols) as u32).collect();
            let (sb, ib, out) = (f.f32s(&src), f.u32s(&idx), f.out(rows * out_cols * 4));
            ok("gather cols", unsafe {
                sv::gather_cols_f32(sb.f(), ib.p(), out.f(), rows as u32, src_cols as u32, out_cols as u32, null_mut())
            });
            let want: Vec<f32> = (0..rows * out_cols).map(|i| src[i / out_cols * src_cols + idx[i % out_cols] as usize]).collect();
            exact(&format!("gather cols {out_cols}"), &out.f32s(), &want);
        }
        // gather27: channel quads, pairs and singles; absent neighbours.
        for ci in [8usize, 6, 3] {
            let (n_total, rows, row0) = (10usize, 4usize, 3usize);
            let src = r.fs(n_total * ci, 4.0);
            let nbr: Vec<u32> = (0..27 * n_total).map(|i| if i % 5 == 0 { u32::MAX } else { (i * 7 % n_total) as u32 }).collect();
            let (sb, nb, out) = (f.f32s(&src), f.u32s(&nbr), f.out(rows * 27 * ci * 2));
            ok("gather27", unsafe {
                sv::gather27_f16(sb.f(), nb.p(), out.p(), row0 as u32, rows as u32, n_total as u32, ci as u32, null_mut())
            });
            let want: Vec<u16> = (0..rows * 27 * ci).map(|i| {
                let (row, tap, c) = (i / (27 * ci), i / ci % 27, i % ci);
                let n = nbr[tap * n_total + row0 + row];
                if n == u32::MAX { 0 } else { f16(src[n as usize * ci + c]) }
            }).collect();
            assert_eq!(out.u16s(), want, "gather27 ci {ci}");
        }
        // Beam cache reorder + append, vec4 and scalar.
        for cols in [8usize, 5] {
            let (prior_seq, beams) = (3usize, 4usize);
            let prior = r.fs(beams * prior_seq * cols, 1.0);
            let step = r.fs(beams * cols, 1.0);
            let parents = [2u32, 0, 0, 3];
            let (pb, stb, pa, out) = (f.f32s(&prior), f.f32s(&step), f.u32s(&parents), f.out(beams * (prior_seq + 1) * cols * 4));
            ok("beam", unsafe {
                sv::beam_cache_reorder_append_f32(pb.f(), stb.f(), pa.p(), out.f(), prior_seq as u32, beams as u32,
                    cols as u32, null_mut())
            });
            let want: Vec<f32> = (0..beams * (prior_seq + 1) * cols).map(|i| {
                let (b, pos, c) = (i / ((prior_seq + 1) * cols), i / cols % (prior_seq + 1), i % cols);
                if pos < prior_seq { prior[(parents[b] as usize * prior_seq + pos) * cols + c] } else { step[b * cols + c] }
            }).collect();
            exact(&format!("beam {cols}"), &out.f32s(), &want);
        }
    }

    // ---- RealESRGAN ----------------------------------------------------------------

    #[test]
    fn parity_5f2_realesrgan() {
        let f = Fixture::new();
        let mut r = Rng(0x5f2e);
        let leaky = |v: f32, s: f32| if v > 0.0 { v } else { v * s };
        for n in [1024usize, 1023] {
            let x = r.fs(n, 2.0);
            let d = r.fs(n, 2.0);
            let (xb, db, out) = (f.f32s(&x), f.f32s(&d), f.out(n * 4));
            ok("lrelu", unsafe { sv::realesrgan_lrelu_f32(xb.f(), out.f(), n, 0.2, null_mut()) });
            exact("lrelu", &out.f32s(), &x.iter().map(|&v| leaky(v, 0.2)).collect::<Vec<_>>());
            ok("scale add", unsafe { sv::realesrgan_scale_add_f32(xb.f(), db.f(), out.f(), n, 0.25, null_mut()) });
            exact("scale add", &out.f32s(), &x.iter().zip(&d).map(|(&a, &b)| 0.25f32.mul_add(b, a)).collect::<Vec<_>>());
        }
        // Bias + LeakyReLU in place, a partial last channel; `64 * 2 + 7` has planes of
        // whole vec4s but a count that is none. The nine values past `n` stay as they were.
        for (plane, n) in [(64usize, 64usize * 3), (30, 30 * 2 + 7), (64, 64 * 2 + 7)] {
            let channels = n.div_ceil(plane);
            let bias = r.fs(channels, 1.0);
            let x = r.fs(n + 9, 2.0);
            let want: Vec<f32> = (0..n + 9).map(|i| if i < n { leaky(x[i] + bias[i / plane], 0.1) } else { x[i] }).collect();
            let (data, bb) = (f.f32s(&x), f.f32s(&bias));
            ok("bias lrelu f32", unsafe { sv::realesrgan_bias_lrelu_f32(data.f(), bb.f(), plane, n, 0.1, null_mut()) });
            exact(&format!("bias lrelu f32 plane {plane} n {n}"), &data.f32s(), &want);
            let x16: Vec<u16> = x.iter().map(|&v| f16(v)).collect();
            let want16: Vec<u16> =
                (0..n + 9).map(|i| if i < n { f16(leaky(f16_to_f32(x16[i]) + bias[i / plane], 0.1)) } else { x16[i] }).collect();
            let data16 = f.u16s(&x16);
            ok("bias lrelu f16", unsafe { sv::realesrgan_bias_lrelu_f16(data16.p(), bb.f(), plane, n, 0.1, null_mut()) });
            assert_eq!(data16.u16s(), want16, "bias lrelu f16 plane {plane} n {n}");
        }
        // Spine: f32 delta with bias and an f16 mirror; f16 delta alone. The outputs
        // have nine values past `n`, which stay unwritten (0xff bytes).
        for (plane, n) in [(32usize, 32usize * 3), (64, 64 * 2 + 7)] {
            let base = r.fs(n, 1.0);
            let d32 = r.fs(n, 1.0);
            let d16: Vec<u16> = r.fs(n, 1.0).iter().map(|&v| f16(v)).collect();
            let bias = r.fs(n.div_ceil(plane), 0.5);
            let (bb, d32b, d16b, biasb) = (f.f32s(&base), f.f32s(&d32), f.u16s(&d16), f.f32s(&bias));
            for half in [false, true] {
                let what = format!("spine half {half} plane {plane} n {n}");
                let (o32, o16) = (f.out((n + 9) * 4), f.out((n + 9) * 2));
                ok("spine", unsafe {
                    if half {
                        sv::realesrgan_spine_axpb(bb.f(), null(), d16b.p(), null(), o32.f(), null_mut(), plane, n, 0.5, null_mut())
                    } else {
                        sv::realesrgan_spine_axpb(bb.f(), d32b.f(), null(), biasb.f(), o32.f(), o16.p(), plane, n, 0.5, null_mut())
                    }
                });
                let want: Vec<f32> = (0..n).map(|i| {
                    let d = if half { f16_to_f32(d16[i]) } else { d32[i] + bias[i / plane] };
                    0.5f32.mul_add(d, base[i])
                }).collect();
                let (got, got16) = (o32.f32s(), o16.u16s());
                close(&what, &got[..n], &want.iter().map(|&v| v as f64).collect::<Vec<_>>(), &ones(n), 1e-6);
                assert!(got[n..].iter().all(|v| v.to_bits() == u32::MAX), "{what}: wrote past n");
                if !half {
                    assert_eq!(got16[..n], got[..n].iter().map(|&v| f16(v)).collect::<Vec<_>>(), "{what}: f16 mirror");
                }
                assert!(got16[n..].iter().all(|&v| v == u16::MAX), "{what}: f16 wrote past n");
            }
        }
        // Quantize: halfway values round away from zero, both widths.
        for plane in [16usize, 13] {
            let mut x = r.fs(3 * plane, 0.7);
            x.iter_mut().for_each(|v| *v += 0.4);
            x[0] = 0.5 / 255.0 * 3.0;
            x[1] = 127.5 / 255.0;
            x[2] = -0.2;
            x[3] = 1.3;
            let (xb, out) = (f.f32s(&x), f.out(3 * plane));
            ok("quantize", unsafe { sv::realesrgan_quantize_rgb8_f32(xb.f(), out.p(), plane, null_mut()) });
            let want: Vec<u8> = (0..3 * plane).map(|i| (x[(i % 3) * plane + i / 3].clamp(0.0, 1.0) * 255.0).round() as u8).collect();
            assert_eq!(out.read(), want, "quantize plane {plane}");
        }
        assert_eq!(unsafe { sv::realesrgan_lrelu_f32(null(), null_mut(), 0, 0.2, null_mut()) }, 0);
    }

    // ---- BiRefNet ------------------------------------------------------------------

    #[test]
    fn parity_5f2_birefnet() {
        let f = Fixture::new();
        let mut r = Rng(0x5f2b);
        let x = r.fs(1001, 1.0);
        let (xb, out) = (f.f32s(&x), f.out(1001 * 4));
        ok("relu", unsafe { sv::birefnet_relu_f32(xb.f(), out.f(), 1001, null_mut()) });
        exact("relu", &out.f32s(), &x.iter().map(|&v| v.max(0.0)).collect::<Vec<_>>());
        // Resize, half-pixel and align-corners, four outputs per thread and one.
        let (iw, ih, oh, c) = (7usize, 5usize, 9usize, 2usize);
        let x = r.fs(iw * ih * c, 1.0);
        let xb = f.f32s(&x);
        for (ow, align) in [(12usize, 0u32), (12, 1), (11, 0), (11, 1)] {
            let out = f.out(ow * oh * c * 4);
            ok("resize", unsafe {
                sv::birefnet_resize_bilinear_f32(xb.f(), out.f(), iw as u32, ih as u32, ow as u32, oh as u32, c as u32, align, null_mut())
            });
            let src = |o: usize, i: usize, n: usize| -> f64 {
                if align != 0 { o as f64 * (i - 1) as f64 / (n - 1) as f64 } else { ((o as f64 + 0.5) * i as f64 / n as f64 - 0.5).max(0.0) }
            };
            let want: Vec<f64> = (0..ow * oh * c).map(|i| {
                let (ch, oy, ox) = (i / (ow * oh), i / ow % oh, i % ow);
                let (fy, fx) = (src(oy, ih, oh), src(ox, iw, ow));
                let (y0, x0) = ((fy.floor() as usize).min(ih - 1), (fx.floor() as usize).min(iw - 1));
                let (y1, x1) = ((y0 + 1).min(ih - 1), (x0 + 1).min(iw - 1));
                let (ly, lx) = (fy - y0 as f64, fx - x0 as f64);
                let v = |y: usize, xx: usize| x[(ch * ih + y) * iw + xx] as f64;
                let top = v(y0, x0) * (1.0 - lx) + v(y0, x1) * lx;
                let bottom = v(y1, x0) * (1.0 - lx) + v(y1, x1) * lx;
                top * (1.0 - ly) + bottom * ly
            }).collect();
            close(&format!("resize {ow} align {align}"), &out.f32s(), &want, &ones(want.len()), 2e-6);
        }
        assert_eq!(unsafe { sv::birefnet_resize_bilinear_f32(null(), null_mut(), 4, 4, 0, 4, 1, 0, null_mut()) }, 1);
        // Tokens to planar (partial tiles).
        let (tokens, channels) = (45usize, 37usize);
        let x = r.fs(tokens * channels, 1.0);
        let (xb, out) = (f.f32s(&x), f.out(tokens * channels * 4));
        ok("tokens", unsafe { sv::birefnet_tokens_to_planar_f32(xb.f(), out.f(), tokens as u32, channels as u32, null_mut()) });
        let want: Vec<f32> = (0..tokens * channels).map(|i| x[(i % tokens) * channels + i / tokens]).collect();
        exact("tokens to planar", &out.f32s(), &want);
        // Image to patches.
        let (iw, ih, ow, oh, c) = (8usize, 6usize, 4usize, 3usize, 2usize);
        let x = r.fs(iw * ih * c, 1.0);
        let (xb, out) = (f.f32s(&x), f.out(iw * ih * c * 4));
        ok("patches", unsafe {
            sv::birefnet_image_to_patches_f32(xb.f(), out.f(), iw as u32, ih as u32, ow as u32, oh as u32, c as u32, null_mut())
        });
        let (hg, wg) = (ih / oh, iw / ow);
        let want: Vec<f32> = (0..iw * ih * c).map(|i| {
            let (oc, y, xo) = (i / (ow * oh), i / ow % oh, i % ow);
            let (ch, patch) = (oc / (hg * wg), oc % (hg * wg));
            x[ch * iw * ih + ((patch / wg) * oh + y) * iw + (patch % wg) * ow + xo]
        }).collect();
        exact("image to patches", &out.f32s(), &want);
        assert_eq!(unsafe { sv::birefnet_image_to_patches_f32(null(), null_mut(), 8, 6, 3, 3, 1, null_mut()) }, 1);
        // Global average pool, broadcast and the sigmoid mask.
        for plane in [64usize, 61] {
            let c = 3usize;
            let x = r.fs(plane * c, 2.0);
            let logits = r.fs(plane, 6.0);
            let (xb, lb, pooled, out) = (f.f32s(&x), f.f32s(&logits), f.out(c * 4), f.out(plane * c * 4));
            ok("gap", unsafe { sv::birefnet_global_avg_pool_f32(xb.f(), pooled.f(), plane as u32, c as u32, null_mut()) });
            let want: Vec<f64> = (0..c).map(|ch| x[ch * plane..(ch + 1) * plane].iter().map(|&v| v as f64).sum::<f64>() / plane as f64).collect();
            close("global avg pool", &pooled.f32s(), &want, &ones(c), 1e-6);
            ok("broadcast", unsafe { sv::birefnet_broadcast_f32(xb.f(), out.f(), plane as u32, c as u32, null_mut()) });
            exact("broadcast", &out.f32s(), &(0..plane * c).map(|i| x[i / plane]).collect::<Vec<_>>());
            ok("mul sigmoid", unsafe { sv::birefnet_mul_sigmoid_mask_f32(xb.f(), lb.f(), out.f(), plane as u32, c as u32, null_mut()) });
            let want: Vec<f64> = (0..plane * c).map(|i| x[i] as f64 / (1.0 + (-(logits[i % plane] as f64)).exp())).collect();
            close("mul sigmoid", &out.f32s(), &want, &ones(want.len()), 1e-6);
        }
        assert_eq!(unsafe { sv::birefnet_global_avg_pool_f32(null(), null_mut(), 0, 3, null_mut()) }, 1);
        // Deformable im2col: an even chunk (paired f16 stores) and an odd one.
        let (w, h, c, k, pad, p0) = (9usize, 7usize, 2usize, 3usize, 1usize, 4usize);
        let x = r.fs(w * h * c, 1.0);
        let offsets = r.fs(2 * k * k * w * h, 2.5);
        let modulator = r.fs(k * k * w * h, 3.0);
        for m in [50usize, 49] {
            let (xb, ob, mb, out) = (f.f32s(&x), f.f32s(&offsets), f.f32s(&modulator), f.out(m * c * k * k * 2));
            ok("deform", unsafe {
                sv::birefnet_deform_im2col_f32_to_f16(xb.f(), ob.f(), mb.f(), out.p(), w as u32, h as u32, c as u32,
                    k as u32, pad as u32, p0 as u32, m as u32, null_mut())
            });
            let plane = w * h;
            let mut want = Vec::new();
            for col in 0..c * k * k {
                let (ch, tap) = (col / (k * k), col % (k * k));
                for row in 0..m {
                    let p = p0 + row;
                    let sy = (p / w + tap / k) as f64 - pad as f64 + offsets[2 * tap * plane + p] as f64;
                    let sx = (p % w + tap % k) as f64 - pad as f64 + offsets[(2 * tap + 1) * plane + p] as f64;
                    let mask = 2.0 / (1.0 + (-(modulator[tap * plane + p] as f64)).exp());
                    let v = if sy <= -1.0 || sy >= h as f64 || sx <= -1.0 || sx >= w as f64 {
                        0.0
                    } else {
                        let (y0, x0) = (sy.floor(), sx.floor());
                        let (ly, lx) = (sy - y0, sx - x0);
                        let at = |y: f64, xx: f64| {
                            if y < 0.0 || xx < 0.0 || y >= h as f64 || xx >= w as f64 { 0.0 } else { x[ch * plane + y as usize * w + xx as usize] as f64 }
                        };
                        (1.0 - ly) * (1.0 - lx) * at(y0, x0) + (1.0 - ly) * lx * at(y0, x0 + 1.0)
                            + ly * (1.0 - lx) * at(y0 + 1.0, x0) + ly * lx * at(y0 + 1.0, x0 + 1.0)
                    };
                    want.push(v * mask);
                }
            }
            let got: Vec<f32> = out.u16s().iter().map(|&h| f16_to_f32(h)).collect();
            close(&format!("deform im2col {m}"), &got, &want, &ones(want.len()), 2e-3);
        }
        assert_eq!(unsafe { sv::birefnet_deform_im2col_f32_to_f16(null(), null(), null(), null_mut(), 4, 4, 1, 0, 1, 0, 4, null_mut()) }, 1);
        // Swin window attention: regions, a misaligned key view (scalar keys) and 144 tokens.
        for (windows, heads, wt, regions, misaligned) in [(2usize, 2usize, 49usize, true, false), (1, 1, 144, false, true)] {
            let hidden = heads * 32;
            let n = windows * wt * hidden;
            let q = r.fs(n, 1.0);
            let kk = r.fs(n + 1, 1.0);
            let v = r.fs(n, 1.0);
            let bias = r.fs(heads * wt * wt, 1.0);
            let reg: Vec<u32> = (0..windows * wt).map(|i| (i % 3) as u32).collect();
            let (qb, kb, vb, bb, rb, out) = (f.f32s(&q), f.f32s(&kk), f.f32s(&v), f.f32s(&bias), f.u32s(&reg), f.out(n * 4));
            let kp: *mut f32 = if misaligned { kb.at(4) } else { kb.f() };
            let kref = if misaligned { &kk[1..] } else { &kk[..n] };
            let rp: *mut u32 = if regions { rb.p() } else { null_mut() };
            ok("swin", unsafe {
                sv::birefnet_swin_attention_f32(qb.f(), kp, vb.f(), bb.f(), rp, out.f(), windows as u32, heads as u32,
                    wt as u32, 32, 0.17, null_mut())
            });
            let mut want = vec![0.0f64; n];
            for win in 0..windows {
                for hd in 0..heads {
                    for qi in 0..wt {
                        let qrow = win * wt + qi;
                        let scores: Vec<f64> = (0..wt).map(|ki| {
                            let krow = win * wt + ki;
                            let dot: f64 = (0..32).map(|d| q[qrow * hidden + hd * 32 + d] as f64 * kref[krow * hidden + hd * 32 + d] as f64).sum();
                            let mut s = dot * 0.17f32 as f64 + bias[(hd * wt + qi) * wt + ki] as f64;
                            if regions && reg[qrow] != reg[krow] {
                                s -= 100.0;
                            }
                            s
                        }).collect();
                        let mx = scores.iter().cloned().fold(f64::MIN, f64::max);
                        let e: Vec<f64> = scores.iter().map(|s| (s - mx).exp()).collect();
                        let sum: f64 = e.iter().sum();
                        for d in 0..32 {
                            want[qrow * hidden + hd * 32 + d] = (0..wt).map(|ki| e[ki] / sum * v[(win * wt + ki) * hidden + hd * 32 + d] as f64).sum();
                        }
                    }
                }
            }
            close(&format!("swin wt {wt}"), &out.f32s(), &want, &ones(n), 1e-4);
        }
        unsafe {
            let (p, o) = (null::<f32>(), null_mut::<f32>());
            assert_eq!(sv::birefnet_swin_attention_f32(p, p, p, p, null(), o, 1, 1, 49, 64, 1.0, null_mut()), 1);
            assert_eq!(sv::birefnet_swin_attention_f32(p, p, p, p, null(), o, 1, 1, 145, 32, 1.0, null_mut()), 1);
        }
    }

    // ---- SAM3, relative position bias, softcap and softmax ---------------------------

    fn softmax_ref(x: &[f32], allowed: impl Fn(usize) -> bool) -> Vec<f64> {
        let mx = (0..x.len()).filter(|&k| allowed(k)).map(|k| x[k] as f64).fold(f64::MIN, f64::max);
        let e: Vec<f64> = (0..x.len()).map(|k| if allowed(k) { (x[k] as f64 - mx).exp() } else { 0.0 }).collect();
        let s: f64 = e.iter().sum();
        e.iter().map(|v| v / s).collect()
    }

    #[test]
    fn parity_5f2_sam3_rpb_softmax() {
        let f = Fixture::new();
        let mut r = Rng(0x5f2d);
        let queries = 5usize;
        let boxes: Vec<f32> = r.fs(queries * 4, 0.45).iter().map(|v| v + 0.5).collect();
        let bb = f.f32s(&boxes);
        // Sine embedding.
        let half = 64usize;
        let out = f.out(queries * 4 * half * 4);
        ok("sine", unsafe { sv::sam3_sine_embed_f32(bb.f(), out.f(), queries as u32, half as u32, null_mut()) });
        let want: Vec<f64> = (0..queries * 4 * half).map(|i| {
            let (qc, j) = (i / half, i % half);
            let raw = boxes[qc] as f64 * std::f64::consts::TAU / 10000f64.powf((j / 2 * 2) as f64 / half as f64);
            if j % 2 == 0 { raw.sin() } else { raw.cos() }
        }).collect();
        close("sine embed", &out.f32s(), &want, &ones(want.len()), 2e-6);
        assert_eq!(unsafe { sv::sam3_sine_embed_f32(null(), null_mut(), 1, 63, null_mut()) }, 1);
        // Axial RPB inputs.
        let (w, h) = (9usize, 6usize);
        let (dx, dy) = (f.out(queries * w * 8), f.out(queries * h * 8));
        ok("rpb axial", unsafe { sv::sam3_rpb_axial_f32(bb.f(), dx.f(), dy.f(), queries as u32, w as u32, h as u32, null_mut()) });
        let scale = |d: f64| d.signum() * (d.abs() * 8.0 + 1.0).log2() / 3.0;
        let axis = |n: usize, coord: usize| -> Vec<f64> {
            (0..queries * n * 2).map(|i| {
                let (q, t, edge) = (i / (n * 2), i / 2 % n, i % 2);
                let (c, s) = (boxes[q * 4 + coord] as f64, boxes[q * 4 + coord + 2] as f64);
                let t = (t as f32 / n as f32) as f64;
                scale(t - if edge == 0 { c - 0.5 * s } else { c + 0.5 * s })
            }).collect()
        };
        close("rpb axial dx", &dx.f32s(), &axis(w, 0), &ones(queries * w * 2), 2e-6);
        close("rpb axial dy", &dy.f32s(), &axis(h, 1), &ones(queries * h * 2), 2e-6);
        // Box refinement.
        let mut refb = boxes.clone();
        refb[0] = 0.0;
        refb[1] = 1.0;
        let delta = r.fs(queries * 4, 2.0);
        let (rb, db, out) = (f.f32s(&refb), f.f32s(&delta), f.out(queries * 16));
        ok("refine", unsafe { sv::sam3_refine_boxes_f32(rb.f(), db.f(), out.f(), (queries * 4) as u32, null_mut()) });
        let want: Vec<f64> = (0..queries * 4).map(|i| {
            let x = (refb[i] as f64).clamp(1e-6, 1.0 - 1e-6);
            let z = (x / ((1.0 - x) + 1e-6) + 1e-6).ln() + delta[i] as f64;
            1.0 / (1.0 + (-z).exp())
        }).collect();
        close("refine boxes", &out.f32s(), &want, &ones(want.len()), 2e-6);
        // RPB expand: q_out 0 is zero.
        let (heads, ph, pw) = (2usize, 3usize, 4usize);
        let ry = r.fs(queries * ph * heads, 1.0);
        let rx = r.fs(queries * pw * heads, 1.0);
        let (ryb, rxb, out) = (f.f32s(&ry), f.f32s(&rx), f.out(heads * (queries + 1) * ph * pw * 4));
        ok("rpb expand", unsafe {
            sv::rpb_expand_f32(ryb.f(), rxb.f(), out.f(), queries as u32, ph as u32, pw as u32, heads as u32, null_mut())
        });
        let want: Vec<f32> = (0..heads * (queries + 1) * ph * pw).map(|i| {
            let (hd, qo, pix) = (i / ((queries + 1) * ph * pw), i / (ph * pw) % (queries + 1), i % (ph * pw));
            if qo == 0 { 0.0 } else { ry[((qo - 1) * ph + pix / pw) * heads + hd] + rx[((qo - 1) * pw + pix % pw) * heads + hd] }
        }).collect();
        exact("rpb expand", &out.f32s(), &want);
        // Softcap with and without the key mask, both widths.
        for cols in [64usize, 61] {
            let rows = 3usize;
            let s = r.fs(rows * cols, 60.0);
            let m = r.fs(cols, 1.0);
            let (sb, mb) = (f.f32s(&s), f.f32s(&m));
            for masked in [true, false] {
                let sc = f.f32s(&s);
                let mp: *mut f32 = if masked { mb.f() } else { null_mut() };
                ok("softcap", unsafe { sv::softcap_addmask_f32(sc.f(), mp, rows as u32, cols as u32, 30.0, null_mut()) });
                let want: Vec<f64> = (0..rows * cols).map(|i| {
                    30.0 * (s[i] as f64 / 30.0).tanh() + if masked { m[i % cols] as f64 } else { 0.0 }
                }).collect();
                close(&format!("softcap {cols} {masked}"), &sc.f32s(), &want, &ones(want.len()), 2e-5);
            }
            drop(sb);
        }
        // Softmax: rows cached in 1 to 4 register slots at both widths, a streamed row, the
        // motion/text mask and a sliding window.
        let stride_pad = 3usize;
        for (seq, mode) in [(200usize, 0u32), (700, 0), (1000, 0), (1500, 0), (3500, 0), (5000, 0), (300, 1), (1100, 2)] {
            let rows = 4usize;
            let stride = seq + stride_pad;
            let x = r.fs(rows * stride, 8.0);
            let (xb, out) = (f.f32s(&x), f.out(rows * stride * 4));
            let (mt, band) = (seq / 3, 7usize);
            ok("softmax", unsafe {
                match mode {
                    0 => sv::softmax_rows_precise_f32(xb.f(), out.f(), rows as u32, stride as u32, seq as u32, null_mut()),
                    1 => sv::softmax_rows_motion_text_f32(xb.f(), out.f(), rows as u32, stride as u32, seq as u32, mt as u32,
                        band as u32, null_mut()),
                    _ => sv::softmax_rows_sliding_f32(xb.f(), out.f(), rows as u32, stride as u32, seq as u32, band as u32, null_mut()),
                }
            });
            let got = out.f32s();
            for row in 0..rows {
                let query = row % seq;
                let allowed = |k: usize| match mode {
                    1 if query < mt => k >= mt || (k + band >= query && k <= query + band),
                    1 => k >= mt,
                    2 => k + band >= query && k <= query + band,
                    _ => true,
                };
                let want = softmax_ref(&x[row * stride..row * stride + seq], allowed);
                close(&format!("softmax seq {seq} mode {mode} row {row}"), &got[row * stride..row * stride + seq], &want,
                    &ones(seq), 1e-6);
            }
        }
        unsafe {
            let (p, o, s) = (null::<f32>(), null_mut::<f32>(), null_mut());
            assert_eq!(sv::softmax_rows_motion_text_f32(p, o, 2, 8, 8, 8, 1, s), 1);
            assert_eq!(sv::softmax_rows_motion_text_f32(p, o, 2, 8, 8, 0, 1, s), 1);
            assert_eq!(sv::softmax_rows_precise_f32(p, o, 0, 8, 8, s), 0);
            assert_eq!(sv::sam3_refine_boxes_f32(p, p, o, 0, s), 1);
            assert_eq!(sv::sam3_rpb_axial_f32(p, o, o, 1, 0, 4, s), 1);
            assert_eq!(sv::softcap_addmask_f32(o, p, 0, 8, 1.0, s), 0);
        }
    }

    // ---- CUDA graph capture ---------------------------------------------------------

    /// Preload, then (with the CUDA runtime linked) a capture of preloaded
    /// launches replays to the eager results.
    #[test]
    fn parity_5f2_graph_capture_after_preload() {
        let f = Fixture::new();
        sv::preload_diff_vision(0).unwrap();
        #[cfg(makepad_ai_cuda_kernels)]
        capture_replays_eager(&f);
        #[cfg(not(makepad_ai_cuda_kernels))]
        drop(f);
    }

    #[cfg(makepad_ai_cuda_kernels)]
    fn capture_replays_eager(f: &Fixture) {
        use makepad_ai_cuda::driver;
        let mut r = Rng(0x5f2f);
        let (rows, seq) = (8usize, 700usize);
        let x = r.fs(rows * seq, 4.0);
        let (xb, direct, captured) = (f.f32s(&x), f.out(rows * seq * 4), f.out(rows * seq * 4));
        let (w, h, c, g) = (16usize, 8usize, 4usize, 2usize);
        let img = r.fs(w * h * c, 1.0);
        let gamma = r.fs(c, 1.0);
        let beta = r.fs(c, 1.0);
        let (ib, gb, bb, stats, partials) = (f.f32s(&img), f.f32s(&gamma), f.f32s(&beta), f.out(g * 8), f.out(g * 3 * 16));
        let (gn_direct, gn_captured) = (f.out(w * h * c * 4), f.out(w * h * c * 4));
        let stream = driver::create_non_blocking_stream().unwrap();
        let run = |probs: &Buf, normed: &Buf| unsafe {
            ok("softmax", sv::softmax_rows_precise_f32(xb.f(), probs.f(), rows as u32, seq as u32, seq as u32, stream));
            ok("gn", sv::group_norm_planar_multi_f32(ib.f(), gb.f(), bb.f(), partials.p(), stats.f(), normed.f(), w as u32,
                h as u32, c as u32, g as u32, 3, 1e-5, stream));
        };
        run(&direct, &gn_direct);
        driver::synchronize_stream(stream).unwrap();
        driver::begin_stream_capture(stream, driver::CUDA_STREAM_CAPTURE_MODE_THREAD_LOCAL).unwrap();
        run(&captured, &gn_captured);
        let graph = driver::end_stream_capture(stream).unwrap().instantiate().unwrap();
        graph.launch(stream).unwrap();
        driver::synchronize_stream(stream).unwrap();
        exact("captured softmax", &captured.f32s(), &direct.f32s());
        exact("captured group norm", &gn_captured.f32s(), &gn_direct.f32s());
        drop(graph);
        driver::destroy_stream(stream).unwrap();
    }

    /// The CUDA runtime entry points over the Driver API (`driver_rt`), each checked
    /// by a result only a working call gives.
    #[cfg(makepad_ai_cuda_kernels)]
    #[test]
    fn driver_rt_roundtrip() {
        use makepad_ai_cuda::driver::*;
        use std::ffi::{c_void, CStr};
        let f = Fixture::new();
        sv::preload_diff_vision(0).unwrap();
        let leaky = |v: f32| if v > 0.0 { v } else { v * 0.2 };
        let floats = 1 << 14;
        let n = floats * 4;
        let values = |round: usize| -> Vec<f32> { (0..floats).map(|i| (i as f32 - 100.0) * (round + 1) as f32).collect() };
        let bytes_of = |v: &[f32]| -> Vec<u8> { v.iter().flat_map(|x| x.to_le_bytes()).collect() };
        let f32s_of = |b: &[u8]| -> Vec<f32> { b.chunks_exact(4).map(|c| f32::from_le_bytes(c.try_into().unwrap())).collect() };
        unsafe {
            // Device queries.
            let (mut count, mut device) = (0, -1);
            assert_eq!(cudaGetDeviceCount(&mut count), 0);
            assert!(count >= 1, "{count} devices");
            assert_eq!(cudaGetDevice(&mut device), 0);
            assert_eq!(device, 0);
            assert_eq!(cudaSetDevice(count), 101, "a device past the last is cudaErrorInvalidDevice");
            assert_eq!(cudaSetDevice(0), 0);
            let (mut free, mut total) = (0, 0);
            assert_eq!(cudaMemGetInfo(&mut free, &mut total), 0);
            assert!(free > 0 && free <= total, "free {free} of {total}");
            assert!(!CStr::from_ptr(cudaGetErrorString(2)).to_bytes().is_empty());
            assert!(!cudaGetErrorString(123_456).is_null());

            // The runtime's lenient edges, and error code 1.
            let mut p = 8usize as *mut c_void;
            assert_eq!(cudaMalloc(&mut p, 0), 0, "malloc(0)");
            assert!(p.is_null(), "malloc(0) gives null");
            assert_eq!(cudaFree(null_mut()), 0, "free(null)");
            assert_eq!(cudaFreeHost(null_mut()), 0, "free_host(null)");
            assert_eq!(cudaMalloc(null_mut(), 16), 1, "malloc into a null pointer");
            assert_eq!(cudaMemcpy(p, p, 16, 9), 1, "an unknown copy kind");
            assert_eq!(cudaMemcpyAsync(p, p, 0, 1, null_mut()), 0, "a copy of nothing");
            assert_eq!(cudaMemsetAsync(p, 0, 0, null_mut()), 0, "a fill of nothing");

            // Pageable host -> device -> device -> host on a non-blocking stream.
            let host = bytes_of(&values(0));
            let mut back = vec![0u8; n];
            let (mut a, mut b, mut stream) = (null_mut(), null_mut(), null_mut());
            assert_eq!(cudaMalloc(&mut a, n), 0);
            assert_eq!(cudaMalloc(&mut b, n), 0);
            assert_eq!(cudaStreamCreateWithFlags(&mut stream, CUDA_STREAM_NON_BLOCKING), 0);
            assert_eq!(cudaMemcpyAsync(a, host.as_ptr().cast(), n, CUDA_MEMCPY_HOST_TO_DEVICE, stream), 0);
            assert_eq!(cudaMemcpyAsync(b, a, n, 3, stream), 0);
            assert_eq!(cudaMemcpyAsync(back.as_mut_ptr().cast(), b, n, CUDA_MEMCPY_DEVICE_TO_HOST, stream), 0);
            assert_eq!(cudaStreamSynchronize(stream), 0);
            assert!(back == host, "pageable async round trip");

            // Fill, then the blocking copies (and a host-to-host one).
            assert_eq!(cudaMemsetAsync(a, 0x5a, n, stream), 0);
            assert_eq!(cudaStreamSynchronize(stream), 0);
            assert_eq!(cudaMemcpy(back.as_mut_ptr().cast(), a, n, CUDA_MEMCPY_DEVICE_TO_HOST), 0);
            assert!(back.iter().all(|&v| v == 0x5a), "memset");
            assert_eq!(cudaMemcpy(a, host.as_ptr().cast(), n, CUDA_MEMCPY_HOST_TO_DEVICE), 0);
            assert_eq!(cudaMemcpy(b, a, n, 3), 0);
            assert_eq!(cudaDeviceSynchronize(), 0);
            let mut second = vec![0u8; n];
            assert_eq!(cudaMemcpy(back.as_mut_ptr().cast(), b, n, CUDA_MEMCPY_DEVICE_TO_HOST), 0);
            assert_eq!(cudaMemcpy(second.as_mut_ptr().cast(), back.as_ptr().cast(), n, 0), 0);
            assert!(second == host, "blocking round trip");

            // Pinned and mapped host memory.
            let (mut pinned, mut mapped, mut mapped_device) = (null_mut(), null_mut(), null_mut());
            assert_eq!(cudaHostAlloc(&mut pinned, n, 0), 0);
            assert_eq!(cudaHostAlloc(&mut mapped, 4096, CUDA_HOST_ALLOC_MAPPED), 0);
            assert_eq!(cudaHostGetDevicePointer(&mut mapped_device, mapped, 0), 0);
            assert!(!mapped_device.is_null());
            assert_eq!(cudaFreeHost(mapped), 0);

            // A blocking call inside a capture is error 900, and the capture is lost.
            let mut graph = null_mut();
            assert_eq!(cudaStreamBeginCapture(stream, CUDA_STREAM_CAPTURE_MODE_THREAD_LOCAL), 0);
            assert_eq!(cudaStreamSynchronize(stream), 900, "synchronize inside a capture");
            assert_eq!(cudaStreamEndCapture(stream, &mut graph), 901, "the end of a capture that call invalidated");
            assert!(graph.is_null());

            // Capture a pinned copy and one Splash launch; each replay runs both.
            let mut exec = null_mut();
            assert_eq!(cudaStreamBeginCapture(stream, CUDA_STREAM_CAPTURE_MODE_THREAD_LOCAL), 0);
            assert_eq!(cudaMemcpyAsync(a, pinned, n, CUDA_MEMCPY_HOST_TO_DEVICE, stream), 0);
            ok("captured lrelu", sv::realesrgan_lrelu_f32(a.cast(), b.cast(), floats, 0.2, stream));
            assert_eq!(cudaStreamEndCapture(stream, &mut graph), 0);
            assert_eq!(cudaGraphInstantiate(&mut exec, graph, 0), 0);
            assert_eq!(cudaGraphDestroy(graph), 0);
            let (mut started, mut done) = (null_mut(), null_mut());
            assert_eq!(cudaEventCreate(&mut started), 0);
            assert_eq!(cudaEventCreate(&mut done), 0);
            for round in 0..2 {
                let input = values(round);
                std::ptr::copy_nonoverlapping(bytes_of(&input).as_ptr(), pinned.cast::<u8>(), n);
                assert_eq!(cudaEventRecord(started, stream), 0);
                assert_eq!(cudaGraphLaunch(exec, stream), 0);
                assert_eq!(cudaEventRecord(done, stream), 0);
                // The default stream waits for the replay, then the blocking copy reads it.
                assert_eq!(cudaStreamWaitEvent(null_mut(), done, 0), 0);
                assert_eq!(cudaMemcpy(back.as_mut_ptr().cast(), b, n, CUDA_MEMCPY_DEVICE_TO_HOST), 0);
                exact(&format!("graph replay {round}"), &f32s_of(&back), &input.iter().map(|&v| leaky(v)).collect::<Vec<_>>());
                let mut ms = -1.0f32;
                assert_eq!(cudaEventSynchronize(done), 0);
                assert_eq!(cudaEventElapsedTime(&mut ms, started, done), 0);
                assert!(ms >= 0.0, "elapsed {ms} ms");
            }
            assert_eq!(cudaEventDestroy(started), 0);
            assert_eq!(cudaEventDestroy(done), 0);
            assert_eq!(cudaGraphExecDestroy(exec), 0);
            assert_eq!(cudaFreeHost(pinned), 0);
            assert_eq!(cudaFree(a), 0);
            assert_eq!(cudaFree(b), 0);
            assert_eq!(cudaStreamDestroy(stream), 0);

            // Reset, then allocate and launch again: everything made above is gone, and
            // the fixture's device and the cached kernel modules come back by themselves.
            // Once with a launch as the first use, once with a capture, which has to find
            // the modules loaded before it starts.
            let want: Vec<f32> = values(0).iter().map(|&v| leaky(v)).collect();
            let before_reset = f.device.create_event().unwrap();
            for capture_first in [false, true] {
                assert!(device_reset().is_ok(), "device reset");
                let (mut a, mut b, mut stream) = (null_mut(), null_mut(), null_mut());
                assert_eq!(cudaMalloc(&mut a, n), 0, "malloc after a reset");
                assert_eq!(cudaMalloc(&mut b, n), 0);
                assert_eq!(cudaStreamCreateWithFlags(&mut stream, CUDA_STREAM_NON_BLOCKING), 0);
                assert_eq!(cudaMemcpy(a, host.as_ptr().cast(), n, CUDA_MEMCPY_HOST_TO_DEVICE), 0);
                if capture_first {
                    let (mut graph, mut exec) = (null_mut(), null_mut());
                    assert_eq!(cudaStreamBeginCapture(stream, CUDA_STREAM_CAPTURE_MODE_THREAD_LOCAL), 0);
                    ok("captured lrelu after a reset", sv::realesrgan_lrelu_f32(a.cast(), b.cast(), floats, 0.2, stream));
                    assert_eq!(cudaStreamEndCapture(stream, &mut graph), 0);
                    assert_eq!(cudaGraphInstantiate(&mut exec, graph, 0), 0);
                    assert_eq!(cudaGraphDestroy(graph), 0);
                    assert_eq!(cudaGraphLaunch(exec, stream), 0);
                    assert_eq!(cudaStreamSynchronize(stream), 0);
                    assert_eq!(cudaGraphExecDestroy(exec), 0);
                } else {
                    ok("lrelu after a reset", sv::realesrgan_lrelu_f32(a.cast(), b.cast(), floats, 0.2, stream));
                    assert_eq!(cudaStreamSynchronize(stream), 0);
                }
                back.fill(0);
                assert_eq!(cudaMemcpy(back.as_mut_ptr().cast(), b, n, CUDA_MEMCPY_DEVICE_TO_HOST), 0);
                exact(&format!("after a reset, capture first {capture_first}"), &f32s_of(&back), &want);
                assert_eq!(f.f32s(&[1.5]).f32s(), [1.5], "the fixture's device after a reset");
                assert_eq!(cudaFree(a), 0);
                assert_eq!(cudaFree(b), 0);
                assert_eq!(cudaStreamDestroy(stream), 0);
            }

            // An event from before the resets is an error to use, not a dead handle
            // handed to the driver; one made now works.
            assert!(f.device.record_event(&before_reset, null_mut()).is_err(), "recording a stale event");
            assert!(f.device.elapsed_ms(&before_reset, &before_reset).is_err(), "timing a stale event");
            let fresh = f.device.create_event().unwrap();
            f.device.record_event(&fresh, null_mut()).unwrap();
            assert!(f.device.elapsed_ms(&fresh, &fresh).unwrap() >= 0.0);
            drop((before_reset, fresh));

            // A second thread's context after a reset. Thread B allocates, which makes
            // the context current on it; the main thread resets the device under it; B's
            // next allocation then finds a destroyed context current, has its owner make
            // it again, and B's launch on it is exact.
            {
                let (to_b, from_main) = std::sync::mpsc::channel::<()>();
                let (to_main, from_b) = std::sync::mpsc::channel::<()>();
                let (host, want) = (&host, &want);
                std::thread::scope(|scope| {
                    // Owned here, so a failure on this thread hangs up on B instead of
                    // leaving it waiting.
                    let to_b = to_b;
                    let b_thread = scope.spawn(move || {
                        let mut before = null_mut();
                        assert_eq!(cudaMalloc(&mut before, n), 0, "B's malloc before the reset");
                        to_main.send(()).unwrap();
                        from_main.recv().unwrap();
                        let (mut a, mut b, mut stream) = (null_mut(), null_mut(), null_mut());
                        assert_eq!(cudaMalloc(&mut a, n), 0, "B's malloc after the main thread's reset");
                        assert_eq!(cudaMalloc(&mut b, n), 0);
                        assert_eq!(cudaStreamCreateWithFlags(&mut stream, CUDA_STREAM_NON_BLOCKING), 0);
                        assert_eq!(cudaMemcpy(a, host.as_ptr().cast(), n, CUDA_MEMCPY_HOST_TO_DEVICE), 0);
                        ok("B's lrelu after the main thread's reset", sv::realesrgan_lrelu_f32(a.cast(), b.cast(), floats, 0.2, stream));
                        assert_eq!(cudaStreamSynchronize(stream), 0);
                        let mut back = vec![0u8; n];
                        assert_eq!(cudaMemcpy(back.as_mut_ptr().cast(), b, n, CUDA_MEMCPY_DEVICE_TO_HOST), 0);
                        exact("a second thread's context after a reset", &f32s_of(&back), want);
                        assert_eq!(cudaFree(a), 0);
                        assert_eq!(cudaFree(b), 0);
                        assert_eq!(cudaStreamDestroy(stream), 0);
                    });
                    from_b.recv().expect("thread B allocated");
                    assert!(device_reset().is_ok(), "device reset under thread B");
                    to_b.send(()).unwrap();
                    if let Err(panic) = b_thread.join() {
                        std::panic::resume_unwind(panic);
                    }
                });
                assert_eq!(f.f32s(&[1.5]).f32s(), [1.5], "the fixture's device after thread B made the context again");
            }

            // cuBLAS on the same context: a 2x2 product, column-major.
            let (x, y) = ([1.0f32, 2.0, 3.0, 4.0], [5.0f32, 6.0, 7.0, 8.0]);
            let (mut a, mut b, mut c) = (null_mut(), null_mut(), null_mut());
            for p in [&mut a, &mut b, &mut c] {
                assert_eq!(cudaMalloc(p, 16), 0);
            }
            assert_eq!(cudaMemcpy(a, x.as_ptr().cast(), 16, CUDA_MEMCPY_HOST_TO_DEVICE), 0);
            assert_eq!(cudaMemcpy(b, y.as_ptr().cast(), 16, CUDA_MEMCPY_HOST_TO_DEVICE), 0);
            let handle = cublas_create().expect("a cuBLAS handle");
            let (one, zero) = (1.0f32, 0.0f32);
            let status = cublasSgemm_v2(handle, CUBLAS_OP_N, CUBLAS_OP_N, 2, 2, 2, &one, a.cast(), 2, b.cast(), 2, &zero, c.cast(), 2);
            assert_eq!(status, 0, "cuBLAS sgemm");
            let mut product = [0.0f32; 4];
            assert_eq!(cudaMemcpy(product.as_mut_ptr().cast(), c, 16, CUDA_MEMCPY_DEVICE_TO_HOST), 0);
            assert_eq!(product, [23.0, 34.0, 31.0, 46.0], "cuBLAS sgemm");
            assert!(cublas_destroy(handle).is_ok());
            for p in [a, b, c] {
                assert_eq!(cudaFree(p), 0);
            }
            // Both libraries were loaded at run time, cuBLASLt's entry points with them.
            let loaded = cublas_runtime().expect("cuBLAS loaded at run time");
            assert!(loaded.contains("cublas") && loaded.contains("cublasLt"), "{loaded}");
            let lt = cublas_lt_create().expect("a cuBLASLt handle");
            assert!(cublas_lt_destroy(lt).is_ok());

            // What this process maps after the launches, the replays and the product
            // above: the driver, cuBLAS and cuBLASLt (the two from one directory), and no
            // CUDA runtime library under any of them. (Its name is put together here so
            // that no source file spells it.)
            #[cfg(target_os = "linux")]
            {
                let maps = std::fs::read_to_string("/proc/self/maps").unwrap();
                let runtime = ["libcuda", "rt"].concat();
                assert!(maps.contains("libcuda.so"), "the driver library is mapped");
                let dirs_of = |library: &str| -> std::collections::BTreeSet<&str> {
                    let files = maps.lines().filter_map(|line| line.split_whitespace().nth(5));
                    files.filter_map(|file| file.rsplit_once('/')).filter(|(_, name)| name.starts_with(library)).map(|(dir, _)| dir).collect()
                };
                let (blas, lt) = (dirs_of("libcublas.so."), dirs_of("libcublasLt.so."));
                assert_eq!(blas.len(), 1, "cuBLAS is mapped, once: {blas:?}");
                assert_eq!(lt, blas, "cuBLASLt is mapped from cuBLAS's directory");
                let mapped: Vec<&str> = maps.lines().filter(|line| line.contains(&runtime)).collect();
                assert!(mapped.is_empty(), "the CUDA runtime library is mapped: {mapped:?}");
            }
        }
    }
}
