#![cfg(target_os = "macos")]

use makepad_ai_llm::metal_compiled::{execute_compiled_graph, prepare_graph, MetalGraphSession};
use makepad_ai_llm::{BufferUsage, Context, Graph, InitParams, TensorId, TensorType};
use makepad_ai_metal::splash_library::{set_splash_mode_override, SplashMetalLibrary, SplashOpMode};
use makepad_ai_metal::{BufferStorageMode, MetalRuntime};
use std::sync::Mutex;

static MODES: Mutex<()> = Mutex::new(());

struct ResetMode;
impl Drop for ResetMode {
    fn drop(&mut self) {
        set_splash_mode_override(None);
    }
}

fn run(runtime: &MetalRuntime, ctx: &Context, root: TensorId, mode: SplashOpMode) -> Vec<f32> {
    set_splash_mode_override(Some(mode));
    let mut graph = Graph::new();
    graph.build_forward_expand(ctx, root).unwrap();
    let prepared = prepare_graph(ctx, &graph, runtime.features()).unwrap();
    let session = MetalGraphSession::from_runtime(
        runtime.clone(),
        ctx,
        &prepared,
        BufferStorageMode::Private,
        BufferStorageMode::Private,
    )
    .unwrap();
    let graph = execute_compiled_graph(runtime, ctx, session.compiled(), &[], &[root]).unwrap();
    graph.outputs[&root].chunks_exact(4).map(|p| f32::from_le_bytes(p.try_into().unwrap())).collect()
}

#[test]
fn splash_metal_layer_norm_parity() {
    let _mode = MODES.lock().unwrap_or_else(|e| e.into_inner());
    let _reset = ResetMode;
    let runtime = MetalRuntime::new().unwrap();
    // 384: layer_norm_v4 at wg 256; 385: the scalar layer_norm; 4096: the outlier at wg 1024
    // (one vec4 per invocation); 8192: the vec4 loop (n4 > 1024); in place and out of place.
    for (n, offset, alias) in [
        (384, 0.0, false),
        (384, 1000.0, false),
        (384, 1000.0, true),
        (385, 1000.0, false),
        (4096, 0.0, false),
        (8192, 1000.0, false),
        (8192, 1000.0, true),
    ] {
        let values = if n == 4096 {
            let mut x = vec![0.0; n];
            x[0] = 10000.0 + 3.0 / 1024.0;
            x
        } else {
            (0..n).map(|i| offset + ((i * 73 % 109) as f32 - 51.3) / 37.0).collect()
        };
        let eps = 1e-5f32;
        let mean = values.iter().map(|&x| x as f64).sum::<f64>() / n as f64;
        let var = values.iter().map(|&x| (x as f64 - mean).powi(2)).sum::<f64>() / n as f64;
        let mut ctx = Context::new(InitParams { mem_size: 1 << 21, mem_buffer: None, no_alloc: false });
        let src = ctx.new_named_tensor("x", TensorType::F32, 1, &[n as i64], BufferUsage::Weights).unwrap();
        let data = ctx.tensor_data_mut(src).unwrap();
        for (dst, x) in data.chunks_exact_mut(4).zip(&values) {
            dst.copy_from_slice(&x.to_le_bytes());
        }
        let root =
            if alias { ctx.norm_inplace(src, eps) } else { ctx.norm_eps(src, eps, BufferUsage::Activations) }
                .unwrap();
        let out = run(&runtime, &ctx, root, SplashOpMode::Splash);
        let auto = run(&runtime, &ctx, root, SplashOpMode::Auto);
        assert!(bits(&auto) == bits(&out), "n={n} offset={offset} alias={alias}: Auto does not run the Splash kernel");
        let legacy = (offset == 0.0 && n == 384).then(|| run(&runtime, &ctx, root, SplashOpMode::Legacy));
        assert_eq!(out.len(), n);
        let kernel = if n % 4 == 0 { "layer_norm_v4" } else { "layer_norm" };
        for (i, &got) in out.iter().enumerate() {
            let want = (values[i] as f64 - mean) / (var + eps as f64).sqrt();
            let error = (f64::from(got) - want).abs();
            let bound = 1e-5 * want.abs().max(1.0);
            assert!(error <= bound, "n={n} offset={offset} alias={alias} [{i}] got {} expected {want} error {error} bound {bound}\n{}",
                f64::from(got), SplashMetalLibrary::new_llm().unwrap().compile_msl(kernel, &[])
                    .unwrap().code.as_text().unwrap());
            if let Some(legacy) = &legacy {
                assert!((got - legacy[i]).abs() <= 1e-5);
            }
        }
    }
}

use makepad_ai_llm::{GluOp, Op, UnaryOp, GGML_ROPE_TYPE_IMROPE, GGML_ROPE_TYPE_MROPE, GGML_ROPE_TYPE_NEOX};

fn bits(v: &[f32]) -> Vec<u32> {
    v.iter().map(|x| x.to_bits()).collect()
}
const ACT: BufferUsage = BufferUsage::Activations;

fn context(bytes: usize) -> Context {
    Context::new(InitParams { mem_size: bytes, mem_buffer: None, no_alloc: false })
}

fn tensor(ctx: &mut Context, name: &str, ty: TensorType, dims: &[i64]) -> TensorId {
    ctx.new_named_tensor(name, ty, dims.len(), dims, BufferUsage::Weights).unwrap()
}

fn input(ctx: &mut Context, name: &str, dims: &[i64], data: &[f32]) -> TensorId {
    let id = tensor(ctx, name, TensorType::F32, dims);
    let bytes = ctx.tensor_data_mut(id).unwrap();
    assert_eq!(bytes.len(), data.len() * 4);
    for (p, v) in bytes.chunks_exact_mut(4).zip(data) {
        p.copy_from_slice(&v.to_le_bytes());
    }
    id
}

fn parity(
    runtime: &MetalRuntime,
    ctx: &Context,
    root: TensorId,
    name: &str,
    want: &[f64],
    tol: f64,
    masked_row: Option<std::ops::Range<usize>>,
) {
    let gpu = run(runtime, ctx, root, SplashOpMode::Splash);
    let other = run(runtime, ctx, root, SplashOpMode::Legacy);
    let auto = run(runtime, ctx, root, SplashOpMode::Auto);
    assert!(bits(&auto) == bits(&gpu), "{name}: Auto does not run the Splash kernel");
    assert_eq!(gpu.len(), want.len(), "{name}");
    assert_eq!(other.len(), gpu.len(), "{name}");
    for (i, (&v, &w)) in gpu.iter().zip(want).enumerate() {
        if masked_row.as_ref().is_some_and(|r| r.contains(&i)) {
            assert_eq!(v, 0.0, "{name}[{i}] fully masked");
        } else {
            assert!((f64::from(v) - w).abs() <= tol * w.abs().max(1.0), "{name}[{i}] got {v} CPU {w}");
            if ctx.tensor(root).unwrap().op == Op::Div {
                assert!(v.to_bits().abs_diff(other[i].to_bits()) <= 2, "{name}[{i}] exceeds two ULP");
            }
            assert!(f64::from((v - other[i]).abs()) <= tol, "{name}[{i}] Splash {v} legacy {}", other[i]);
        }
    }
}

fn activation(op: UnaryOp, v: f64) -> f64 {
    match op {
        UnaryOp::Abs => v.abs(),
        UnaryOp::Sgn => {
            if v == 0. {
                0.
            } else {
                v.signum()
            }
        }
        UnaryOp::Neg => -v,
        UnaryOp::Step => {
            if v > 0. {
                1.
            } else {
                0.
            }
        }
        UnaryOp::Tanh => v.tanh(),
        UnaryOp::Elu => {
            if v > 0. {
                v
            } else {
                v.exp_m1()
            }
        }
        UnaryOp::Relu => v.max(0.),
        UnaryOp::Sigmoid => 1. / (1. + (-v).exp()),
        UnaryOp::Gelu => 0.5 * v * (1. + (0.7978845608028654 * (v + 0.044715 * v.powi(3))).tanh()),
        UnaryOp::GeluQuick => v / (1. + (-1.702 * v).exp()),
        UnaryOp::Silu => v / (1. + (-v).exp()),
        UnaryOp::Hardswish => v * ((v + 3.) / 6.).clamp(0., 1.),
        UnaryOp::Hardsigmoid => ((v + 3.) / 6.).clamp(0., 1.),
        UnaryOp::Exp => v.exp(),
        UnaryOp::Expm1 => v.exp_m1(),
        UnaryOp::SoftPlus => v.exp().ln_1p(),
        UnaryOp::GeluErf => {
            let t = v / std::f64::consts::SQRT_2;
            let mut power = t;
            let mut sum = t;
            for k in 1..28 {
                power *= -t * t / f64::from(k);
                sum += power / f64::from(2 * k + 1);
            }
            0.5 * v * (1. + sum * 2. / std::f64::consts::PI.sqrt())
        }
        _ => unreachable!(),
    }
}

fn standalone(ctx: &mut Context, x: TensorId, op: Op) -> TensorId {
    let desc = ctx.tensor(x).unwrap().desc.clone();
    ctx.new_op_tensor(desc, op, &[x]).unwrap()
}

#[test]
fn splash_metal_all_migrated_ops_parity() {
    let _mode = MODES.lock().unwrap_or_else(|e| e.into_inner());
    let _reset = ResetMode;
    let rt = MetalRuntime::new().unwrap();
    let mut ctx = context(16 << 20);
    let a: Vec<_> = (0..64).map(|i| ((i * 11 % 31) as f32 - 15.) / 8.).collect();
    let weights: Vec<_> = a.iter().rev().map(|x| x.abs() + 0.125).collect();
    let x = input(&mut ctx, "x", &[8, 2, 2, 2], &a);
    let gate = input(&mut ctx, "gate", &[8, 2, 2, 2], &weights);
    for l2 in [false, true] {
        let root = if l2 { ctx.l2_norm_eps(x, 1e-5, ACT) } else { ctx.rms_norm_eps(x, 1e-5, ACT) }.unwrap();
        let mut want = Vec::new();
        for row in a.chunks(8) {
            let sum = row.iter().map(|&v| f64::from(v).powi(2)).sum::<f64>();
            let divisor = if l2 { sum.sqrt().max(1e-5) } else { (sum / 8. + 1e-5).sqrt() };
            want.extend(row.iter().map(|&v| f64::from(v) / divisor));
        }
        parity(&rt, &ctx, root, "norm", &want, 1e-5, None);
        if !l2 {
            let weight = input(&mut ctx, "rms_weight", &[8], &weights[..8]);
            let bias = input(&mut ctx, "rms_bias", &[8], &weights[8..16]);
            let product = ctx.binary_like_a(Op::Mul, root, weight, ACT).unwrap();
            let product_ref: Vec<_> =
                want.iter().enumerate().map(|(i, v)| v * f64::from(weights[i % 8])).collect();
            parity(&rt, &ctx, product, "RMSNorm * Mul", &product_ref, 1e-5, None);
            let sum = ctx.binary_like_a(Op::Add, product, bias, ACT).unwrap();
            let sum_ref: Vec<_> =
                product_ref.iter().enumerate().map(|(i, v)| v + f64::from(weights[8 + i % 8])).collect();
            parity(&rt, &ctx, sum, "RMSNorm * Mul + Add", &sum_ref, 1e-5, None);
        }
    }
    let unary_ops = [(Op::Sin, 64), (Op::Cos, 65), (Op::Sqr, 66), (Op::Sqrt, 67), (Op::Log, 68)];
    for (op, code) in unary_ops {
        let root = standalone(&mut ctx, gate, op);
        let want: Vec<_> = weights
            .iter()
            .map(|&v| {
                let v = f64::from(v);
                match code {
                    64 => v.sin(),
                    65 => v.cos(),
                    66 => v * v,
                    67 => v.sqrt(),
                    _ => v.ln(),
                }
            })
            .collect();
        parity(&rt, &ctx, root, op.name(), &want, if code == 66 { 0. } else { 1e-5 }, None);
    }
    for code in 0..=16 {
        let op = UnaryOp::from_u32(code).unwrap();
        let root = ctx.unary(x, op, ACT).unwrap();
        let want: Vec<_> = a.iter().map(|&v| activation(op, f64::from(v))).collect();
        let exact = matches!(op, UnaryOp::Abs | UnaryOp::Neg | UnaryOp::Relu | UnaryOp::Step | UnaryOp::Sgn);
        parity(&rt, &ctx, root, &format!("{op:?}"), &want, if exact { 0.0 } else { 1e-5 }, None);
    }
    for (glu, op) in [
        (GluOp::Reglu, UnaryOp::Relu),
        (GluOp::Geglu, UnaryOp::Gelu),
        (GluOp::Swiglu, UnaryOp::Silu),
        (GluOp::GegluErf, UnaryOp::GeluErf),
        (GluOp::GegluQuick, UnaryOp::GeluQuick),
    ] {
        let root = ctx.glu_split(x, gate, glu, ACT).unwrap();
        let want: Vec<_> =
            a.iter().zip(&weights).map(|(&v, &b)| activation(op, f64::from(v)) * f64::from(b)).collect();
        parity(&rt, &ctx, root, &format!("{glu:?}"), &want, 1e-5, None);
    }
    let b = input(&mut ctx, "row_bias", &[8, 1, 2, 1], &weights[..16]);
    for op in [Op::Add, Op::Sub, Op::Mul, Op::Div] {
        let root = ctx.binary_like_a(op, x, b, ACT).unwrap();
        let want: Vec<_> = a
            .iter()
            .enumerate()
            .map(|(i, &v)| {
                let v = f64::from(v);
                let w = f64::from(weights[i % 8 + 8 * ((i / 16) % 2)]);
                match op {
                    Op::Add => v + w,
                    Op::Sub => v - w,
                    Op::Mul => v * w,
                    Op::Div => v / w,
                    _ => unreachable!(),
                }
            })
            .collect();
        parity(&rt, &ctx, root, op.name(), &want, if op == Op::Div { 1e-6 } else { 0. }, None);
    }
    let soft_x = input(&mut ctx, "logits", &[8, 3], &a[..24]);
    let mask: Vec<_> =
        (0..24).map(|i| if i / 8 == 2 || i % 8 > i / 8 + 2 { f32::NEG_INFINITY } else { 0. }).collect();
    let mask_id = input(&mut ctx, "mask", &[8, 3], &mask);
    for masked in [false, true] {
        let root = ctx.soft_max_ext(soft_x, masked.then_some(mask_id), 0.25, 0., ACT).unwrap();
        let mut want = Vec::new();
        for row in 0..3 {
            let logits: Vec<_> = (0..8)
                .map(|c| {
                    (f64::from(a[row * 8 + c]) * 0.25
                        + if masked { f64::from(mask[row * 8 + c]) } else { 0. })
                    .exp()
                })
                .collect();
            let total: f64 = logits.iter().sum();
            want.extend(logits.iter().map(|v| if total > 0. { v / total } else { 0. }));
        }
        parity(&rt, &ctx, root, "softmax", &want, 1e-5, masked.then_some(16..24));
    }

    let rope_x = input(&mut ctx, "rope_x", &[8, 2, 4, 1], &a);
    for mode in [GGML_ROPE_TYPE_NEOX, GGML_ROPE_TYPE_MROPE, GGML_ROPE_TYPE_IMROPE] {
        let size = if mode == GGML_ROPE_TYPE_NEOX { 4 } else { 16 };
        let pos = tensor(&mut ctx, "pos", TensorType::I32, &[size]);
        for (i, p) in ctx.tensor_data_mut(pos).unwrap().chunks_exact_mut(4).enumerate() {
            p.copy_from_slice(&(i as i32 + 1).to_le_bytes());
        }
        let root = if mode == GGML_ROPE_TYPE_NEOX {
            ctx.rope(rope_x, pos, 8, mode, ACT)
        } else {
            ctx.rope_multi(rope_x, pos, None, 8, [1, 1, 2, 0], mode, 0, 10000., 1., 0., 1., 0., 0., ACT)
        }
        .unwrap();
        let mut want = vec![0.; 64];
        for r in 0..8 {
            for c in 0..4 {
                let stream = if mode == GGML_ROPE_TYPE_NEOX {
                    0
                } else if mode == GGML_ROPE_TYPE_IMROPE {
                    [0, 1, 2, 3][c]
                } else {
                    [0, 1, 2, 2][c]
                };
                let theta = (r / 2 + 4 * stream + 1) as f64 * 10000f64.powf(-2. * c as f64 / 8.);
                let (s, co) = theta.sin_cos();
                let i = r * 8 + c;
                let (v, w) = (f64::from(a[i]), f64::from(a[i + 4]));
                want[i] = v * co - w * s;
                want[i + 4] = v * s + w * co;
            }
        }
        parity(&rt, &ctx, root, "RoPE", &want, 1e-5, None);
    }

    let signal = input(&mut ctx, "signal", &[7, 4, 1], &a[..28]);
    let filter = input(&mut ctx, "filter", &[4, 4], &weights[..16]);
    let conv = ctx.ssm_conv(signal, filter, ACT).unwrap();
    let silu = ctx.unary(conv, UnaryOp::Silu, ACT).unwrap();
    let mut want = Vec::new();
    for t in 0..4 {
        for c in 0..4 {
            want.push(
                (0..4).map(|k| f64::from(a[c * 7 + t + k]) * f64::from(weights[4 * c + k])).sum::<f64>(),
            );
        }
    }
    parity(&rt, &ctx, conv, "SSM", &want, 1e-5, None);
    for v in &mut want {
        *v /= 1. + (-*v).exp();
    }
    parity(&rt, &ctx, silu, "SSM + SiLU", &want, 1e-5, None);
    for sv in [64usize, 128] {
        for gate_g in [1, sv] {
            let h = 2;
            let t = 3;
            let blocks = h * t;
            let q = input(&mut ctx, "q", &[sv as i64, 1, t as i64, 1], &vec![0.125; sv * t]);
            let k = input(&mut ctx, "k", &[sv as i64, 1, t as i64, 1], &vec![0.0625; sv * t]);
            let vals: Vec<_> = (0..blocks * sv).map(|i| a[i % 64]).collect();
            let v = input(&mut ctx, "v", &[sv as i64, h as i64, t as i64, 1], &vals);
            let gates: Vec<_> = (0..gate_g * blocks).map(|i| -0.5 - (i % 3) as f32 / 8.).collect();
            let g = input(&mut ctx, "g", &[gate_g as i64, h as i64, t as i64, 1], &gates);
            let beta = input(&mut ctx, "beta", &[1, h as i64, t as i64, 1], &vec![0.25; blocks]);
            let st =
                input(&mut ctx, "state", &[(sv * sv) as i64, h as i64, 1, 1], &vec![0.03125; sv * sv * h]);
            let root = ctx.gated_delta_net(q, k, v, g, beta, st, ACT).unwrap();
            let mut state = vec![0.03125; sv * sv * h];
            let mut want = vec![0.; blocks * sv];
            for block in 0..blocks {
                for c in 0..sv {
                    let at = ((block % h) * sv + c) * sv;
                    let column = &mut state[at..at + sv];
                    for (r, value) in column.iter_mut().enumerate() {
                        *value *= f64::from(gates[block * gate_g + r % gate_g]).exp();
                    }
                    let delta =
                        (f64::from(vals[block * sv + c]) - 0.0625 * column.iter().sum::<f64>()) * 0.25;
                    for value in column.iter_mut() {
                        *value += 0.0625 * delta;
                    }
                    want[block * sv + c] = 0.125 * column.iter().sum::<f64>() / (sv as f64).sqrt();
                }
            }
            want.extend(state);
            parity(&rt, &ctx, root, "gated_delta_net", &want, 2e-4, None);
        }
    }
    vec4_and_fallback_shapes(&rt, &mut ctx);
}

fn value(i: usize) -> f32 {
    ((i * 11 % 31) as f32 - 15.) / 8.
}

/// Rows the vec4 kernels take at larger sizes (wg 1024, the row loop, a softmax
/// row of 1024 at wg 32 with a fully masked row, the 32x32 ssm_conv tile at T = 64 with
/// d_conv 4 and 3) and rows of 37 the scalar kernels take.
fn vec4_and_fallback_shapes(rt: &MetalRuntime, ctx: &mut Context) {
    for (cols, rows) in [(37usize, 3usize), (2048, 2), (8192, 1)] {
        let data: Vec<_> = (0..cols * rows).map(value).collect();
        let x = input(ctx, "nx", &[cols as i64, rows as i64], &data);
        let scale: Vec<_> = (0..cols).map(|i| value(i + 5).abs() + 0.25).collect();
        let w = input(ctx, "nw", &[cols as i64], &scale);
        for l2 in [false, true] {
            let root = if l2 { ctx.l2_norm_eps(x, 1e-5, ACT) } else { ctx.rms_norm_eps(x, 1e-5, ACT) }.unwrap();
            let mut want = Vec::new();
            for row in data.chunks(cols) {
                let sum = row.iter().map(|&v| f64::from(v).powi(2)).sum::<f64>();
                let divisor = if l2 { sum.sqrt().max(1e-5) } else { (sum / cols as f64 + 1e-5).sqrt() };
                want.extend(row.iter().map(|&v| f64::from(v) / divisor));
            }
            parity(rt, ctx, root, &format!("norm {cols}x{rows} l2={l2}"), &want, 1e-5, None);
            if !l2 {
                let product = ctx.binary_like_a(Op::Mul, root, w, ACT).unwrap();
                let product_ref: Vec<_> = want.iter().enumerate().map(|(i, v)| v * f64::from(scale[i % cols])).collect();
                parity(rt, ctx, product, &format!("RMSNorm * Mul {cols}x{rows}"), &product_ref, 1e-5, None);
            }
        }
        let silu = ctx.unary(x, UnaryOp::Silu, ACT).unwrap();
        let want: Vec<_> = data.iter().map(|&v| activation(UnaryOp::Silu, f64::from(v))).collect();
        parity(rt, ctx, silu, &format!("SiLU {cols}x{rows}"), &want, 1e-5, None);
        let gate: Vec<_> = (0..cols * rows).map(|i| value(i + 3)).collect();
        let g = input(ctx, "ng", &[cols as i64, rows as i64], &gate);
        let glu = ctx.glu_split(x, g, GluOp::Swiglu, ACT).unwrap();
        let want: Vec<_> =
            data.iter().zip(&gate).map(|(&v, &b)| activation(UnaryOp::Silu, f64::from(v)) * f64::from(b)).collect();
        parity(rt, ctx, glu, &format!("SwiGLU {cols}x{rows}"), &want, 1e-5, None);
        let add = ctx.binary_like_a(Op::Add, x, w, ACT).unwrap();
        let want: Vec<_> = data.iter().enumerate().map(|(i, &v)| f64::from(v) + f64::from(scale[i % cols])).collect();
        parity(rt, ctx, add, &format!("Add row bias {cols}x{rows}"), &want, 0., None);
    }
    // Causal softmax rows of 1024 (wg 32) plus one fully masked row, and rows of 37.
    for (cols, rows) in [(1024usize, 4usize), (37, 3)] {
        let data: Vec<_> = (0..cols * rows).map(value).collect();
        let x = input(ctx, "sx", &[cols as i64, rows as i64], &data);
        let mask: Vec<_> = (0..cols * rows)
            .map(|i| if i / cols == rows - 1 || i % cols > cols / 2 + i / cols { f32::NEG_INFINITY } else { 0. })
            .collect();
        let m = input(ctx, "sm", &[cols as i64, rows as i64], &mask);
        let root = ctx.soft_max_ext(x, Some(m), 0.25, 0., ACT).unwrap();
        let mut want = Vec::new();
        for row in 0..rows {
            let e: Vec<_> =
                (0..cols).map(|c| (f64::from(data[row * cols + c]) * 0.25 + f64::from(mask[row * cols + c])).exp()).collect();
            let total: f64 = e.iter().sum();
            want.extend(e.iter().map(|v| if total > 0. { v / total } else { 0. }));
        }
        let masked = (rows - 1) * cols..rows * cols;
        parity(rt, ctx, root, &format!("softmax {cols}x{rows}"), &want, 1e-5, Some(masked));
    }
    // ssm_conv: the batched tile (T = 64, 40 channels, d_conv 4 and 3) and decode (T = 2).
    for (d_conv, tokens) in [(4usize, 64usize), (3, 64), (4, 2)] {
        let channels = 40usize;
        let len = d_conv - 1 + tokens;
        let data: Vec<_> = (0..len * channels).map(value).collect();
        let weights: Vec<_> = (0..d_conv * channels).map(|i| value(i + 7) / 4.).collect();
        let src = input(ctx, "conv_src", &[len as i64, channels as i64, 1], &data);
        let w = input(ctx, "conv_w", &[d_conv as i64, channels as i64], &weights);
        let conv = ctx.ssm_conv(src, w, ACT).unwrap();
        let mut want = Vec::new();
        for t in 0..tokens {
            for c in 0..channels {
                want.push(
                    (0..d_conv).map(|k| f64::from(data[c * len + t + k]) * f64::from(weights[d_conv * c + k])).sum::<f64>(),
                );
            }
        }
        parity(rt, ctx, conv, &format!("ssm_conv d_conv={d_conv} T={tokens}"), &want, 1e-5, None);
    }
}

#[test]
fn splash_metal_out_of_contract_fallback() {
    use makepad_ai_llm::{GGML_ROPE_TYPE_NORMAL, GGML_ROPE_TYPE_VISION};
    let _mode = MODES.lock().unwrap_or_else(|e| e.into_inner());
    let _reset = ResetMode;
    let rt = MetalRuntime::new().unwrap();
    let mut ctx = context(1 << 20);
    let x = input(&mut ctx, "x", &[8, 1, 2], &(1..=16).map(|i| i as f32 / 8.).collect::<Vec<_>>());
    let b = input(&mut ctx, "b", &[8, 1, 2], &[0.5; 16]);
    let half = tensor(&mut ctx, "half_mask", TensorType::F16, &[8, 1]);
    let mask = input(&mut ctx, "mask", &[8, 1], &[-0.5; 8]);
    let half_mask = ctx.soft_max_ext(x, Some(half), 0.5, 0., ACT).unwrap();
    let alibi = ctx.soft_max_ext(x, Some(mask), 0.5, 2., ACT).unwrap();
    let norm = ctx.norm_eps(x, 1e-5, ACT).unwrap();
    let fused_norm = ctx.binary_like_a(Op::Mul, norm, b, ACT).unwrap();
    let add = ctx.binary_like_a(Op::Add, x, b, ACT).unwrap();
    let fused_add = ctx.binary_like_a(Op::Add, add, b, ACT).unwrap();
    let pos = tensor(&mut ctx, "pos", TensorType::I32, &[2]);
    let normal = ctx.rope(x, pos, 8, GGML_ROPE_TYPE_NORMAL, ACT).unwrap();
    let vp = tensor(&mut ctx, "vp", TensorType::I32, &[8]);
    let vision = ctx
        .rope_multi(x, vp, None, 4, [2, 2, 0, 0], GGML_ROPE_TYPE_VISION, 0, 10000., 1., 0., 1., 0., 0., ACT)
        .unwrap();
    let glu = ctx.glu_split(x, b, GluOp::SwigluOai, ACT).unwrap();
    ctx.tensor_mut(glu).unwrap().set_op_param_f32(2, 1.702);
    ctx.tensor_mut(glu).unwrap().set_op_param_f32(3, 7.);
    for (name, root) in [
        ("half mask", half_mask),
        ("ALiBi", alibi),
        ("fused norm", fused_norm),
        ("fused add", fused_add),
        ("normal RoPE", normal),
        ("vision RoPE", vision),
        ("clamped GLU", glu),
    ] {
        let baseline = run(&rt, &ctx, root, SplashOpMode::Legacy);
        assert!(baseline.iter().all(|v| v.is_finite()), "{name}");
        assert_eq!(run(&rt, &ctx, root, SplashOpMode::Auto), baseline, "{name}");
    }
}

fn perf_graph(label: &str) -> (Context, TensorId) {
    let mut ctx = context(168 << 20);
    let f32_tensor = |ctx: &mut Context, name: &str, dims: &[i64]| {
        let id = tensor(ctx, name, TensorType::F32, dims);
        ctx.tensor_data_mut(id).unwrap().fill(0x3c);
        id
    };
    let root = match label {
        "RMSNorm decode" | "RMSNorm prefill" | "LayerNorm" | "RMSNorm * Mul" | "Add row bias" => {
            let rows = if label == "RMSNorm decode" { 1 } else { 512 };
            let x = f32_tensor(&mut ctx, "x", &[4096, rows]);
            if label == "LayerNorm" {
                ctx.norm_eps(x, 1e-5, ACT).unwrap()
            } else if label == "Add row bias" || label == "RMSNorm * Mul" {
                let b = f32_tensor(&mut ctx, "row_bias", &[4096]);
                if label == "RMSNorm * Mul" {
                    let norm = ctx.rms_norm_eps(x, 1e-5, ACT).unwrap();
                    ctx.binary_like_a(Op::Mul, norm, b, ACT).unwrap()
                } else {
                    ctx.binary_like_a(Op::Add, x, b, ACT).unwrap()
                }
            } else {
                ctx.rms_norm_eps(x, 1e-5, ACT).unwrap()
            }
        }
        "Causal softmax" => {
            let x = f32_tensor(&mut ctx, "logits", &[1024, 512, 32]);
            let mask = tensor(&mut ctx, "causal", TensorType::F32, &[1024, 512]);
            for (i, p) in ctx.tensor_data_mut(mask).unwrap().chunks_exact_mut(4).enumerate() {
                p.copy_from_slice(
                    &(if i % 1024 <= 512 + i / 1024 { 0f32 } else { f32::NEG_INFINITY }).to_le_bytes(),
                );
            }
            ctx.soft_max_ext(x, Some(mask), 0.125, 0., ACT).unwrap()
        }
        "RoPE NEOX" | "RoPE MROPE" => {
            let x = f32_tensor(&mut ctx, "x", &[128, 32, 512]);
            let multi = label == "RoPE MROPE";
            let pos = tensor(&mut ctx, "pos", TensorType::I32, &[if multi { 2048 } else { 512 }]);
            for (i, p) in ctx.tensor_data_mut(pos).unwrap().chunks_exact_mut(4).enumerate() {
                p.copy_from_slice(&((i % 512) as i32).to_le_bytes());
            }
            if multi {
                ctx.rope_multi(
                    x,
                    pos,
                    None,
                    128,
                    [16, 24, 24, 0],
                    GGML_ROPE_TYPE_MROPE,
                    0,
                    10000.,
                    1.,
                    0.,
                    1.,
                    0.,
                    0.,
                    ACT,
                )
            } else {
                ctx.rope(x, pos, 128, GGML_ROPE_TYPE_NEOX, ACT)
            }
            .unwrap()
        }
        "SwiGLU" => {
            let x = f32_tensor(&mut ctx, "x", &[14336, 512]);
            let b = f32_tensor(&mut ctx, "gate", &[14336, 512]);
            ctx.glu_split(x, b, GluOp::Swiglu, ACT).unwrap()
        }
        "SSM conv + SiLU" => {
            let x = f32_tensor(&mut ctx, "src", &[515, 4096, 1]);
            let w = f32_tensor(&mut ctx, "weights", &[4, 4096]);
            let conv = ctx.ssm_conv(x, w, ACT).unwrap();
            ctx.unary(conv, UnaryOp::Silu, ACT).unwrap()
        }
        "GDN scalar gate" | "GDN vector gate" => {
            let q = f32_tensor(&mut ctx, "q", &[128, 32, 64, 1]);
            let k = f32_tensor(&mut ctx, "k", &[128, 32, 64, 1]);
            let v = f32_tensor(&mut ctx, "v", &[128, 32, 64, 1]);
            let g = f32_tensor(&mut ctx, "g", &[if label == "GDN scalar gate" { 1 } else { 128 }, 32, 64, 1]);
            let b = f32_tensor(&mut ctx, "beta", &[1, 32, 64, 1]);
            let s = f32_tensor(&mut ctx, "state", &[128 * 128, 32, 1, 1]);
            ctx.gated_delta_net(q, k, v, g, b, s, ACT).unwrap()
        }
        _ => unreachable!(),
    };
    (ctx, root)
}

#[test]
fn splash_metal_perf_parity() {
    let _mode = MODES.lock().unwrap_or_else(|e| e.into_inner());
    let _reset = ResetMode;
    let rt = MetalRuntime::new().unwrap();
    let mut failures = Vec::new();
    // Every workload is gated unless MAKEPAD_SPLASH_METAL_PERF_ALL=0 (then only the
    // auto-enabled ones, all of them since Slice 4b).
    let gate_all = std::env::var("MAKEPAD_SPLASH_METAL_PERF_ALL").as_deref() != Ok("0");
    const WG: &str = "workgroup_size";
    eprintln!("workload                         Splash_us   legacy_us  paired_ratio    target  mode");
    let workloads: [(&str, &str, &[(&str, u32)], f64, bool); 12] = [
        ("RMSNorm decode", "norm_v4", &[(WG, 1024), ("simd32", 1), ("l2_const", 0)], 0.9, true),
        ("RMSNorm prefill", "norm_v4", &[(WG, 1024), ("simd32", 1), ("l2_const", 0)], 0.9, true),
        ("LayerNorm", "layer_norm_v4", &[(WG, 1024), ("simd32", 1)], 0.9, true),
        (
            "RMSNorm * Mul",
            "rms_norm_mul_4d_v4",
            &[(WG, 1024), ("simd32", 1), ("has_add_const", 0), ("mul_row_bc", 0), ("add_row_bc", 0)],
            0.9,
            true,
        ),
        ("Causal softmax", "softmax_mask_v4", &[(WG, 32), ("simd32", 1), ("has_mask_const", 1)], 0.9, true),
        ("RoPE NEOX", "rope_multi", &[], 0.9, true),
        ("RoPE MROPE", "rope_multi", &[], 0.9, true),
        ("SwiGLU", "glu_v4", &[("op", 2)], 0.95, true),
        ("Add row bias", "binary_v4", &[("op", 0), (WG, 256), ("b_col_bc", 0)], 0.95, true),
        ("SSM conv + SiLU", "ssm_conv_batched", &[("conv4", 1), ("silu", 0)], 0.95, true),
        ("GDN scalar gate", "gated_delta_net_v4", &[("simd32", 1), ("gate_mode", 1)], 0.85, true),
        ("GDN vector gate", "gated_delta_net_v4_vecg", &[("simd32", 1)], 0.85, true),
    ];
    for (label, kernel, constants, target, auto_enabled) in workloads {
        let (ctx, root) = perf_graph(label);
        let mut graph = Graph::new();
        graph.build_forward_expand(&ctx, root).unwrap();
        let prepared = prepare_graph(&ctx, &graph, rt.features()).unwrap();
        if kernel == "rms_norm_mul_4d_v4" {
            assert_eq!(prepared.nodes.last().unwrap().fuse_src_ids.len(), 1);
        }
        let session = MetalGraphSession::from_runtime(
            rt.clone(),
            &ctx,
            &prepared,
            BufferStorageMode::Private,
            BufferStorageMode::Private,
        )
        .unwrap();
        // One GPU-timed run in `mode` (microseconds).
        let time = |mode| {
            set_splash_mode_override(Some(mode));
            rt.reset_counters();
            session.execute(&ctx, &[], &[]).unwrap();
            rt.wait_idle().unwrap();
            let ns = rt.counters().gpu_elapsed_ns;
            assert!(ns > 0, "{label} missing GPU timestamps");
            ns as f64 / 1000.
        };
        // Interleaved pairs, alternating which mode runs first, so clock and thermal drift
        // land on both sides of each pair alike.
        for _ in 0..10 {
            time(SplashOpMode::Splash);
            time(SplashOpMode::Legacy);
        }
        let (mut splash_us, mut legacy_us, mut ratios) = (Vec::new(), Vec::new(), Vec::new());
        for i in 0..100 {
            let (s, l) = if i % 2 == 0 {
                let s = time(SplashOpMode::Splash);
                (s, time(SplashOpMode::Legacy))
            } else {
                let l = time(SplashOpMode::Legacy);
                (time(SplashOpMode::Splash), l)
            };
            splash_us.push(s);
            legacy_us.push(l);
            ratios.push(l / s);
        }
        let median = |mut v: Vec<f64>| {
            v.sort_unstable_by(f64::total_cmp);
            (v[49] + v[50]) / 2.
        };
        let (splash, legacy, ratio) = (median(splash_us), median(legacy_us), median(ratios));
        let tag = if auto_enabled { "auto" } else { "splash-only" };
        eprintln!("{label:32} {splash:9.3} {legacy:11.3} {ratio:13.3} {target:9.2}  {tag}");
        if (auto_enabled || gate_all) && !(ratio >= target) {
            failures.push((label, kernel, constants, ratio, target));
        }
    }
    if !failures.is_empty() {
        let mut lib = SplashMetalLibrary::new_llm().unwrap();
        let mut dumped = std::collections::BTreeSet::new();
        for &(_, kernel, constants, _, _) in &failures {
            if dumped.insert((kernel, constants)) {
                let msl = lib.compile_msl(kernel, constants).unwrap();
                eprintln!("BEGIN_MSL {kernel} {constants:?}\n{}\nEND_MSL {kernel}", msl.code.as_text().unwrap());
            }
        }
        panic!("GPU throughput below target: {failures:?}");
    }
}
