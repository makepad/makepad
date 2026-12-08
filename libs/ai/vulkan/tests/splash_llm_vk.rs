#![cfg(target_os = "linux")]

use makepad_ai_vulkan::{Buffer, BufferKind, Device, Library};
use makepad_script::makepad_shader::shader_ir_spirv::spirv_val_env;

fn upload(device: &Device, values: &[f32]) -> Buffer {
    let bytes: Vec<_> = values.iter().flat_map(|x| x.to_le_bytes()).collect();
    let buffer = device.buffer(bytes.len() as u64, BufferKind::Device).unwrap();
    device.upload(&buffer, 0, &bytes).unwrap();
    buffer
}

fn read(device: &Device, buffer: &Buffer, n: usize) -> Vec<f32> {
    device
        .download(buffer, 0, n * 4)
        .unwrap()
        .chunks_exact(4)
        .map(|w| f32::from_le_bytes(w.try_into().unwrap()))
        .collect()
}

fn run(
    device: &Device,
    lib: &mut Library,
    name: &str,
    grid: [u32; 3],
    buffers: &[(&str, &Buffer)],
    integers: &[(&str, u32)],
    floats: &[(&str, f32)],
) {
    run_c(device, lib, name, &[], grid, buffers, integers, floats)
}

/// [`run`] for a specialization by pipeline constants (validated with spirv-val, push
/// constants within Vulkan's 128 bytes).
#[allow(clippy::too_many_arguments)]
fn run_c(
    device: &Device,
    lib: &mut Library,
    name: &str,
    constants: &[(&str, u32)],
    grid: [u32; 3],
    buffers: &[(&str, &Buffer)],
    integers: &[(&str, u32)],
    floats: &[(&str, f32)],
) {
    let compiled = lib.compile_for_device(device, name, constants).unwrap();
    spirv_val_env(compiled.code.as_spirv().unwrap(), "vulkan1.2").unwrap_or_else(|e| panic!("{name} {constants:?}: {e}"));
    assert!(compiled.layout.push_size <= 128, "{name} {constants:?}: {} push bytes", compiled.layout.push_size);
    let ker = device.kernel(&format!("{name}{constants:?}"), &compiled, None).unwrap();
    let mut args = ker.args();
    for &(k, b) in buffers {
        args = args.buffer(k, b.address);
    }
    for &(k, n) in integers {
        args = args.u32(k, n);
    }
    for &(k, v) in floats {
        args = args.f32(k, v);
    }
    let mut stream = device.stream(2).unwrap();
    stream.begin().unwrap();
    stream.dispatch(&args, grid);
    stream.submit_wait().unwrap();
}

#[test]
fn splash_vk_layer_norm_parity() {
    let dev = Device::shared().unwrap();
    let mut lib = Library::new(&[("llm.splash", include_str!("../kernels/llm.splash"))]).unwrap();
    let eps = 1e-5f32;
    // layer_norm and layer_norm_v4 (wg 256 at 384, wg 1024 at 4096, the vec4 loop at 8192),
    // in place and out of place.
    for (n, offset, alias, v4) in [
        (384, 0.0, false, false),
        (384, 1000.0, false, false),
        (384, 1000.0, true, false),
        (4096, 0.0, false, false),
        (384, 1000.0, false, true),
        (384, 1000.0, true, true),
        (4096, 0.0, false, true),
        (8192, 1000.0, false, true),
        (8192, 1000.0, true, true),
    ] {
        let values = if n == 4096 {
            let mut x = vec![0.0; n];
            x[0] = 10000.0 + 3.0 / 1024.0;
            x
        } else {
            (0..n).map(|i| offset + ((i * 73 % 109) as f32 - 51.3) / 37.0).collect()
        };
        let mean = values.iter().map(|&x| x as f64).sum::<f64>() / n as f64;
        let var = values.iter().map(|&x| (x as f64 - mean).powi(2)).sum::<f64>() / n as f64;
        let src = upload(&dev, &values);
        let separate = upload(&dev, &vec![f32::NAN; n]);
        let dst = if alias { &src } else { &separate };
        let stride = if v4 { n as u32 / 4 } else { n as u32 };
        let wg = if n / 4 <= 256 { 256 } else { 1024 };
        let (name, constants): (&str, &[(&str, u32)]) =
            if v4 { ("layer_norm_v4", &[("workgroup_size", wg)]) } else { ("layer_norm", &[]) };
        run_c(
            &dev,
            &mut lib,
            name,
            constants,
            [1, 1, 1],
            &[("x", &src), ("dst", dst)],
            &[
                ("ne0", n as u32),
                ("x_s1", stride),
                ("x_s2", stride),
                ("x_s3", stride),
                ("d_s1", stride),
                ("d_s2", stride),
                ("d_s3", stride),
            ],
            &[("eps", eps)],
        );
        for (i, got) in read(&dev, dst, n).into_iter().enumerate() {
            let want = (f64::from(values[i]) - mean) / (var + f64::from(eps)).sqrt();
            let error = (f64::from(got) - want).abs();
            let bound = 1e-5 * want.abs().max(1.0);
            assert!(error <= bound, "{name} n={n} offset={offset} alias={alias} [{i}] got {got} expected {want} error {error} bound {bound}");
        }
    }
}

fn check(label: &str, got: &[f32], expected: &[f64], tolerance: f64) {
    assert_eq!(got.len(), expected.len());
    for (i, (&a, &b)) in got.iter().zip(expected).enumerate() {
        assert!((f64::from(a) - b).abs() <= tolerance, "{label}[{i}] got {a} expected {b}");
    }
}

// Integral of exp(-t²) for the small activation inputs used here.
fn erf(x: f64) -> f64 {
    let mut power = x;
    let mut value = x;
    for k in 1..28 {
        power *= -x * x / f64::from(k);
        value += power / f64::from(2 * k + 1);
    }
    value * 2.0 / std::f64::consts::PI.sqrt()
}

#[test]
fn splash_vk_all_new_llm_kernels_parity() {
    let dev = Device::shared().unwrap();
    let mut lib = Library::new(&[("llm.splash", include_str!("../kernels/llm.splash"))]).unwrap();
    let values = [0.25, 0.5, 1.0, 1.5, 2.0, 2.5];
    let x = upload(&dev, &values);
    let dst = upload(&dev, &[f32::NAN; 6]);
    for op in [16, 64, 65, 66, 67, 68] {
        let expected: Vec<_> = values
            .iter()
            .map(|&v| {
                let v = f64::from(v);
                match op {
                    16 => 0.5 * v * (1.0 + erf(v / std::f64::consts::SQRT_2)),
                    64 => v.sin(),
                    65 => v.cos(),
                    66 => v * v,
                    67 => v.sqrt(),
                    68 => v.ln(),
                    _ => unreachable!(),
                }
            })
            .collect();
        run(
            &dev,
            &mut lib,
            "unary",
            [1, 1, 1],
            &[("x", &x), ("g", &x), ("bias", &x), ("dst", &dst)],
            &[("n", 6), ("groups_x", 1), ("op", op), ("gated", 0), ("g_width", 0), ("add_width", 0)],
            &[],
        );
        check("unary", &read(&dev, &dst, 6), &expected, 1e-5);
        if op == 16 {
            run(
                &dev,
                &mut lib,
                "glu",
                [1, 1, 1],
                &[("a", &x), ("b", &x), ("dst", &dst)],
                &[("n", 6), ("groups_x", 1), ("op", 4)],
                &[],
            );
            let gated: Vec<_> = expected.iter().zip(values).map(|(a, b)| a * f64::from(b)).collect();
            check("glu", &read(&dev, &dst, 6), &gated, 1e-5);
        }
    }
    run(
        &dev,
        &mut lib,
        "unary_mul_strided",
        [1, 1, 1],
        &[("x", &x), ("g", &x), ("dst", &dst)],
        &[("total", 4), ("ncols", 2), ("op", 66), ("o0", 3), ("o1", 2)],
        &[],
    );
    check("unary_mul_strided", &read(&dev, &dst, 4), &[0.25f64.powi(3), 0.125, 2.25, 6.0], 1e-5);
    run(
        &dev,
        &mut lib,
        "binary_4d",
        [1, 1, 1],
        &[("a", &x), ("b", &x), ("dst", &dst)],
        &[
            ("op", 1),
            ("total", 6),
            ("ne0", 3),
            ("ne1", 2),
            ("ne2", 1),
            ("b_ne0", 3),
            ("b_ne1", 1),
            ("b_ne2", 1),
            ("b_ne3", 1),
            ("a_s0", 1),
            ("a_s1", 3),
            ("a_s2", 6),
            ("a_s3", 6),
            ("b_s0", 1),
            ("b_s1", 3),
            ("b_s2", 3),
            ("b_s3", 3),
            ("d_s0", 1),
            ("d_s1", 3),
            ("d_s2", 6),
            ("d_s3", 6),
        ],
        &[],
    );
    check("binary_4d", &read(&dev, &dst, 6), &[0., 0., 0., 1.25, 1.5, 1.5], 0.);
    for add in [0, 1] {
        run(
            &dev,
            &mut lib,
            "rms_norm_mul_4d",
            [2, 1, 1],
            &[("x", &x), ("mul", &x), ("add", &x), ("dst", &dst)],
            &[
                ("ncols", 3),
                ("x_s1", 3),
                ("x_s2", 6),
                ("x_s3", 6),
                ("d_s1", 3),
                ("d_s2", 6),
                ("d_s3", 6),
                ("mul_s1", 3),
                ("mul_s2", 3),
                ("mul_s3", 3),
                ("mul_ne0", 3),
                ("mul_ne1", 1),
                ("mul_ne2", 1),
                ("mul_ne3", 1),
                ("has_add", add),
                ("add_s1", 3),
                ("add_s2", 3),
                ("add_s3", 3),
                ("add_ne0", 3 * add),
                ("add_ne1", add),
                ("add_ne2", add),
                ("add_ne3", add),
            ],
            &[("eps", 1e-5)],
        );
        let mut expected = Vec::new();
        for row in values.chunks(3) {
            let rms = (row.iter().map(|&v| f64::from(v).powi(2)).sum::<f64>() / 3.0 + 1e-5).sqrt();
            for (c, &v) in row.iter().enumerate() {
                expected
                    .push(f64::from(v) * f64::from(values[c]) / rms + f64::from(add) * f64::from(values[c]));
            }
        }
        check("rms_norm_mul_4d", &read(&dev, &dst, 6), &expected, 1e-5);
    }
    let mask =
        upload(&dev, &[0., 0., f32::NEG_INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY]);
    run(
        &dev,
        &mut lib,
        "softmax_mask",
        [2, 1, 1],
        &[("x", &x), ("mask", &mask), ("dst", &dst)],
        &[
            ("ncols", 3),
            ("has_mask", 1),
            ("x_s1", 3),
            ("x_s2", 6),
            ("mask_s1", 3),
            ("mask_s2", 6),
            ("mask_ne1", 2),
            ("mask_ne2", 1),
            ("d_s1", 3),
            ("d_s2", 6),
        ],
        &[("scale", 0.5)],
    );
    let a = 1.0 / (1.0 + 0.125f64.exp());
    let softmax = read(&dev, &dst, 6);
    check("softmax_mask", &softmax, &[a, 1.0 - a, 0., 0., 0., 0.], 1e-5);
    assert_eq!(&softmax[3..], &[0.; 3]);

    for name in [
        "gated_delta_net",
        "gated_delta_net_v4",
        "gated_delta_net_checkpoints",
        "gated_delta_net_v4_checkpoints",
        "gdn_legacy",
    ] {
        let k = lib.compile_for_device(&dev, name, &[]).unwrap();
        assert!(k.layout.push_size <= if name == "gdn_legacy" { 120 } else { 128 });
        spirv_val_env(k.code.as_spirv().unwrap(), "vulkan1.2").unwrap();
    }
    let sv = 5usize;
    let qk = upload(&dev, &[0.5; 5]);
    let v = upload(&dev, &[1., 2., 3., 4., 5.]);
    let beta = upload(&dev, &[0.5]);
    let g = upload(&dev, &[0.0]);
    let state = upload(&dev, &vec![0.25; sv * sv]);
    let output = upload(&dev, &vec![f32::NAN; sv + sv * sv]);
    run(
        &dev,
        &mut lib,
        "gdn_legacy",
        [2, 1, 1],
        &[("q", &qk), ("k", &qk), ("v", &v), ("g", &g), ("beta", &beta), ("state", &state), ("dst", &output)],
        &[
            ("sv", 5),
            ("h", 1),
            ("n_tokens", 1),
            ("n_seqs", 1),
            ("sq1", 5),
            ("sq2", 5),
            ("sq3", 5),
            ("sv1", 5),
            ("sv2", 5),
            ("sv3", 5),
            ("sb1", 1),
            ("sb2", 1),
            ("sb3", 1),
            ("neqk1", 1),
            ("rq3", 1),
            ("kda", 0),
        ],
        &[],
    );
    let mut expected = vec![0.0; sv + sv * sv];
    for c in 0..sv {
        let updated = 0.25 + 0.25 * (c as f64 + 1.0 - 0.625);
        expected[c] = 2.5 * updated / 5.0f64.sqrt();
        expected[sv + c * sv..sv + (c + 1) * sv].fill(updated);
    }
    check("gdn_legacy", &read(&dev, &output, expected.len()), &expected, 2e-4);
}

fn vals(n: usize) -> Vec<f32> {
    (0..n).map(|i| ((i * 13 + 5) % 31) as f32 / 16. - 0.875).collect()
}

fn act(op: u32, v: f64) -> f64 {
    match op {
        0 => v.abs(),
        1 => if v == 0. { 0. } else { v.signum() },
        2 => -v,
        3 => if v > 0. { 1. } else { 0. },
        4 => v.tanh(),
        5 => if v > 0. { v } else { v.exp_m1() },
        6 => v.max(0.),
        7 => 1. / (1. + (-v).exp()),
        8 => 0.5 * v * (1. + (0.7978845608028654 * (v + 0.044715 * v.powi(3))).tanh()),
        9 => v / (1. + (-1.702 * v).exp()),
        10 => v / (1. + (-v).exp()),
        11 => v * ((v + 3.) / 6.).clamp(0., 1.),
        12 => ((v + 3.) / 6.).clamp(0., 1.),
        13 => v.exp(),
        14 => v.exp_m1(),
        15 => if v > 20. { v } else { v.exp().ln_1p() },
        16 => 0.5 * v * (1. + erf(v / std::f64::consts::SQRT_2)),
        64 => v.sin(),
        65 => v.cos(),
        66 => v * v,
        67 => v.sqrt(),
        68 => v.ln(),
        _ => unreachable!(),
    }
}

fn check_rel(label: &str, got: &[f32], expected: &[f64], tolerance: f64) {
    assert_eq!(got.len(), expected.len(), "{label}");
    for (i, (&a, &b)) in got.iter().zip(expected).enumerate() {
        assert!((f64::from(a) - b).abs() <= tolerance * b.abs().max(1.0), "{label}[{i}] got {a} expected {b}");
    }
}

#[test]
fn splash_vk_slice4b_vectorized_kernels_parity() {
    let dev = Device::shared().unwrap();
    let mut lib = Library::new(&[("llm.splash", include_str!("../kernels/llm.splash"))]).unwrap();
    const WG: &str = "workgroup_size";
    // norm_v4: 128 columns (one vec4 per invocation at every wg) and 8192 (the row loop).
    for n in [128usize, 8192] {
        let rows = 2;
        let data = vals(n * rows);
        let x = upload(&dev, &data);
        let dst = upload(&dev, &vec![f32::NAN; n * rows]);
        let n4 = (n / 4) as u32;
        for wg in [32, 256, 1024] {
            for l2 in [0, 1] {
                run_c(
                    &dev,
                    &mut lib,
                    "norm_v4",
                    &[(WG, wg), ("l2_const", l2)],
                    [rows as u32, 1, 1],
                    &[("x", &x), ("dst", &dst)],
                    &[("ne0", n as u32), ("x_s1", n4), ("x_s2", 0), ("x_s3", 0), ("d_s1", n4), ("d_s2", 0), ("d_s3", 0)],
                    &[("eps", 1e-5)],
                );
                let mut want = Vec::new();
                for row in data.chunks(n) {
                    let sum = row.iter().map(|&v| f64::from(v).powi(2)).sum::<f64>();
                    let d = if l2 == 1 { sum.sqrt().max(1e-5) } else { (sum / n as f64 + 1e-5).sqrt() };
                    want.extend(row.iter().map(|&v| f64::from(v) / d));
                }
                check_rel(&format!("norm_v4 n={n} wg={wg} l2={l2}"), &read(&dev, &dst, n * rows), &want, 1e-5);
            }
        }
        // rms_norm_mul_4d_v4 with and without the add.
        let mul = upload(&dev, &vals(n + 3)[3..]);
        let add = upload(&dev, &vals(n + 7)[7..]);
        let (mv, av) = (vals(n + 3)[3..].to_vec(), vals(n + 7)[7..].to_vec());
        for has_add in [0u32, 1] {
            run_c(
                &dev,
                &mut lib,
                "rms_norm_mul_4d_v4",
                &[(WG, 256), ("has_add_const", has_add)],
                [rows as u32, 1, 1],
                &[("x", &x), ("mul", &mul), ("add", &add), ("dst", &dst)],
                &[
                    ("ncols", n as u32), ("x_s1", n4), ("x_s2", 0), ("x_s3", 0), ("d_s1", n4), ("d_s2", 0), ("d_s3", 0),
                    ("mul_s1", 0), ("mul_s2", 0), ("mul_s3", 0), ("mul_ne0_4", n4), ("mul_ne1", 1), ("mul_ne2", 1), ("mul_ne3", 1),
                    ("add_s1", 0), ("add_s2", 0), ("add_s3", 0), ("add_ne0_4", n4), ("add_ne1", 1), ("add_ne2", 1), ("add_ne3", 1),
                ],
                &[("eps", 1e-5)],
            );
            let mut want = Vec::new();
            for row in data.chunks(n) {
                let d = (row.iter().map(|&v| f64::from(v).powi(2)).sum::<f64>() / n as f64 + 1e-5).sqrt();
                want.extend(row.iter().enumerate().map(|(c, &v)| {
                    f64::from(v) / d * f64::from(mv[c]) + if has_add == 1 { f64::from(av[c]) } else { 0. }
                }));
            }
            check_rel(&format!("rms_norm_mul_4d_v4 n={n} add={has_add}"), &read(&dev, &dst, n * rows), &want, 1e-5);
        }
    }
    // softmax_mask_v4: causal rows of 1024 and a fully masked last row (exact zeros).
    let (cols, rows) = (1024usize, 3usize);
    let data = vals(cols * rows);
    let mask: Vec<_> = (0..cols * rows)
        .map(|i| if i / cols == rows - 1 || i % cols > cols / 2 + i / cols { f32::NEG_INFINITY } else { 0. })
        .collect();
    let (x, m, dst) = (upload(&dev, &data), upload(&dev, &mask), upload(&dev, &vec![f32::NAN; cols * rows]));
    let mut want = Vec::new();
    for r in 0..rows {
        let e: Vec<_> = (0..cols).map(|c| (f64::from(data[r * cols + c]) * 0.25 + f64::from(mask[r * cols + c])).exp()).collect();
        let total: f64 = e.iter().sum();
        want.extend(e.iter().map(|v| if total > 0. { v / total } else { 0. }));
    }
    let c4 = (cols / 4) as u32;
    for wg in [32, 256] {
        run_c(
            &dev,
            &mut lib,
            "softmax_mask_v4",
            &[(WG, wg)],
            [rows as u32, 1, 1],
            &[("x", &x), ("mask", &m), ("dst", &dst)],
            &[
                ("ncols", cols as u32), ("x_s1", c4), ("x_s2", 0), ("mask_s1", c4), ("mask_s2", 0),
                ("mask_ne1", rows as u32), ("mask_ne2", 1), ("d_s1", c4), ("d_s2", 0),
            ],
            &[("scale", 0.25)],
        );
        let got = read(&dev, &dst, cols * rows);
        check_rel(&format!("softmax_mask_v4 wg={wg}"), &got, &want, 1e-5);
        assert!(got[(rows - 1) * cols..].iter().all(|v| v.to_bits() == 0), "softmax_mask_v4 wg={wg}: masked row");
    }
    // glu_v4 and unary_v4 on 1024 values.
    let n = 1024usize;
    let a = vals(n);
    let b: Vec<_> = a.iter().rev().copied().collect();
    let pos: Vec<_> = a.iter().map(|v| v.abs() + 0.125).collect();
    let (xa, xb, xp, dst) = (upload(&dev, &a), upload(&dev, &b), upload(&dev, &pos), upload(&dev, &vec![f32::NAN; n]));
    for (op, act_op) in [(0, 6), (1, 8), (2, 10), (4, 16), (5, 9)] {
        run_c(&dev, &mut lib, "glu_v4", &[("op", op)], [1, 1, 1], &[("a", &xa), ("b", &xb), ("dst", &dst)], &[("n4", n as u32 / 4)], &[]);
        let want: Vec<_> = a.iter().zip(&b).map(|(&v, &w)| act(act_op, v.into()) * f64::from(w)).collect();
        check_rel(&format!("glu_v4 op={op}"), &read(&dev, &dst, n), &want, 1e-5);
    }
    for op in (0..=16).chain(64..=68) {
        let (src, input) = if matches!(op, 67 | 68) { (&xp, &pos) } else { (&xa, &a) };
        run_c(&dev, &mut lib, "unary_v4", &[("op", op)], [1, 1, 1], &[("x", src), ("dst", &dst)], &[("n4", n as u32 / 4)], &[]);
        let want: Vec<_> = input.iter().map(|&v| act(op, v.into())).collect();
        check_rel(&format!("unary_v4 op={op}"), &read(&dev, &dst, n), &want, 1e-5);
    }
    // binary_v4: a [16, 3], b [16, 1] (row broadcast) or [8, 1] repeated along the row.
    let a = vals(48);
    let xa = upload(&dev, &a);
    for (b_ne0, b_col_bc) in [(16usize, 0u32), (8, 1)] {
        let bv: Vec<_> = vals(b_ne0 + 11)[11..].iter().map(|v| v + 2.0).collect();
        let xb = upload(&dev, &bv);
        let dst = upload(&dev, &[f32::NAN; 48]);
        for op in 0..4u32 {
            run_c(
                &dev,
                &mut lib,
                "binary_v4",
                &[("op", op), (WG, 32), ("b_col_bc", b_col_bc)],
                [3, 1, 1],
                &[("a", &xa), ("b", &xb), ("dst", &dst)],
                &[
                    ("ne0_4", 4), ("b_ne0_4", b_ne0 as u32 / 4), ("b_ne1", 1), ("b_ne2", 1), ("b_ne3", 1),
                    ("a_s1", 4), ("a_s2", 0), ("a_s3", 0), ("b_s1", 0), ("b_s2", 0), ("b_s3", 0), ("d_s1", 4), ("d_s2", 0), ("d_s3", 0),
                ],
                &[],
            );
            let want: Vec<_> = a
                .iter()
                .enumerate()
                .map(|(i, &v)| {
                    let (v, w) = (f64::from(v), f64::from(bv[i % 16 % b_ne0]));
                    [v + w, v - w, v * w, v / w][op as usize]
                })
                .collect();
            check_rel(&format!("binary_v4 op={op} b_col_bc={b_col_bc}"), &read(&dev, &dst, 48), &want, 1e-6);
        }
    }
    // ssm_conv_batched: C = T = 37 (partial tiles), d_conv 4 (conv4) and 3 (the loop).
    let (inner, t) = (37usize, 37usize);
    for (dc, conv4) in [(4usize, 1u32), (3, 0)] {
        let len = dc - 1 + t;
        let src = vals(len * inner);
        let w = vals(dc * inner + 2)[2..].to_vec();
        let (xs, xw, dst) = (upload(&dev, &src), upload(&dev, &w), upload(&dev, &vec![f32::NAN; inner * t]));
        for silu in [0u32, 1] {
            run_c(
                &dev,
                &mut lib,
                "ssm_conv_batched",
                &[("conv4", conv4), ("silu", silu)],
                [inner.div_ceil(32) as u32, t.div_ceil(32) as u32, 1],
                &[("src", &xs), ("w", &xw), ("dst", &dst)],
                &[
                    ("d_conv", dc as u32), ("d_inner", inner as u32), ("n_tokens", t as u32), ("s_nb0", 1),
                    ("s_nb1", len as u32), ("s_nb2", (len * inner) as u32), ("w_nb1", dc as u32), ("d_nb0", 1),
                    ("d_nb1", inner as u32), ("d_nb2", (inner * t) as u32),
                ],
                &[],
            );
            let mut want = Vec::new();
            for j in 0..t {
                for c in 0..inner {
                    let v: f64 = (0..dc).map(|k| f64::from(src[c * len + j + k]) * f64::from(w[c * dc + k])).sum();
                    want.push(if silu == 1 { v / (1. + (-v).exp()) } else { v });
                }
            }
            check_rel(&format!("ssm_conv_batched d_conv={dc} silu={silu}"), &read(&dev, &dst, inner * t), &want, 1e-5);
        }
    }
    // gated_delta_net_v4_vecg(_checkpoints): sv 128, a vec4 gate per row, 128 push bytes.
    let (sv, h, tokens) = (128usize, 2usize, 3usize);
    let blocks = h * tokens;
    let q = upload(&dev, &vec![0.125; sv * tokens]);
    let k = upload(&dev, &vec![0.0625; sv * tokens]);
    let vv: Vec<_> = (0..blocks * sv).map(|i| vals(64)[i % 64]).collect();
    let v = upload(&dev, &vv);
    let gates: Vec<_> = (0..sv * blocks).map(|i| -0.5 - (i % 3) as f32 / 8.).collect();
    let g = upload(&dev, &gates);
    let beta = upload(&dev, &vec![0.25; blocks]);
    for checkpoints in [false, true] {
        let name = if checkpoints { "gated_delta_net_v4_vecg_checkpoints" } else { "gated_delta_net_v4_vecg" };
        let state = upload(&dev, &vec![0.03125; sv * sv * h]);
        let out_len = blocks * sv + sv * sv * h * if checkpoints { tokens } else { 1 };
        let dst = upload(&dev, &vec![f32::NAN; out_len]);
        run_c(
            &dev,
            &mut lib,
            name,
            &[],
            [(sv / 4) as u32, h as u32, 1],
            &[("q4", &q), ("k4", &k), ("v", &v), ("g4", &g), ("beta", &beta), ("state4", &state), ("dst", &dst), ("dst4", &dst)],
            &[
                ("sv", sv as u32), ("h", h as u32), ("n_tokens", tokens as u32), ("n_seqs", 1), ("gate_g", sv as u32),
                ("q_heads", 1), ("k_heads", 1), ("q_h", 0), ("q_t", sv as u32), ("q_s", 0), ("k_h", 0), ("k_t", sv as u32),
                ("k_s", 0), ("v_h", sv as u32), ("v_t", (sv * h) as u32), ("v_s", 0),
            ],
            &[],
        );
        let mut state = vec![0.03125f64; sv * sv * h];
        let mut want = vec![0.; blocks * sv];
        let mut snapshots = Vec::new();
        for block in 0..blocks {
            for c in 0..sv {
                let at = ((block % h) * sv + c) * sv;
                let column = &mut state[at..at + sv];
                for (r, value) in column.iter_mut().enumerate() {
                    *value *= f64::from(gates[block * sv + r]).exp();
                }
                let delta = (f64::from(vv[block * sv + c]) - 0.0625 * column.iter().sum::<f64>()) * 0.25;
                for value in column.iter_mut() {
                    *value += 0.0625 * delta;
                }
                want[block * sv + c] = 0.125 * column.iter().sum::<f64>() / (sv as f64).sqrt();
            }
            if block % h == h - 1 {
                snapshots.push(state.clone());
            }
        }
        if checkpoints {
            for snapshot in snapshots {
                want.extend(snapshot);
            }
        } else {
            want.extend(state);
        }
        check(name, &read(&dev, &dst, out_len), &want, 2e-4);
    }
}
