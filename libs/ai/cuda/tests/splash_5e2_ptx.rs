//! The dense-op kernels (`kernels/splash/ops_elem_norm.splash`,
//! `ops_attn.splash`): offline PTX emission checks for every module an entry
//! point may launch, then (Linux/Windows with a driver) parity against CPU
//! references and CUDA graph capture.
use makepad_ai_cuda::ptx_library::Library;
use makepad_ai_cuda::splash_ops::{ops_specs, OPS_SPLASH_SOURCES};
use makepad_script::shader_ir_compute::PtxArch;

#[test]
fn emit_all_5e2_kernels_clean_ptx_sm89_and_sm120() {
    let mut library = Library::new(OPS_SPLASH_SOURCES).unwrap();
    let specs = ops_specs();
    let mut failures = Vec::new();
    for name in library.names() {
        if !specs.iter().any(|s| s.0 == name) {
            failures.push(format!("{name}: exported but never launched"));
        }
    }
    for arch in [PtxArch::Sm89, PtxArch::Sm120] {
        for &(name, constants) in &specs {
            let kernel = match library.compile_constants(name, arch, constants) {
                Ok(kernel) => kernel,
                Err(e) => {
                    failures.push(format!("{name} {constants:?} {arch:?}: {e}"));
                    continue;
                }
            };
            let ptx = kernel.code.as_text().unwrap();
            let mut fail = |what: &str| failures.push(format!("{name} {constants:?} {arch:?}: {what}"));
            if ptx.contains(".local ") || ptx.contains("ld.local") || ptx.contains("st.local") {
                fail("local memory");
            }
            if ptx.contains(".f64") {
                fail("f64 arithmetic");
            }
            if let Some(at) = ptx.find("activemask") {
                fail(&format!("partial-warp reduction\n{}", &ptx[at.saturating_sub(200)..at]));
            }
            if ["div.u64", "rem.u64", "div.s64", "rem.s64"].iter().any(|op| ptx.contains(op)) {
                fail("64-bit integer division");
            }
            if ptx.lines().any(|l| l.contains(".shared") && l.contains("[%rd")) {
                fail("64-bit shared addressing");
            }
            if kernel.layout.shared_bytes > 49_152 || kernel.layout.dynamic_shared_bytes != 0 {
                fail(&format!("shared {} + dynamic {}", kernel.layout.shared_bytes, kernel.layout.dynamic_shared_bytes));
            }
            let softmax = name.starts_with("ops_softmax") || name.starts_with("ops_seq") || name.starts_with("ops_flash");
            if softmax && !(ptx.contains("ex2.approx") && ptx.contains("div.rn.f32")) {
                fail("softmax without the approximate exp2 and the rounded divide");
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
mod gpu {
    #![allow(clippy::too_many_arguments)]
    use makepad_ai_cuda::{cudaStream_t, ptx_driver::PtxDevice};
    use makepad_ai_loader::quant::f32_to_f16_rn;
    use std::{ptr::null_mut, sync::Arc};

    mod splash {
        pub use makepad_ai_cuda::splash_ops::*;
    }


    macro_rules! call {
        ($f:ident($($a:expr),* $(,)?)) => {
            unsafe { splash::$f($($a),*) }
        };
    }

    // -----------------------------------------------------------------
    // Device buffers and data.

    fn device() -> Arc<PtxDevice> {
        let device = PtxDevice::primary(0).expect("CUDA device");
        device.make_current().unwrap();
        device
    }

    const PAD: f32 = f32::from_bits(0x4242_4242);
    const PAD_BF: f32 = f32::from_bits(0x4242_0000);
    const EPS: f32 = 1e-5;

    struct Buf {
        device: Arc<PtxDevice>,
        allocation: u64,
        offset: usize,
        bytes: usize,
    }

    fn raw<T: Copy>(values: &[T]) -> &[u8] {
        unsafe { std::slice::from_raw_parts(values.as_ptr().cast(), std::mem::size_of_val(values)) }
    }

    impl Buf {
        fn padded(device: &Arc<PtxDevice>, bytes: usize, offset: usize) -> Self {
            let allocation = device.alloc(offset + bytes + 16).unwrap();
            device.memset_u8(allocation, 0x42, offset + bytes + 16, null_mut()).unwrap();
            Self { device: device.clone(), allocation, offset, bytes }
        }
        fn new(d: &Arc<PtxDevice>, bytes: usize) -> Self {
            Self::padded(d, bytes, 0)
        }
        fn input<T: Copy>(d: &Arc<PtxDevice>, values: &[T], offset: usize) -> Self {
            let b = Self::padded(d, std::mem::size_of_val(values), offset);
            b.write(raw(values));
            b
        }
        fn of<T: Copy>(d: &Arc<PtxDevice>, values: &[T]) -> Self {
            Self::input(d, values, 0)
        }
        fn p<T>(&self) -> *mut T {
            (self.allocation + self.offset as u64) as usize as _
        }
        fn write(&self, bytes: &[u8]) {
            assert_eq!(self.bytes, bytes.len());
            self.device.upload(self.p::<u8>() as u64, bytes, null_mut()).unwrap();
        }
        fn read(&self) -> Vec<u8> {
            let mut out = vec![0; self.bytes];
            self.device.download(&mut out, self.p::<u8>() as u64, null_mut()).unwrap();
            out
        }
        fn guards(&self, case: &str) {
            for (at, len) in [(0, self.offset), (self.offset + self.bytes, 16)] {
                let mut bytes = vec![0; len];
                self.device.download(&mut bytes, self.allocation + at as u64, null_mut()).unwrap();
                if let Some(i) = bytes.iter().position(|&b| b != 0x42) {
                    panic!("{case} guard byte [{}] changed", at + i);
                }
            }
        }
    }

    impl Drop for Buf {
        fn drop(&mut self) {
            let _ = self.device.free(self.allocation);
        }
    }

    struct Rng(u64);
    impl Rng {
        fn f(&mut self) -> f32 {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (self.0 >> 40) as f32 * (1.0 / 8388608.0) - 1.0
        }
        fn fs(&mut self, n: usize) -> Vec<f32> {
            (0..n).map(|_| self.f()).collect()
        }
    }

    fn bits(x: f32) -> u16 {
        (x.to_bits() >> 16) as u16
    }
    fn bf(word: u16) -> f32 {
        f32::from_bits((word as u32) << 16)
    }
    fn trunc(x: f32) -> f32 {
        bf(bits(x))
    }
    fn rn(x: f32) -> u16 {
        let b = x.to_bits();
        if x.is_nan() {
            bits(x) | 0x40
        } else {
            (b.wrapping_add(0x7fff + ((b >> 16) & 1)) >> 16) as u16
        }
    }

    #[derive(Clone, Copy)]
    enum Cpu {
        Exact,
        Float,
        Attention,
        Bfloat,
        Rope { stride: usize, dim: usize, rotary: usize },
    }
    #[derive(Clone, Copy)]
    enum Storage {
        Float,
        Bfloat,
        Index,
    }

    struct Field<'a> {
        buf: &'a Buf,
        label: &'static str,
        want: Vec<f32>,
        storage: Storage,
        cpu: Cpu,
        // Per-element allowance added to the CPU leg (empty: none).
        slack: Vec<f32>,
    }

    fn floats<'a>(buf: &'a Buf, want: Vec<f32>, cpu: Cpu) -> Field<'a> {
        Field { buf, label: "out", want, storage: Storage::Float, cpu, slack: vec![] }
    }
    fn bfloat<'a>(buf: &'a Buf, label: &'static str, want: Vec<f32>) -> Field<'a> {
        Field { buf, label, want, storage: Storage::Bfloat, cpu: Cpu::Bfloat, slack: vec![] }
    }

    fn verify(case: &str, fields: &[Field<'_>], launch: impl Fn() -> i32) {
        assert_eq!(launch(), 0, "{case} launch [0]");
        for f in fields {
            let tag = format!("{case} {}", f.label);
            let bytes = f.buf.read();
            f.buf.guards(&tag);
            let out: Vec<f32> = match f.storage {
                Storage::Float => bytes.chunks_exact(4).map(|b| f32::from_le_bytes(b.try_into().unwrap())).collect(),
                Storage::Index => bytes.chunks_exact(4).map(|b| u32::from_le_bytes(b.try_into().unwrap()) as f32).collect(),
                Storage::Bfloat => bytes.chunks_exact(2).map(|b| bf(u16::from_le_bytes(b.try_into().unwrap()))).collect(),
            };
            assert_eq!(out.len(), f.want.len(), "{tag} length [{}]", out.len().min(f.want.len()));
            for (i, (&x, &y)) in out.iter().zip(&f.want).enumerate() {
                let untouched = matches!(f.storage, Storage::Float) && y.to_bits() == PAD.to_bits()
                    || matches!(f.storage, Storage::Bfloat) && y.to_bits() == PAD_BF.to_bits();
                let same = x.to_bits() == y.to_bits() || x.is_nan() && y.is_nan();
                let cpu = if let Cpu::Rope { stride, dim, rotary } = f.cpu {
                    if i % stride % (dim / 2) < rotary / 2 {
                        Cpu::Bfloat
                    } else {
                        Cpu::Exact
                    }
                } else {
                    f.cpu
                };
                let tol = match cpu {
                    Cpu::Rope { .. } => unreachable!(),
                    Cpu::Exact => 0.0,
                    Cpu::Float => (1e-5 * y.abs()).max(1e-6),
                    Cpu::Attention => (1e-4 * y.abs()).max(1e-6),
                    Cpu::Bfloat => x.abs().max(y.abs()) / 128.0,
                } + f.slack.get(i).copied().unwrap_or(0.0);
                assert!(
                    same || (!untouched && !matches!(cpu, Cpu::Exact) && x.is_finite() && y.is_finite() && (x - y).abs() <= tol),
                    "{tag} vs CPU [{i}] got {x:?} ({:08x}), expected {y:?} ({:08x}), tolerance {tol:e}",
                    x.to_bits(),
                    y.to_bits()
                );
            }
        }
    }

    // One f32 partial per CUDA thread, then the two shuffle-down trees.
    fn block_sum(n: usize, threads: usize, mut accumulate: impl FnMut(usize, f32) -> f32) -> f32 {
        fn warp(values: &mut [f32]) -> f32 {
            for offset in [16, 8, 4, 2, 1] {
                for i in 0..offset {
                    values[i] += values[i + offset];
                }
            }
            values[0]
        }
        let mut partial = [0.0; 32];
        for (w, total) in partial[..n.min(threads).div_ceil(32)].iter_mut().enumerate() {
            let mut lanes = [0.0; 32];
            for (lane, acc) in lanes.iter_mut().enumerate() {
                for i in ((32 * w + lane)..n).step_by(threads) {
                    *acc = accumulate(i, *acc);
                }
            }
            *total = warp(&mut lanes);
        }
        warp(&mut partial)
    }

    fn inv_rms(x: &[f32], threads: usize) -> f32 {
        let sum = block_sum(x.len(), threads, |i, a| x[i].mul_add(x[i], a));
        (1.0 / ((sum / x.len() as f32 + EPS) as f64).sqrt()) as f32
    }

    fn gelu(x: f32) -> f32 {
        let cube = trunc(trunc(x * x) * x);
        let t = trunc(0.7978846 * trunc(x + trunc(0.044715 * cube)));
        trunc(trunc(0.5 * x) * trunc(1.0 + trunc((t as f64).tanh() as f32)))
    }

    fn quant_cases(d: &Arc<PtxDevice>, rng: &mut Rng) {
        for n in [32, 96, 4096, 65536] {
            let mut x = rng.fs(n);
            // d=1 exercises both signs of exact halfway ties. Also cover a zero block.
            x[..6].copy_from_slice(&[127.0, 0.5, 1.5, 2.5, -1.5, -2.5]);
            if n > 32 {
                x[32..64].fill(0.0);
            }
            let mut want = Vec::new();
            for block in x.chunks_exact(32) {
                let scale = block.iter().map(|v| v.abs()).fold(0.0, f32::max) / 127.0;
                let inv = if scale == 0.0 { 0.0 } else { 1.0 / scale };
                let qs: Vec<_> = block.iter().map(|v| (v * inv).round_ties_even().clamp(-128., 127.) as i8).collect();
                let sum: i32 = qs.iter().map(|&q| q as i32).sum();
                want.extend(f32_to_f16_rn(scale).to_le_bytes());
                want.extend(f32_to_f16_rn(sum as f32 * scale).to_le_bytes());
                want.extend(qs.iter().map(|&q| q as u8));
            }
            for off in [0, 4] {
                let input = Buf::input(d, &x, off);
                let tag = format!("quantize_q8_1_f32 n={n} offset={off}");
                let out = Buf::padded(d, want.len(), off);
                assert_eq!(call!(quantize_q8_1_f32(input.p(), out.p(), n as u32, null_mut())), 0, "{tag} launch [0]");
                let got = out.read();
                out.guards(&tag);
                for (i, (&a, &b)) in got.iter().zip(&want).enumerate() {
                    assert_eq!(a, b, "{tag} byte [{i}]");
                }
            }
        }
    }
    #[test]
    fn parity_ops_elem_quant_fourier_16() {
        let d = device();
        let mut rng = Rng(51);
        quant_cases(&d, &mut rng);
        for n in [1usize, 37, 1029, 4096, 65536 + 3] {
            for off in [0, 4] {
                let tag = format!("n={n} offset={off}");
                let size = n as u32;
                let x = rng.fs(n);
                let y = rng.fs(n);
                let input = Buf::input(&d, &x, off);
                let right = Buf::input(&d, &y, off);
                let out = Buf::padded(&d, n * 4, off);
                macro_rules! one {
                    ($op:ident($($arg:expr),*); $field:expr) => {
                        verify(&format!("{} {tag}", stringify!($op)), &[$field],
                            || call!($op($($arg,)* null_mut())))
                    };
                }
                let scales = Buf::input(&d, &[1.3f32, 0.125, -0.8125], off);
                let scaled = || x.iter().map(|&v| trunc(v * -0.8125)).collect();
                out.write(raw(&x));
                one!(scale_f32_inplace(out.p(), -0.8125, size); floats(&out, scaled(), Cpu::Bfloat));
                out.write(raw(&x));
                one!(scale_f32_inplace_device_f32_index(out.p(), scales.p(), 2, size); floats(&out, scaled(), Cpu::Bfloat));
                let add = x.iter().zip(&y).map(|(&a, &b)| trunc(a + b)).collect();
                one!(add_f32(input.p(), right.p(), out.p(), size); floats(&out, add, Cpu::Bfloat));
                one!(copy_f32(input.p(), out.p(), size); floats(&out, x.clone(), Cpu::Exact));
                let mul = x.iter().zip(&y).map(|(&a, &b)| trunc(a * b)).collect();
                one!(mul_f32(input.p(), right.p(), out.p(), size); floats(&out, mul, Cpu::Bfloat));
                let activated = x.iter().copied().map(gelu).collect();
                one!(gelu_f32(input.p(), out.p(), size); floats(&out, activated, Cpu::Bfloat));

                let specials = [
                    0x7fc1_2345,
                    0x7f80_0001,
                    0xffa3_0001,
                    0xffc7_abcd,
                    0x7f80_0000,
                    0xff80_0000,
                    0,
                    0x8000_0000,
                    1,
                    0x8000_0001,
                    0x0000_8000,
                    0x0001_8000,
                    0x007f_ffff,
                    0x8001_8000,
                    0x3f80_8000,
                    0x3f81_8000,
                    0xbf81_8000,
                    0x3f80_8001,
                ];
                let mut convert = x.clone();
                for (v, b) in convert.iter_mut().zip(specials) {
                    *v = f32::from_bits(b);
                }
                let cv = Buf::input(&d, &convert, off);
                let words = Buf::padded(&d, n * 2, off);
                one!(f32_to_bf16(cv.p(), words.p(), size); Field { buf: &words, label: "bf16 bits",
                    want: convert.iter().map(|&v| bf(rn(v))).collect(), storage: Storage::Bfloat, cpu: Cpu::Exact, slack: vec![] });
                let b: Vec<_> = convert.iter().copied().map(bits).collect();
                words.write(raw(&b));
                one!(bf16_to_f32(words.p(), out.p(), size); floats(&out, b.into_iter().map(bf).collect(), Cpu::Exact));

                let xyz = rng.fs(n * 6);
                let fourier: Vec<_> = xyz
                    .chunks_exact(6)
                    .flat_map(|row| {
                        (0..54).map(move |c| match c {
                            0..=2 => row[c],
                            51..=53 => row[c - 48],
                            _ => {
                                let j = (c - 3) % 24;
                                let a = (row[j / 8] * (1 << (j % 8)) as f32) as f64;
                                if c < 27 {
                                    a.sin() as f32
                                } else {
                                    a.cos() as f32
                                }
                            }
                        })
                    })
                    .collect();
                let (coords, features) = (Buf::input(&d, &xyz, off), Buf::padded(&d, n * 54 * 4, off));
                one!(skintokens_michelangelo_fourier_f32(coords.p(), features.p(), size); floats(&features, fourier, Cpu::Float));

                let rows = 3usize;
                let split = n + 2;
                let stride = split + n + 3;
                let gate = rng.fs(rows * stride);
                let gu = Buf::input(&d, &gate, off);
                let group_out = Buf::padded(&d, rows * n * 4, off);
                let geglu: Vec<_> = (0..rows * n)
                    .map(|i| {
                        let at = i / n * stride + i % n;
                        trunc(gelu(gate[at]) * gate[at + split])
                    })
                    .collect();
                one!(geglu_split_f32(gu.p(), out.p(), size, split as u32); floats(&out, geglu[..n].to_vec(), Cpu::Bfloat));
                one!(geglu_split_f32_rows(gu.p(), group_out.p(), rows as u32, stride as u32, size, split as u32);
                    floats(&group_out, geglu, Cpu::Bfloat));

                let values = rng.fs(rows * n);
                let init = rng.fs(rows * n);
                let sc = rng.fs(rows * 4);
                let val = Buf::input(&d, &values, off);
                let scale = Buf::input(&d, &sc, off);
                let sum = |step: usize, col: usize| (0..rows * n).map(|i| trunc(init[i] + trunc(values[i] * sc[i / n * step + col]))).collect();
                group_out.write(raw(&init));
                one!(add_scaled_rows_f32(val.p(), scale.p(), group_out.p(), rows as u32, size);
                    floats(&group_out, sum(1, 0), Cpu::Bfloat));
                group_out.write(raw(&init));
                one!(add_scaled_rows_f32_indexed(val.p(), scale.p(), group_out.p(), rows as u32, size, 4, 2);
                    floats(&group_out, sum(4, 2), Cpu::Bfloat));

                for count in [1usize, 3, 8, 20] {
                    let tag = format!("{tag} inputs={count}");
                    let batch = rng.fs(rows * n * count);
                    let weights = rng.fs(rows * count);
                    let data = Buf::input(&d, &batch, off);
                    let w = Buf::input(&d, &weights, off);
                    let sums = |total: usize| {
                        (0..total)
                            .map(|i| trunc((0..count).fold(0., |a, k| batch[k * total + i].mul_add(weights[i / n * count + k], a))))
                            .collect()
                    };
                    verify(&format!("weighted_sum_rows_f32 {tag}"), &[floats(&out, sums(n), Cpu::Bfloat)], || {
                        call!(weighted_sum_rows_f32(data.p(), w.p(), out.p(), size, count as u32, null_mut()))
                    });
                    verify(
                        &format!("weighted_sum_rows_grouped_f32 {tag}"),
                        &[floats(&group_out, sums(rows * n), Cpu::Bfloat)],
                        || {
                            call!(weighted_sum_rows_grouped_f32(data.p(), w.p(), group_out.p(), rows as u32, size, count as u32, null_mut())
                            )
                        },
                    );
                }
            }
        }
    }

    #[test]
    fn parity_ops_rms_norm_all_10() {
        let d = device();
        let mut rng = Rng(52);
        for n in [64usize, 128, 131, 768, 1023, 1024, 2048, 4096, 5120] {
            let (rows, stride) = (3, n + 7);
            let x = rng.fs(rows * stride);
            let w = rng.fs(n);
            let b: Vec<_> = w.iter().copied().map(bits).collect();
            let (input, weights, words) = (Buf::of(&d, &x), Buf::of(&d, &w), Buf::of(&d, &b));
            let (rn, rs, size) = (rows as u32, stride as u32, n as u32);
            let threads = if n < 1024 { 256 } else { 1024 };
            let reference = |count: usize, threads, product: &dyn Fn(f32, usize) -> f32| {
                let mut want = vec![PAD; if count == 1 { n } else { count * stride }];
                for row in 0..count {
                    let at = row * stride;
                    let inv = inv_rms(&x[at..at + n], threads);
                    for i in 0..n {
                        want[at + i] = product(x[at + i] * inv, i);
                    }
                }
                want
            };
            let weighted_bf = |v, i: usize| trunc(trunc(v) * bf(b[i]));
            let weighted_f32 = |v, i: usize| trunc(trunc(v) * w[i]);
            let precise = |v, i: usize| v * w[i];
            macro_rules! weighted {
                ($op:ident, $count:expr, $weight:expr, $product:expr, $cpu:expr $(,$shape:expr)*) => {{
                    let want = reference($count,threads,&$product);
                    let out = Buf::new(&d,want.len()*4);
                    verify(&format!("{} n={n} rows={} stride={stride}",stringify!($op),$count), &[floats(&out,want,$cpu)],
                        || call!($op(input.p(),$weight.p(),out.p(),$($shape,)*size,EPS,null_mut())));
                }};
            }
            weighted!(rms_norm_row_weighted_f32, 1, words, weighted_bf, Cpu::Bfloat);
            weighted!(rms_norm_row_weighted_f32_f32weights, 1, weights, weighted_f32, Cpu::Bfloat);
            weighted!(rms_norm_row_weighted_f32_f32weights_precise, 1, weights, precise, Cpu::Float);
            weighted!(rms_norm_rows_weighted_f32, rows, words, weighted_bf, Cpu::Bfloat, rn, rs);
            weighted!(rms_norm_rows_weighted_f32_f32weights, rows, weights, weighted_f32, Cpu::Bfloat, rn, rs);
            weighted!(rms_norm_rows_weighted_f32_f32weights_precise, rows, weights, precise, Cpu::Float, rn, rs);
            weighted!(rms_norm_qwen3, rows, weights, |v, i| trunc(v) * w[i], Cpu::Float, rn, rs);
            macro_rules! no_scale {
                ($op:ident,$f:expr,$cpu:expr) => {{
                    let out = Buf::new(&d, rows * stride * 4);
                    verify(
                        &format!("{} n={n} rows={rows} stride={stride}", stringify!($op)),
                        &[floats(&out, reference(rows, 256, &$f), $cpu)],
                        || call!($op(input.p(), out.p(), rn, rs, size, EPS, null_mut())),
                    );
                }};
            }
            no_scale!(rms_norm_rows_no_scale_f32, |v, _| trunc(v), Cpu::Bfloat);
            no_scale!(rms_norm_rows_no_scale_f32_precise, |v, _| v, Cpu::Float);
            // Rows of two groups on the grid's y axis; once, more groups per row than
            // that axis holds (65535), which takes the flat grid.
            let wide = (n == 64).then_some((65_540, 65_537, 5));
            for (groups, per, off) in [(5usize, 2usize, 7usize)].into_iter().chain(wide) {
                let pitch = off + per * n + 3;
                let slab: Vec<_> = (0..groups.div_ceil(per) * pitch).map(|_| bits(rng.f())).collect();
                let s = Buf::of(&d, &slab);
                let out = Buf::new(&d, groups * n * 4);
                let mut want = Vec::new();
                for g in 0..groups {
                    let at = g / per * pitch + off + g % per * n;
                    let vals: Vec<_> = slab[at..at + n].iter().copied().map(bf).collect();
                    let inv = inv_rms(&vals, threads);
                    want.extend(vals.iter().zip(&w).map(|(&v, &w)| v * inv * w));
                }
                verify(
                    &format!("rms_norm_weighted_bf16slab_f32 n={n} groups={groups} pitch={pitch} col_off={off}"),
                    &[floats(&out, want, Cpu::Float)],
                    || {
                        call!(rms_norm_weighted_bf16slab_f32(
                                s.p(),
                                weights.p(),
                                out.p(),
                                groups as u32,
                                per as u32,
                                pitch as u32,
                                off as u32,
                                size,
                                EPS,
                                null_mut()
                            )
                        )
                    },
                );
            }
        }
    }
    fn rope_value(x: &[f32], i: usize, rotary: usize, base: f32, position: u32) -> f32 {
        let half = x.len() / 2;
        let pair = i % half;
        if pair >= rotary / 2 {
            return x[i];
        }
        let exponent = -(2. * pair as f32 / x.len() as f32);
        let freq = (base as f64).powf(exponent as f64) as f32;
        let theta = (position as f32 * freq) as f64;
        let (sin, cos) = theta.sin_cos();
        let (sin, cos) = (sin as f32, cos as f32);
        trunc(if i < half { x[pair].mul_add(cos, -(x[half + pair] * sin)) } else { x[pair].mul_add(sin, x[half + pair] * cos) })
    }
    // The angle error a rotated value carries: f32 powf is not correctly
    // rounded (CUDA documents up to 4 ulp), and the position multiplies that
    // frequency error, so a large position moves theta by theta * 2^-21 and
    // the output by up to (|left| + |right|) times that.
    fn rope_slack(x: &[f32], i: usize, rotary: usize, base: f32, position: u32) -> f32 {
        let half = x.len() / 2;
        let pair = i % half;
        if pair >= rotary / 2 {
            return 0.0;
        }
        let freq = (base as f64).powf(-(2. * pair as f64 / x.len() as f64));
        let theta = position as f64 * freq;
        ((x[pair].abs() + x[half + pair].abs()) as f64 * theta * 2f64.powi(-21)) as f32
    }

    fn qkv_case(d: &Arc<PtxDevice>, rng: &mut Rng, dim: usize, rotary: usize, base: f32, pos: u32) {
        let (qh, kh, cap) = (4usize, 2usize, 64usize);
        let (qo, ko, vo) = (3, 3 + qh * dim + 2, 3 + (qh + kh) * dim + 5);
        let (stride, pitch) = (vo + kh * dim + 7, qh * dim + 5);
        let x = rng.fs(3 * stride);
        let qw: Vec<_> = (0..dim).map(|_| bits(rng.f())).collect();
        let kw: Vec<_> = (0..dim).map(|_| bits(rng.f())).collect();
        let (input, qw_d, kw_d) = (Buf::of(d, &x), Buf::of(d, &qw), Buf::of(d, &kw));
        let (h, k, size, rot) = (qh as u32, kh as u32, dim as u32, rotary as u32);
        let (position, start) = (Buf::of(d, &[pos]), Buf::of(d, &[63u32]));
        for (many, dev) in [(false, false), (false, true), (true, false), (true, true)] {
            let count = if many { 3 } else { 1 };
            let first = if !many && dev { pos as usize % cap } else { 63 };
            let mut query = vec![PAD; count * pitch];
            let mut keys = vec![PAD_BF; kh * cap * dim];
            let mut values = keys.clone();
            let (mut query_slack, mut key_slack) = (vec![0.0; query.len()], vec![0.0; keys.len()]);
            for row in 0..count {
                let slot = (first + row) % cap;
                for (offset, heads, w) in [(qo, qh, &qw), (ko, kh, &kw), (vo, kh, &kw)] {
                    for head in 0..heads {
                        let at = row * stride + offset + head * dim;
                        let part = &x[at..at + dim];
                        let inv = inv_rms(part, 256);
                        if offset == vo {
                            for (i, &v) in part.iter().enumerate() {
                                values[(head * dim + i) * cap + slot] = trunc(v * inv);
                            }
                            continue;
                        }
                        let norm: Vec<_> = part.iter().zip(w).map(|(&v, &w)| trunc(trunc(v * inv) * bf(w))).collect();
                        for i in 0..dim {
                            let val = rope_value(&norm, i, rotary, base, pos + row as u32);
                            let slack = rope_slack(&norm, i, rotary, base, pos + row as u32);
                            if offset == qo {
                                query[row * pitch + head * dim + i] = val;
                                query_slack[row * pitch + head * dim + i] = slack;
                            } else {
                                keys[(head * cap + slot) * dim + i] = val;
                                key_slack[(head * cap + slot) * dim + i] = slack;
                            }
                        }
                    }
                }
            }
            let (q, kc, vc) = (Buf::new(d, query.len() * 4), Buf::new(d, keys.len() * 2), Buf::new(d, values.len() * 2));
            let fields = [
                Field { slack: query_slack, ..floats(&q, query, Cpu::Bfloat) },
                Field { slack: key_slack, ..bfloat(&kc, "keys", keys) },
                bfloat(&vc, "values", values),
            ];
            macro_rules! qkv {
                ($op:ident, $($args:expr),*) => {
                    verify(&format!("{} D={dim} rotary={rotary} base={base} pos={pos} first={first} rows={count}", stringify!($op)), &fields,
                        || call!($op(input.p(),qw_d.p(),kw_d.p(),q.p(),kc.p(),vc.p(),h,k,size,$($args,)*null_mut())))
                };
            }
            let (a, b, c) = (qo as u32, ko as u32, vo as u32);
            match (many, dev) {
                (false, false) => qkv!(qkv_norm_rope_cache_f32, a, b, c, rot, base, pos, EPS, 64, 63),
                (false, true) => qkv!(qkv_norm_rope_cache_f32_device_u32, a, b, c, rot, base, position.p(), EPS, 64),
                (true, false) => qkv!(qkv_norm_rope_cache_rows_f32, stride as u32, pitch as u32, a, b, c, rot, base, pos, EPS, 64, 63, 3),
                (true, true) => qkv!(
                    qkv_norm_rope_cache_rows_f32_device_u32,
                    stride as u32,
                    pitch as u32,
                    a,
                    b,
                    c,
                    rot,
                    base,
                    position.p(),
                    EPS,
                    64,
                    start.p(),
                    3
                ),
            }
        }
    }

    #[test]
    fn parity_ops_rope_kv_qkv_8() {
        let d = device();
        let mut rng = Rng(53);
        for dim in [64usize, 128] {
            let keys = rng.fs(2 * dim);
            let vals = rng.fs(2 * dim);
            let (k, v) = (Buf::of(&d, &keys), Buf::of(&d, &vals));
            for slot in [0usize, 63, 64] {
                let mut key = vec![PAD_BF; 2 * 64 * dim];
                let mut value = key.clone();
                if slot < 64 {
                    for i in 0..2 * dim {
                        key[(i / dim * 64 + slot) * dim + i % dim] = trunc(keys[i]);
                        value[i * 64 + slot] = trunc(vals[i]);
                    }
                }
                let sl = Buf::of(&d, &[slot as u32]);
                macro_rules! append {
                    ($op:ident,$arg:expr) => {{
                        let (kc, vc) = (Buf::new(&d, key.len() * 2), Buf::new(&d, value.len() * 2));
                        verify(
                            &format!("{} D={dim} slot={slot}", stringify!($op)),
                            &[bfloat(&kc, "key", key.clone()), bfloat(&vc, "value", value.clone())],
                            || call!($op(k.p(), v.p(), kc.p(), vc.p(), 2, dim as u32, 64, $arg, null_mut())),
                        );
                    }};
                }
                if slot < 64 {
                    append!(kv_append_f32, slot as u32);
                }
                append!(kv_append_f32_device_u32, sl.p());
            }
            for rotary in [dim / 2, dim] {
                for base in [10000., 1000000.] {
                    for pos in [0, 7, 4095, 40000] {
                        qkv_case(&d, &mut rng, dim, rotary, base, pos);
                        let position = Buf::of(&d, &[pos]);
                        for stride in [dim, dim + 7] {
                            let rows = 3;
                            let x = rng.fs(rows * stride);
                            let mut want = vec![PAD; x.len()];
                            let mut slack = vec![0.0; x.len()];
                            for i in 0..rows * dim {
                                let (row, col) = (i / stride, i % stride);
                                if col < dim {
                                    want[i] = rope_value(&x[row * stride..row * stride + dim], col, rotary, base, pos);
                                    slack[i] = rope_slack(&x[row * stride..row * stride + dim], col, rotary, base, pos);
                                }
                            }
                            let inp = Buf::of(&d, &x);
                            macro_rules! rope {
                                ($op:ident,$pos:expr) => {{
                                    let out = Buf::new(&d, want.len() * 4);
                                    verify(
                                        &format!("{} D={dim} stride={stride} rotary={rotary} base={base} pos={pos}", stringify!($op)),
                                        &[Field { slack: slack.clone(), ..floats(&out, want.clone(), Cpu::Rope { stride, dim, rotary }) }],
                                        || {
                                            call!($op(
                                                    inp.p(),
                                                    out.p(),
                                                    rows as u32,
                                                    stride as u32,
                                                    dim as u32,
                                                    rotary as u32,
                                                    base,
                                                    $pos,
                                                    null_mut()
                                                )
                                            )
                                        },
                                    );
                                }};
                            }
                            rope!(rope_rows_f32, pos);
                            rope!(rope_rows_f32_device_u32, position.p());
                        }
                    }
                }
            }
        }
        // The 256-thread fused QKV: one element per thread, then strided.
        for (dim, rotary) in [(256usize, 128usize), (512, 512)] {
            qkv_case(&d, &mut rng, dim, rotary, 10000., 4095);
        }
    }
    fn softmax(logits: &[f32]) -> Vec<f32> {
        let max = logits.iter().copied().fold(f32::NEG_INFINITY, f32::max);
        let exp: Vec<_> = logits.iter().map(|&v| ((v - max) as f64).exp() as f32).collect();
        let sum = block_sum(exp.len(), 256, |i, a| a + exp[i]);
        exp.into_iter().map(|x| x / sum).collect()
    }

    fn softmax_cases(d: &Arc<PtxDevice>, rng: &mut Rng) {
        let (queries, rows) = (4usize, 8usize);
        for n in [1usize, 17, 256, 1024, 4096] {
            let stride = n + 3;
            let base = n / 2;
            let chunk = base;
            let vision = (base + 1, (base + 4).min(n.max(base + 1)));
            let mut x = rng.fs(rows * stride);
            for row in x.chunks_exact_mut(stride) {
                row[n..].fill(PAD);
            }
            let input = Buf::of(d, &x);
            let len = Buf::of(d, &[n as u32]);
            let base_d = Buf::of(d, &[base as u32]);
            let (r, q, s, m, b) = (rows as u32, queries as u32, stride as u32, n as u32, base as u32);
            let reference = |causal: bool, vision_mask: bool, pad: f32| {
                let mut want = vec![pad; rows * stride];
                for row in 0..rows {
                    let query = row % queries;
                    let logits: Vec<_> = x[row * stride..row * stride + n]
                        .iter()
                        .enumerate()
                        .map(|(i, &v)| {
                            let same =
                                vision_mask && (vision.0..=vision.1).contains(&(chunk + query)) && (vision.0..=vision.1).contains(&i);
                            if !causal {
                                v
                            } else if i < base + query + 1 || same {
                                trunc(v)
                            } else {
                                f32::NEG_INFINITY
                            }
                        })
                        .collect();
                    for (dst, prob) in want[row * stride..].iter_mut().zip(softmax(&logits)) {
                        *dst = trunc(prob);
                    }
                }
                want
            };
            macro_rules! plain {
                ($op:ident,$arg:expr) => {{
                    let out = Buf::new(d, rows * stride * 4);
                    verify(
                        &format!("{} length={n}", stringify!($op)),
                        &[floats(&out, reference(false, false, PAD), Cpu::Bfloat)],
                        || call!($op(input.p(), out.p(), r, s, $arg, null_mut())),
                    );
                }};
            }
            plain!(softmax_rows_f32, m);
            plain!(softmax_rows_f32_device_u32, len.p());
            macro_rules! inplace {
                ($op:ident,$arg:expr) => {{
                    let out = Buf::of(d, &x);
                    verify(
                        &format!("{} length={n} base={base}", stringify!($op)),
                        &[floats(&out, reference(true, false, PAD), Cpu::Bfloat)],
                        || call!($op(out.p(), q, r, s, $arg, m, null_mut())),
                    );
                }};
            }
            inplace!(softmax_rows_causal_f32, b);
            inplace!(softmax_rows_causal_f32_device_u32, base_d.p());
            macro_rules! packed {
                ($op:ident,$vis:expr,$arg:expr $(,$extra:expr)*) => {{
                    let out = Buf::new(d,rows*stride*2);
                    verify(&format!("{} length={n} base={base} vision={vision:?}",stringify!($op)),
                        &[bfloat(&out,"probs",reference(true,$vis,PAD_BF))],
                        || call!($op(input.p(),out.p(),q,r,s,$arg,m,$($extra,)* null_mut())));
                }};
            }
            packed!(softmax_rows_causal_bf16, false, b);
            packed!(softmax_rows_causal_bf16_device_u32, false, base_d.p());
            packed!(softmax_rows_causal_vision_bf16, true, b, chunk as u32, vision.0 as u32, vision.1 as u32);
        }
    }

    fn attention_case(d: &Arc<PtxDevice>, rng: &mut Rng, dim: usize, n: usize, cap: usize, group: usize) {
        let queries = 3usize;
        let heads = group * 2;
        let start = cap - 1;
        let kv_stride = cap * dim + 4; // even for the packed key loads
        let log_stride = cap + 3;
        let out_stride = dim + 3;
        let q_pitch = heads * dim + 4;
        let row_pitch = heads * dim + 7;
        let base_len = cap.saturating_sub(2);
        let q = rng.fs(queries * q_pitch);
        let k: Vec<_> = (0..2 * kv_stride).map(|_| bits(rng.f())).collect();
        let v: Vec<_> = (0..2 * kv_stride).map(|_| bits(rng.f())).collect();
        let mut logits = rng.fs(heads * log_stride);
        for row in logits.chunks_exact_mut(log_stride) {
            row[n..].fill(PAD);
        }
        let probs: Vec<_> = logits.iter().map(|x| (x + 1.) / (n as f32)).collect();
        let (query, key, val) = (Buf::of(d, &q), Buf::of(d, &k), Buf::of(d, &v));
        let (len, first, base) = (Buf::of(d, &[n as u32]), Buf::of(d, &[start as u32]), Buf::of(d, &[base_len as u32]));
        let (h, g, sz, ks, m, sl, c, ls, os) = (
            heads as u32,
            group as u32,
            dim as u32,
            kv_stride as u32,
            n as u32,
            start as u32,
            cap as u32,
            log_stride as u32,
            out_stride as u32,
        );
        let tag = format!("D={dim} S={n} capacity={cap} GQA={group} start={start}");
        let dots = |row: usize, head: usize, num: usize, first: usize, pairs: bool| -> Vec<f32> {
            let q0 = row * q_pitch + head * dim;
            (0..num)
                .map(|t| {
                    let k0 = head / group * kv_stride + (first + t) % cap * dim;
                    let scalar = |i: usize, a| q[q0 + i].mul_add(bf(k[k0 + i]), a);
                    trunc(if pairs {
                        block_sum(dim / 2, 128, |i, a| a + scalar(2 * i, q[q0 + 2 * i + 1] * bf(k[k0 + 2 * i + 1])))
                    } else {
                        block_sum(dim, 256, scalar)
                    })
                })
                .collect()
        };
        for dev in [false, true] {
            let mut want = vec![PAD; heads * log_stride];
            for head in 0..heads {
                want[head * log_stride..head * log_stride + n].copy_from_slice(&dots(0, head, n, start, dev));
            }
            let out = Buf::new(d, want.len() * 4);
            let op = if dev { "attention_logits_seq_f32_device_u32" } else { "attention_logits_seq_f32" };
            verify(&format!("{op} {tag}"), &[floats(&out, want, Cpu::Bfloat)], || {
                if dev {
                    call!(attention_logits_seq_f32_device_u32(
                            query.p(),
                            key.p(),
                            out.p(),
                            h,
                            g,
                            sz,
                            ks,
                            len.p(),
                            first.p(),
                            c,
                            ls,
                            null_mut()
                        )
                    )
                } else {
                    call!(attention_logits_seq_f32(query.p(), key.p(), out.p(), h, g, sz, ks, m, sl, c, ls, null_mut()))
                }
            });
        }
        let cached = |head: usize, col: usize, slot: usize| bf(v[head / group * kv_stride + col * cap + slot]);
        for (fused, dev) in [(false, false), (false, true), (true, false), (true, true)] {
            let data = if fused { &logits } else { &probs };
            let inbuf = Buf::of(d, data);
            let first_slot = if dev && !fused { 0 } else { start };
            let overwrite = dev && fused && matches!(group, 2 | 8);
            let mut expected_input = data.clone();
            let mut want = vec![PAD; heads * out_stride];
            for head in 0..heads {
                let at = head * log_stride;
                let prob: Vec<_> =
                    if fused { softmax(&logits[at..at + n]).into_iter().map(trunc).collect() } else { data[at..at + n].to_vec() };
                if overwrite {
                    expected_input[at..at + n].copy_from_slice(&prob);
                }
                for col in 0..dim {
                    let accum = |i: usize, a| prob[i].mul_add(cached(head, col, (first_slot + i) % cap), a);
                    want[head * out_stride + col] =
                        trunc(if overwrite { block_sum(n, 128, accum) } else { (0..n).fold(0., |a, i| accum(i, a)) });
                }
            }
            let out = Buf::new(d, want.len() * 4);
            let mut fields = vec![floats(&out, want, Cpu::Bfloat)];
            if fused {
                fields.push(Field {
                    label: "logits after launch",
                    ..floats(&inbuf, expected_input, if overwrite { Cpu::Bfloat } else { Cpu::Exact })
                });
            }
            macro_rules! weighted {
                ($op:ident,$($arg:expr),*) => {
                    verify(&format!("{} {tag}",stringify!($op)),&fields,
                        || call!($op(inbuf.p(),val.p(),out.p(),h,g,sz,ks,$($arg,)*c,ls,os,null_mut())))
                };
            }
            match (fused, dev) {
                (false, false) => weighted!(attention_weighted_sum_f32, m, sl),
                (false, true) => weighted!(attention_weighted_sum_f32_device_u32, len.p()),
                (true, false) => weighted!(attention_softmax_weighted_sum_f32, m, sl),
                (true, true) => weighted!(attention_softmax_weighted_sum_f32_device_u32, len.p(), first.p()),
            }
        }
        for (many, dev) in [(false, false), (false, true), (true, false), (true, true)] {
            let rows = if many { queries } else { 1 };
            let mut want = vec![PAD; if many { rows * row_pitch } else { heads * out_stride }];
            for row in 0..rows {
                let total = base_len + row + 1;
                let (num, first_slot) =
                    if many { (total.min(cap), total.saturating_sub(cap) % cap) } else { (n, if dev { 0 } else { start }) };
                for head in 0..heads {
                    let proba = softmax(&dots(row, head, num, first_slot, false));
                    let at = if many { row * row_pitch + head * dim } else { head * out_stride };
                    for col in 0..dim {
                        want[at + col] = proba
                            .iter()
                            .enumerate()
                            .fold(0., |a, (t, &p)| trunc(a + trunc(trunc(p) * cached(head, col, (first_slot + t) % cap))));
                    }
                }
            }
            let out = Buf::new(d, want.len() * 4);
            macro_rules! seq {
                ($op:ident,$($arg:expr),*) => {
                    verify(&format!("{} {tag} rows={rows} base={base_len}",stringify!($op)), &[floats(&out,want,Cpu::Bfloat)],
                        || call!($op(query.p(),key.p(),val.p(),out.p(),$($arg,)*null_mut())))
                };
            }
            match (many, dev) {
                (false, false) => seq!(attention_seq_softmax_weighted_sum_f32, h, g, sz, ks, m, sl, c, os),
                (false, true) => seq!(attention_seq_softmax_weighted_sum_f32_device_u32, h, g, sz, ks, len.p(), c, os),
                (true, false) => seq!(
                    attention_seq_softmax_weighted_sum_rows_f32,
                    rows as u32,
                    h,
                    g,
                    sz,
                    ks,
                    q_pitch as u32,
                    row_pitch as u32,
                    base_len as u32,
                    c
                ),
                (true, true) => seq!(
                    attention_seq_softmax_weighted_sum_rows_f32_device_u32,
                    rows as u32,
                    h,
                    g,
                    sz,
                    ks,
                    q_pitch as u32,
                    row_pitch as u32,
                    base.p(),
                    c
                ),
            }
        }
    }

    #[test]
    fn parity_ops_attn_softmax_18() {
        let d = device();
        let mut rng = Rng(54);
        softmax_cases(&d, &mut rng);
        for (dim, n, cap, group) in
            [(64, 1, 7, 1), (128, 17, 32, 2), (96, 131, 256, 4), (64, 257, 300, 8), (128, 1025, 4096, 1), (256, 33, 64, 2)]
        {
            attention_case(&d, &mut rng, dim, n, cap, group);
        }
        for dim in [64usize, 80, 128] {
            for n in [1usize, 33, 300] {
                let heads = 2;
                let count = n * heads * dim;
                let (q, k, v) = (rng.fs(count), rng.fs(count), rng.fs(count));
                let (qd, kd, vd) = (Buf::of(&d, &q), Buf::of(&d, &k), Buf::of(&d, &v));
                let scale = (1. / (dim as f64).sqrt()) as f32;
                let mut want = vec![0.; count];
                for row in 0..n {
                    for h in 0..heads {
                        let at = (row * heads + h) * dim;
                        let logits: Vec<_> = (0..n)
                            .map(|t| {
                                let kt = (t * heads + h) * dim;
                                block_sum(dim, 256, |i, a| q[at + i].mul_add(k[kt + i], a)) * scale
                            })
                            .collect();
                        let prob = softmax(&logits);
                        for (t, &p) in prob.iter().enumerate() {
                            let vt = (t * heads + h) * dim;
                            for i in 0..dim {
                                want[at + i] = p.mul_add(v[vt + i], want[at + i]);
                            }
                        }
                    }
                }
                let out = Buf::new(&d, count * 4);
                verify(
                    &format!("flash_attn_f32_packed S={n} H={heads} D={dim}"),
                    &[floats(&out, want, Cpu::Attention)],
                    || {
                        call!(flash_attn_f32_packed(qd.p(), kd.p(), vd.p(), out.p(), n as u32, heads as u32, dim as u32, scale, null_mut())
                        )
                    },
                );
            }
        }
    }
    #[test]
    fn parity_ops_argmax_3() {
        let d = device();
        let mut rng = Rng(55);
        for n in [1usize, 31, 1000, 151936] {
            let mut x: Vec<_> = (0..n).map(|_| -2.0 - rng.f().abs()).collect();
            for v in x.iter_mut().step_by(13) {
                *v = f32::NEG_INFINITY;
            }
            if n > 1 {
                for i in [1, n / 2, n - 1] {
                    x[i] = -0.75;
                }
            }
            let logits = Buf::of(&d, &x);
            let mut masks = vec![vec![], vec![if n == 1 { 0 } else { 1 }]];
            for count in [16, 128] {
                masks.push(
                    (0..count)
                        .map(|i| match i % 4 {
                            0 | 1 => 1,
                            2 => n as u32 + 9,
                            _ => ((i * 11) % n) as u32,
                        })
                        .collect(),
                );
            }
            if n == 31 {
                masks.push((0..31).collect());
            }
            for ids in masks {
                let count = ids.len() as u32;
                let mut allowed = vec![true; n];
                for &id in &ids {
                    if (id as usize) < n {
                        allowed[id as usize] = false;
                    }
                }
                let mut best = None;
                for (i, &v) in x.iter().enumerate() {
                    if allowed[i] && best.is_none_or(|j: usize| v > x[j]) {
                        best = Some(i);
                    }
                }
                let expected = best.map_or(u32::MAX, |i| i as u32);
                let (mask, num) = (Buf::of(&d, &ids), Buf::of(&d, &[count]));
                macro_rules! index {
                    ($op:ident $(,$arg:expr)*) => {{
                        let out = Buf::new(&d,4);
                        let tag = format!("{} n={n} disallowed={count}",stringify!($op));
                        assert_eq!(call!($op(logits.p(),$($arg,)*out.p(),n as u32,null_mut())),0,"{tag} launch [0]");
                        let got = u32::from_le_bytes(out.read().try_into().unwrap());
                        out.guards(&tag);
                        assert_eq!(got,expected,"{tag} vs CPU [0]");
                    }};
                }
                if ids.is_empty() {
                    index!(argmax_f32);
                }
                index!(masked_argmax_f32, mask.p(), count);
                index!(masked_argmax_f32_device_u32, mask.p(), num.p());
            }
        }
    }

    #[test]
    fn parity_ops_error_codes() {
        let d = device();
        let dummy = Buf::of(&d, &[1u32; 256]);
        macro_rules! code {
            ($case:expr,$expected:expr,$op:ident($($arg:expr),*)) => {
                assert_eq!(call!($op($($arg,)*null_mut())), $expected,
                    "{} {} return code [0]", stringify!($op), $case);
            };
        }
        for (why, n) in [("n=0", 0), ("partial block", 37)] {
            code!(why, 1, quantize_q8_1_f32(dummy.p(), dummy.p(), n));
        }
        code!("n=0", 0, scale_f32_inplace(dummy.p(), 1.0, 0));
        code!("n=0", 0, scale_f32_inplace_device_f32_index(dummy.p(), dummy.p(), 0, 0));
        code!("n=0", 0, f32_to_bf16(dummy.p(), dummy.p(), 0));
        code!("n=0", 0, bf16_to_f32(dummy.p(), dummy.p(), 0));
        code!("n=0", 0, add_f32(dummy.p(), dummy.p(), dummy.p(), 0));
        code!("n=0", 0, copy_f32(dummy.p(), dummy.p(), 0));
        code!("n=0", 0, geglu_split_f32(dummy.p(), dummy.p(), 0, 2));
        for (why, rows, rc) in [("rows=0", 0, 0), ("Fourier size overflow", u32::MAX / 54 + 1, 1)] {
            code!(why, rc, skintokens_michelangelo_fourier_f32(dummy.p(), dummy.p(), rows));
        }
        for (why, row_count, input_count) in [("row_count=0", 0, 2), ("input_count=0", 2, 0)] {
            code!(why, 0, weighted_sum_rows_f32(dummy.p(), dummy.p(), dummy.p(), row_count, input_count));
        }
        for (why, row_count, row_stride, input_count) in [("row_count=0", 0, 2, 2), ("row_stride=0", 2, 0, 2), ("input_count=0", 2, 2, 0)] {
            code!(why, 0, weighted_sum_rows_grouped_f32(dummy.p(), dummy.p(), dummy.p(), row_count, row_stride, input_count));
        }
        for (why, row_count, row_stride) in [("row_count=0", 0, 2), ("row_stride=0", 2, 0)] {
            code!(why, 0, add_scaled_rows_f32(dummy.p(), dummy.p(), dummy.p(), row_count, row_stride));
        }
        for (why, row_count, row_stride, scale_row_stride) in
            [("row_count=0", 0, 2, 2), ("row_stride=0", 2, 0, 2), ("scale_row_stride=0", 2, 2, 0)]
        {
            code!(why, 0, add_scaled_rows_f32_indexed(dummy.p(), dummy.p(), dummy.p(), row_count, row_stride, scale_row_stride, 0));
        }
        code!("n=0", 1, mul_f32(dummy.p(), dummy.p(), dummy.p(), 0));
        code!("n=0", 1, gelu_f32(dummy.p(), dummy.p(), 0));
        code!("n=0", 1, rms_norm_row_weighted_f32(dummy.p(), dummy.p(), dummy.p(), 0, 1.0));
        code!("n=0", 1, rms_norm_row_weighted_f32_f32weights(dummy.p(), dummy.p(), dummy.p(), 0, 1.0));
        code!("n=0", 1, rms_norm_row_weighted_f32_f32weights_precise(dummy.p(), dummy.p(), dummy.p(), 0, 1.0));
        code!("n=0", 1, argmax_f32(dummy.p(), dummy.p(), 0));
        code!("n=0", 1, masked_argmax_f32(dummy.p(), dummy.p(), 2, dummy.p(), 0));
        code!("n=0", 1, masked_argmax_f32_device_u32(dummy.p(), dummy.p(), dummy.p(), dummy.p(), 0));
        for (why, row_count, n) in [("row_count=0", 0, 2), ("n=0", 2, 0)] {
            code!(why, 0, geglu_split_f32_rows(dummy.p(), dummy.p(), row_count, 2, n, 2));
        }
        for (why, row_count, n, row_stride) in [("row_count=0", 0, 2, 2), ("n=0", 2, 0, 2), ("row_stride < n", 2, 2, 1)] {
            code!(why, 1, rms_norm_rows_weighted_f32(dummy.p(), dummy.p(), dummy.p(), row_count, row_stride, n, 1.0));
            code!(why, 1, rms_norm_rows_weighted_f32_f32weights(dummy.p(), dummy.p(), dummy.p(), row_count, row_stride, n, 1.0));
            code!(why, 1, rms_norm_rows_weighted_f32_f32weights_precise(dummy.p(), dummy.p(), dummy.p(), row_count, row_stride, n, 1.0));
            code!(why, 1, rms_norm_qwen3(dummy.p(), dummy.p(), dummy.p(), row_count, row_stride, n, 1.0));
            code!(why, 1, rms_norm_rows_no_scale_f32(dummy.p(), dummy.p(), row_count, row_stride, n, 1.0));
            code!(why, 1, rms_norm_rows_no_scale_f32_precise(dummy.p(), dummy.p(), row_count, row_stride, n, 1.0));
        }
        for (why, row_count, head_dim, row_stride, rotary_dim) in [
            ("row_count=0", 0, 2, 2, 2),
            ("head_dim=0", 2, 0, 2, 2),
            ("row_stride < head_dim", 2, 2, 1, 2),
            ("rotary_dim > head_dim", 2, 2, 2, 4),
            ("odd rotary_dim", 2, 2, 2, 1),
        ] {
            code!(why, 1, rope_rows_f32(dummy.p(), dummy.p(), row_count, row_stride, head_dim, rotary_dim, 1.0, 0));
            code!(why, 1, rope_rows_f32_device_u32(dummy.p(), dummy.p(), row_count, row_stride, head_dim, rotary_dim, 1.0, dummy.p()));
        }
        for (why, kv_head_count, head_dim, max_tokens, slot) in
            [("kv_head_count=0", 0, 2, 2, 0), ("head_dim=0", 2, 0, 2, 0), ("max_tokens=0", 2, 2, 0, 0), ("slot >= max_tokens", 2, 2, 2, 2)]
        {
            code!(why, 1, kv_append_f32(dummy.p(), dummy.p(), dummy.p(), dummy.p(), kv_head_count, head_dim, max_tokens, slot));
        }
        for (why, kv_head_count, head_dim, max_tokens) in [("kv_head_count=0", 0, 2, 2), ("head_dim=0", 2, 0, 2), ("max_tokens=0", 2, 2, 0)]
        {
            code!(why, 1, kv_append_f32_device_u32(
                dummy.p(), dummy.p(), dummy.p(), dummy.p(), kv_head_count, head_dim, max_tokens, dummy.p()
            ));
        }
        for (why, q_head_count, k_head_count, head_dim, rotary_dim, max_tokens, slot) in [
            ("q_head_count=0", 0, 2, 2, 2, 2, 0),
            ("k_head_count=0", 2, 0, 2, 2, 2, 0),
            ("head_dim=0", 2, 2, 0, 2, 2, 0),
            ("rotary_dim > head_dim", 2, 2, 2, 4, 2, 0),
            ("odd rotary_dim", 2, 2, 2, 1, 2, 0),
            ("max_tokens=0", 2, 2, 2, 2, 0, 0),
            ("slot >= max_tokens", 2, 2, 2, 2, 2, 2),
        ] {
            code!(why, 1, qkv_norm_rope_cache_f32(
                dummy.p(), dummy.p(), dummy.p(), dummy.p(), dummy.p(), dummy.p(), q_head_count, k_head_count, head_dim, 0, 2, 2, rotary_dim,
                1.0, 0, 1.0, max_tokens, slot
            ));
        }
        for (why, row_count, max_tokens) in [("row_count=0", 0, 2), ("max_tokens=0", 2, 0)] {
            code!(why, 1, qkv_norm_rope_cache_rows_f32(
                dummy.p(), dummy.p(), dummy.p(), dummy.p(), dummy.p(), dummy.p(), 2, 2, 2, 2, 2, 0, 2, 2, 2, 1.0, 0, 1.0, max_tokens, 0,
                row_count
            ));
            code!(why, 1, qkv_norm_rope_cache_rows_f32_device_u32(
                dummy.p(), dummy.p(), dummy.p(), dummy.p(), dummy.p(), dummy.p(), 2, 2, 2, 2, 2, 0, 2, 2, 2, 1.0, dummy.p(), 1.0,
                max_tokens, dummy.p(), row_count
            ));
        }
        for (why, q_head_count, k_head_count, head_dim, rotary_dim, max_tokens) in [
            ("q_head_count=0", 0, 2, 2, 2, 2),
            ("k_head_count=0", 2, 0, 2, 2, 2),
            ("head_dim=0", 2, 2, 0, 2, 2),
            ("rotary_dim > head_dim", 2, 2, 2, 4, 2),
            ("odd rotary_dim", 2, 2, 2, 1, 2),
            ("max_tokens=0", 2, 2, 2, 2, 0),
        ] {
            code!(why, 1, qkv_norm_rope_cache_f32_device_u32(
                dummy.p(), dummy.p(), dummy.p(), dummy.p(), dummy.p(), dummy.p(), q_head_count, k_head_count, head_dim, 0, 2, 2, rotary_dim,
                1.0, dummy.p(), 1.0, max_tokens
            ));
        }
        for (why, q_head_count, q_heads_per_kv, head_dim, seq_len, capacity, start_slot, logits_row_stride) in [
            ("q_head_count=0", 0, 2, 2, 2, 2, 0, 2),
            ("q_heads_per_kv=0", 2, 0, 2, 2, 2, 0, 2),
            ("head_dim=0", 2, 2, 0, 2, 2, 0, 2),
            ("seq_len=0", 2, 2, 2, 0, 2, 0, 2),
            ("capacity=0", 2, 2, 2, 2, 0, 0, 2),
            ("start_slot >= capacity", 2, 2, 2, 2, 2, 2, 2),
            ("logits_row_stride < seq_len", 2, 2, 2, 2, 2, 0, 1),
        ] {
            code!(why, 1, attention_logits_seq_f32(
                dummy.p(), dummy.p(), dummy.p(), q_head_count, q_heads_per_kv, head_dim, 2, seq_len, start_slot, capacity, logits_row_stride
            ));
        }
        for (why, q_head_count, q_heads_per_kv, head_dim, capacity, logits_row_stride) in [
            ("q_head_count=0", 0, 2, 2, 2, 2),
            ("q_heads_per_kv=0", 2, 0, 2, 2, 2),
            ("head_dim=0", 2, 2, 0, 2, 2),
            ("capacity=0", 2, 2, 2, 0, 2),
            ("logits_row_stride < capacity", 2, 2, 2, 2, 1),
        ] {
            code!(why, 1, attention_logits_seq_f32_device_u32(
                dummy.p(), dummy.p(), dummy.p(), q_head_count, q_heads_per_kv, head_dim, 2, dummy.p(), dummy.p(), capacity,
                logits_row_stride
            ));
        }
        for (why, row_count, row_stride, seq_len) in [("row_count=0", 0, 2, 2), ("row_stride < seq_len", 2, 1, 2), ("seq_len=0", 2, 2, 0)] {
            code!(why, 1, softmax_rows_f32(dummy.p(), dummy.p(), row_count, row_stride, seq_len));
        }
        for (why, row_count, row_stride) in [("row_count=0", 0, 2), ("row_stride=0", 2, 0)] {
            code!(why, 1, softmax_rows_f32_device_u32(dummy.p(), dummy.p(), row_count, row_stride, dummy.p()));
        }
        for (why, query_count, row_count, row_stride, max_seq_len) in [
            ("query_count=0", 0, 2, 2, 2),
            ("row_count=0", 2, 0, 2, 2),
            ("row_stride < max_seq_len", 2, 2, 1, 2),
            ("max_seq_len=0", 2, 2, 2, 0),
        ] {
            code!(why, 1, softmax_rows_causal_f32(dummy.p(), query_count, row_count, row_stride, 0, max_seq_len));
            code!(why, 1, softmax_rows_causal_f32_device_u32(dummy.p(), query_count, row_count, row_stride, dummy.p(), max_seq_len));
            code!(why, 1, softmax_rows_causal_bf16(dummy.p(), dummy.p(), query_count, row_count, row_stride, 0, max_seq_len));
            code!(why, 1, softmax_rows_causal_bf16_device_u32(
                dummy.p(), dummy.p(), query_count, row_count, row_stride, dummy.p(), max_seq_len
            ));
        }
        for (why, query_count, row_count, row_stride, max_seq_len, vision_start_position) in [
            ("query_count=0", 0, 2, 2, 2, 0),
            ("row_count=0", 2, 0, 2, 2, 0),
            ("row_stride < max_seq_len", 2, 2, 1, 2, 0),
            ("max_seq_len=0", 2, 2, 2, 0, 0),
            ("vision_start_position > vision_end_position", 2, 2, 2, 2, 3),
        ] {
            code!(why, 1, softmax_rows_causal_vision_bf16(
                dummy.p(), dummy.p(), query_count, row_count, row_stride, 0, max_seq_len, 0, vision_start_position, 2
            ));
        }
        for (why, q_head_count, q_heads_per_kv, head_dim, seq_len, capacity, start_slot, probs_row_stride, out_row_stride) in [
            ("q_head_count=0", 0, 2, 2, 2, 2, 0, 2, 2),
            ("q_heads_per_kv=0", 2, 0, 2, 2, 2, 0, 2, 2),
            ("head_dim=0", 2, 2, 0, 2, 2, 0, 2, 2),
            ("seq_len=0", 2, 2, 2, 0, 2, 0, 2, 2),
            ("capacity=0", 2, 2, 2, 2, 0, 0, 2, 2),
            ("start_slot >= capacity", 2, 2, 2, 2, 2, 2, 2, 2),
            ("probs_row_stride < seq_len", 2, 2, 2, 2, 2, 0, 1, 2),
            ("out_row_stride < head_dim", 2, 2, 2, 2, 2, 0, 2, 1),
        ] {
            code!(why, 1, attention_weighted_sum_f32(
                dummy.p(), dummy.p(), dummy.p(), q_head_count, q_heads_per_kv, head_dim, 2, seq_len, start_slot, capacity, probs_row_stride,
                out_row_stride
            ));
        }
        for (why, q_head_count, q_heads_per_kv, head_dim, seq_len, capacity, start_slot, logits_row_stride, out_row_stride) in [
            ("q_head_count=0", 0, 2, 2, 2, 2, 0, 2, 2),
            ("q_heads_per_kv=0", 2, 0, 2, 2, 2, 0, 2, 2),
            ("head_dim=0", 2, 2, 0, 2, 2, 0, 2, 2),
            ("seq_len=0", 2, 2, 2, 0, 2, 0, 2, 2),
            ("capacity=0", 2, 2, 2, 2, 0, 0, 2, 2),
            ("start_slot >= capacity", 2, 2, 2, 2, 2, 2, 2, 2),
            ("logits_row_stride < seq_len", 2, 2, 2, 2, 2, 0, 1, 2),
            ("out_row_stride < head_dim", 2, 2, 2, 2, 2, 0, 2, 1),
        ] {
            code!(why, 1, attention_softmax_weighted_sum_f32(
                dummy.p(), dummy.p(), dummy.p(), q_head_count, q_heads_per_kv, head_dim, 2, seq_len, start_slot, capacity,
                logits_row_stride, out_row_stride
            ));
        }
        for (why, q_head_count, q_heads_per_kv, head_dim, capacity, probs_row_stride, out_row_stride) in [
            ("q_head_count=0", 0, 2, 2, 2, 2, 2),
            ("q_heads_per_kv=0", 2, 0, 2, 2, 2, 2),
            ("head_dim=0", 2, 2, 0, 2, 2, 2),
            ("capacity=0", 2, 2, 2, 0, 2, 2),
            ("probs_row_stride < capacity", 2, 2, 2, 2, 1, 2),
            ("out_row_stride < head_dim", 2, 2, 2, 2, 2, 1),
        ] {
            code!(why, 1, attention_weighted_sum_f32_device_u32(
                dummy.p(), dummy.p(), dummy.p(), q_head_count, q_heads_per_kv, head_dim, 2, dummy.p(), capacity, probs_row_stride,
                out_row_stride
            ));
        }
        for (why, q_head_count, q_heads_per_kv, head_dim, capacity, logits_row_stride, out_row_stride) in [
            ("q_head_count=0", 0, 2, 2, 2, 2, 2),
            ("q_heads_per_kv=0", 2, 0, 2, 2, 2, 2),
            ("head_dim=0", 2, 2, 0, 2, 2, 2),
            ("capacity=0", 2, 2, 2, 0, 2, 2),
            ("logits_row_stride < capacity", 2, 2, 2, 2, 1, 2),
            ("out_row_stride < head_dim", 2, 2, 2, 2, 2, 1),
        ] {
            code!(why, 1, attention_softmax_weighted_sum_f32_device_u32(
                dummy.p(), dummy.p(), dummy.p(), q_head_count, q_heads_per_kv, head_dim, 2, dummy.p(), dummy.p(), capacity,
                logits_row_stride, out_row_stride
            ));
        }
        for (why, q_head_count, q_heads_per_kv, head_dim, seq_len, capacity, start_slot, out_row_stride) in [
            ("q_head_count=0", 0, 2, 2, 2, 2, 0, 2),
            ("q_heads_per_kv=0", 2, 0, 2, 2, 2, 0, 2),
            ("head_dim=0", 2, 2, 0, 2, 2, 0, 2),
            ("seq_len=0", 2, 2, 2, 0, 2, 0, 2),
            ("capacity=0", 2, 2, 2, 2, 0, 0, 2),
            ("start_slot >= capacity", 2, 2, 2, 2, 2, 2, 2),
            ("out_row_stride < head_dim", 2, 2, 2, 2, 2, 0, 1),
        ] {
            code!(why, 1, attention_seq_softmax_weighted_sum_f32(
                dummy.p(), dummy.p(), dummy.p(), dummy.p(), q_head_count, q_heads_per_kv, head_dim, 2, seq_len, start_slot, capacity,
                out_row_stride
            ));
        }
        for (why, query_count, q_head_count, head_dim, capacity) in
            [("query_count=0", 0, 2, 2, 2), ("q_head_count=0", 2, 0, 2, 2), ("head_dim=0", 2, 2, 0, 2), ("capacity=0", 2, 2, 2, 0)]
        {
            code!(why, 1, attention_seq_softmax_weighted_sum_rows_f32(
                dummy.p(), dummy.p(), dummy.p(), dummy.p(), query_count, q_head_count, 2, head_dim, 2, 2, 2, 0, capacity
            ));
            code!(why, 1, attention_seq_softmax_weighted_sum_rows_f32_device_u32(
                dummy.p(), dummy.p(), dummy.p(), dummy.p(), query_count, q_head_count, 2, head_dim, 2, 2, 2, dummy.p(), capacity
            ));
        }
        for (why, q_head_count, q_heads_per_kv, head_dim, capacity, out_row_stride) in [
            ("q_head_count=0", 0, 2, 2, 2, 2),
            ("q_heads_per_kv=0", 2, 0, 2, 2, 2),
            ("head_dim=0", 2, 2, 0, 2, 2),
            ("capacity=0", 2, 2, 2, 0, 2),
            ("out_row_stride < head_dim", 2, 2, 2, 2, 1),
        ] {
            code!(why, 1, attention_seq_softmax_weighted_sum_f32_device_u32(
                dummy.p(), dummy.p(), dummy.p(), dummy.p(), q_head_count, q_heads_per_kv, head_dim, 2, dummy.p(), capacity, out_row_stride
            ));
        }
        for (why, seq_len, num_heads, head_dim) in [("seq_len=0", 0, 2, 2), ("num_heads=0", 2, 0, 2), ("head_dim=0", 2, 2, 0)] {
            code!(why, 1, flash_attn_f32_packed(dummy.p(), dummy.p(), dummy.p(), dummy.p(), seq_len, num_heads, head_dim, 1.0));
        }
        for (why, group_count, groups_per_row, n, col_off) in
            [("group_count=0", 0, 2, 2, 0), ("groups_per_row=0", 2, 0, 2, 0), ("n=0", 2, 2, 0, 0), ("slab overrun", 2, 2, 2, 3)]
        {
            code!(why, 1, rms_norm_weighted_bf16slab_f32(dummy.p(), dummy.p(), dummy.p(), group_count, groups_per_row, 6, col_off, n, 1.0));
        }
        // The C launcher would enqueue an illegal memory access on a valid size.
        assert_eq!(
            unsafe { splash::copy_f32(std::ptr::null(), dummy.p(), 1, null_mut()) },
            1,
            "copy_f32 null input n=1 Splash return code [0]"
        );
    }
    #[cfg(makepad_ai_cuda_kernels)]
    struct Stream(cudaStream_t);

    #[cfg(makepad_ai_cuda_kernels)]
    impl Stream {
        fn new() -> Self {
            Self(makepad_ai_cuda::create_non_blocking_stream().unwrap())
        }
        fn sync(&self) {
            makepad_ai_cuda::synchronize_stream(self.0).unwrap();
        }
        fn capture(&self, launch: impl FnOnce()) -> makepad_ai_cuda::CudaGraphExec {
            use makepad_ai_cuda as cuda;
            cuda::begin_stream_capture(self.0, cuda::CUDA_STREAM_CAPTURE_MODE_THREAD_LOCAL).unwrap();
            launch();
            cuda::end_stream_capture(self.0).unwrap().instantiate().unwrap()
        }
    }

    #[cfg(makepad_ai_cuda_kernels)]
    impl Drop for Stream {
        fn drop(&mut self) {
            let _ = makepad_ai_cuda::destroy_stream(self.0);
        }
    }

    #[cfg(makepad_ai_cuda_kernels)]
    fn capture_step(_: &PtxDevice, step: impl FnOnce(cudaStream_t)) {
        use makepad_ai_cuda::launch_profile as profile;
        struct Cleanup;
        impl Drop for Cleanup {
            fn drop(&mut self) {
                profile::clear();
            }
        }
        let stream = Stream::new();
        let _cleanup = Cleanup;
        let tag = "rms_norm decode profile [0]";
        assert_eq!(profile::begin(2, stream.0), 0, "{tag} begin");
        let graph = stream.capture(|| {
            assert_eq!(profile::capture_start(), 0, "{tag} start");
            step(stream.0);
            assert_eq!(profile::capture_stop(), 0, "{tag} stop");
        });
        graph.launch(stream.0).unwrap();
        stream.sync();
        let (mut span, mut count) = (0., 0);
        assert_eq!(profile::end(&mut span, &mut count), 0, "{tag} end");
        assert!(span.is_finite() && span >= 0., "{tag} span {span}");
        assert_eq!(count, 1, "{tag} entry count");
        let t = profile::read(0).unwrap_or_else(|status| panic!("{tag} read: status {status}"));
        assert_eq!(t.name.to_bytes(), b"rms_norm", "{tag} name");
        assert_eq!((t.rows, t.cols), (4, 64), "{tag} shape");
        assert!(t.microseconds.is_finite() && t.microseconds >= 0., "{tag} duration {}", t.microseconds);
    }

    // The CUDA runtime graph wrappers are stubs in a driver-only build. Exercise the
    // same preloaded chain through the driver, as in coopmat_ptx's external-event test.
    #[cfg(not(makepad_ai_cuda_kernels))]
    fn capture_step(d: &PtxDevice, step: impl FnOnce(cudaStream_t)) {
        use std::ffi::{c_char, c_void};
        type Handle = *mut c_void;
        #[cfg(target_os = "linux")]
        #[link(name = "dl")]
        extern "C" {
            fn dlopen(name: *const c_char, flags: i32) -> Handle;
            fn dlsym(lib: Handle, name: *const c_char) -> Handle;
            fn dlclose(lib: Handle) -> i32;
        }
        #[cfg(target_os = "windows")]
        #[link(name = "kernel32")]
        extern "system" {
            fn GetModuleHandleA(name: *const c_char) -> Handle;
            fn GetProcAddress(lib: Handle, name: *const c_char) -> Handle;
        }
        unsafe {
            #[cfg(target_os = "linux")]
            let (lib, symbol) = (dlopen(c"libcuda.so.1".as_ptr(), 2), dlsym);
            // PtxDevice already owns a process-lifetime reference to the driver.
            #[cfg(target_os = "windows")]
            let (lib, symbol) = (GetModuleHandleA(c"nvcuda.dll".as_ptr()), GetProcAddress);
            assert!(!lib.is_null(), "decode graph driver [0]");
            macro_rules! function {
                ($name:literal,$($arg:ty),+) => {{
                    let sym = symbol(lib,$name.as_ptr());
                    assert!(!sym.is_null(),"decode graph {:?} [0]",$name);
                    std::mem::transmute::<Handle,unsafe extern "system" fn($($arg),*) -> i32>(sym)
                }};
            }
            let create_stream = function!(c"cuStreamCreate", *mut Handle, u32);
            let destroy_stream = function!(c"cuStreamDestroy_v2", Handle);
            let begin = function!(c"cuStreamBeginCapture_v2", Handle, i32);
            let end = function!(c"cuStreamEndCapture", Handle, *mut Handle);
            let instantiate = function!(c"cuGraphInstantiateWithFlags", *mut Handle, Handle, u64);
            let launch = function!(c"cuGraphLaunch", Handle, Handle);
            let free_graph = function!(c"cuGraphDestroy", Handle);
            let free_exec = function!(c"cuGraphExecDestroy", Handle);
            #[cfg(target_os = "linux")]
            assert_eq!(dlclose(lib), 0, "decode graph release driver reference [0]");
            let mut stream = null_mut();
            assert_eq!(create_stream(&mut stream, 1), 0, "decode graph create nonblocking stream [0]");
            let (mut graph, mut exec) = (null_mut(), null_mut());
            assert_eq!(begin(stream, 1), 0, "decode graph begin [0]");
            step(stream);
            assert_eq!(end(stream, &mut graph), 0, "decode graph end [0]");
            assert_eq!(instantiate(&mut exec, graph, 0), 0, "decode graph instantiate [0]");
            assert_eq!(free_graph(graph), 0, "decode graph destroy [0]");
            assert_eq!(launch(exec, stream), 0, "decode graph replay [0]");
            d.sync_stream(stream).unwrap();
            assert_eq!(free_exec(exec), 0, "decode graph release [0]");
            assert_eq!(destroy_stream(stream), 0, "decode graph release stream [0]");
        }
    }

    #[test]
    fn parity_ops_cuda_graph_capture_and_launch_profile() {
        let d = device();
        splash::preload_ops(0).expect("preload_ops decode graph");
        let mut rng = Rng(56);
        let x_host = rng.fs(4 * 64);
        let w_host = rng.fs(64);
        let qw_host: Vec<_> = (0..64).map(|_| bits(rng.f())).collect();
        let kw_host: Vec<_> = (0..64).map(|_| bits(rng.f())).collect();
        let (x, weights, qw, kw) = (Buf::of(&d, &x_host), Buf::of(&d, &w_host), Buf::of(&d, &qw_host), Buf::of(&d, &kw_host));
        let key: Vec<_> = (0..8 * 64).map(|_| bits(rng.f())).collect();
        let value: Vec<_> = (0..8 * 64).map(|_| bits(rng.f())).collect();
        let (zero, seq, ncol, mask, one) =
            (Buf::of(&d, &[0u32]), Buf::of(&d, &[8u32]), Buf::of(&d, &[64u32]), Buf::of(&d, &[13u32]), Buf::of(&d, &[1u32]));
        let outputs = || {
            [
                Buf::new(&d, 4 * 64 * 4),
                Buf::new(&d, 2 * 64 * 4),
                Buf::of(&d, &key),
                Buf::of(&d, &value),
                Buf::new(&d, 2 * 8 * 4),
                Buf::new(&d, 2 * 64 * 4),
                Buf::new(&d, 2 * 64 * 4),
                Buf::new(&d, 4),
            ]
        };
        let names = [
            "rms_norm",
            "qkv query",
            "qkv key",
            "qkv value",
            "attention logits after softmax",
            "attention weighted sum",
            "softmax rows",
            "masked argmax",
        ];
        // Position zero makes the rotation an identity. The two Q heads share K/V
        // and the GQA2 dispatch leaves probabilities in the logits allocation.
        let mut norm = Vec::new();
        let mut query = Vec::new();
        let mut keys: Vec<_> = key.iter().copied().map(bf).collect();
        let mut values: Vec<_> = value.iter().copied().map(bf).collect();
        for (row, x) in x_host.chunks_exact(64).enumerate() {
            let inv = inv_rms(x, 256);
            let projected: Vec<_> = x.iter().zip(&w_host).map(|(&v, &w)| v * inv * w).collect();
            let head_inv = inv_rms(&projected, 256);
            for (i, &v) in projected.iter().enumerate() {
                let v = v * head_inv;
                match row {
                    0 | 1 => query.push(trunc(trunc(v) * bf(qw_host[i]))),
                    2 => keys[i] = trunc(trunc(v) * bf(kw_host[i])),
                    _ => values[i * 8] = trunc(v),
                }
            }
            norm.extend(projected);
        }
        let (mut probs, mut attn, mut final_probs) = (Vec::new(), Vec::new(), Vec::new());
        for q in query.chunks_exact(64) {
            let logits: Vec<_> = (0..8)
                .map(|slot| {
                    trunc(block_sum(32, 128, |i, a| {
                        let k = &keys[slot * 64..];
                        a + q[2 * i].mul_add(k[2 * i], q[2 * i + 1] * k[2 * i + 1])
                    }))
                })
                .collect();
            let p: Vec<_> = softmax(&logits).into_iter().map(trunc).collect();
            let sum: Vec<_> = (0..64).map(|i| trunc(block_sum(8, 128, |t, a| p[t].mul_add(values[i * 8 + t], a)))).collect();
            final_probs.extend(softmax(&sum).into_iter().map(trunc));
            probs.extend(p);
            attn.extend(sum);
        }
        let index = (0..128).filter(|&i| i != 13).fold(0, |best, i| if final_probs[i] > final_probs[best] { i } else { best });
        let graph = outputs();
        let fields = [
            floats(&graph[0], norm, Cpu::Float),
            floats(&graph[1], query, Cpu::Bfloat),
            bfloat(&graph[2], "keys", keys),
            bfloat(&graph[3], "values", values),
            floats(&graph[4], probs, Cpu::Bfloat),
            floats(&graph[5], attn, Cpu::Bfloat),
            floats(&graph[6], final_probs, Cpu::Bfloat),
            Field {
                buf: &graph[7],
                label: "masked argmax",
                want: vec![index as f32],
                storage: Storage::Index,
                cpu: Cpu::Exact,
                slack: vec![],
            },
        ];
        let fields: Vec<_> = fields.into_iter().zip(names).map(|(f, label)| Field { label, ..f }).collect();
        verify("decode graph H2/Hkv1 D64 S8", &fields, || {
            let step = |o: &[Buf; 8], st: cudaStream_t| {
                let [norm, q, k, v, logits, attn, probs, index] = o;
                macro_rules! op {
                    ($op:ident($($a:expr),*)) => {
                        assert_eq!(call!($op($($a,)*st)),0,"{} decode graph launch [0]",stringify!($op))
                    };
                }
                op!(rms_norm_rows_weighted_f32_f32weights_precise(x.p(), weights.p(), norm.p(), 4, 64, 64, EPS));
                op!(qkv_norm_rope_cache_f32_device_u32(
                    norm.p(),
                    qw.p(),
                    kw.p(),
                    q.p(),
                    k.p(),
                    v.p(),
                    2,
                    1,
                    64,
                    0,
                    128,
                    192,
                    64,
                    10000.,
                    zero.p(),
                    EPS,
                    8
                ));
                op!(attention_logits_seq_f32_device_u32(q.p(), k.p(), logits.p(), 2, 2, 64, 512, seq.p(), zero.p(), 8, 8));
                op!(attention_softmax_weighted_sum_f32_device_u32(logits.p(), v.p(), attn.p(), 2, 2, 64, 512, seq.p(), zero.p(), 8, 8, 64));
                op!(softmax_rows_f32_device_u32(attn.p(), probs.p(), 2, 64, ncol.p()));
                op!(masked_argmax_f32_device_u32(probs.p(), mask.p(), one.p(), index.p(), 128));
            };
            d.sync_stream(null_mut()).unwrap();
            capture_step(&d, |st| step(&graph, st));
            let eager = outputs();
            step(&eager, null_mut());
            for (j, name) in names.iter().enumerate() {
                let bytes = graph[j].read();
                let other = eager[j].read();
                let word = if j == 2 || j == 3 { 2 } else { 4 };
                if let Some(i) = bytes.iter().zip(&other).position(|(a, b)| a != b) {
                    panic!("{name} decode graph vs eager [{}] byte {}", i / word, i % word);
                }
            }
            0
        });
    }
}
