//! 2-D im2col and nearest upscale graphs with their CPU reference, shared by
//! the Metal and CUDA executors' parity tests.
use makepad_ai_llm::{BufferUsage, Context, Graph, InitParams, ScaleMode, TensorId, TensorType};
use makepad_ai_loader::quant::f32_to_f16_rn;

/// `[width, height]` pairs, as ggml orders the axes.
struct Conv {
    input: [usize; 2],
    channels: usize,
    batch: usize,
    kernel: [usize; 2],
    stride: [usize; 2],
    /// Negative padding crops.
    pad: [isize; 2],
    dilation: [usize; 2],
}

const fn conv(
    input: [usize; 2],
    [channels, batch]: [usize; 2],
    kernel: [usize; 2],
    stride: [usize; 2],
    pad: [isize; 2],
    dilation: [usize; 2],
) -> Conv {
    Conv { input, channels, batch, kernel, stride, pad, dilation }
}

/// The spectral decoder's 3x3, two-tap phase and 7x7 windows, then odd and
/// even extents under every decoder stride (time, frequency), uneven padding,
/// dilation and cropping. 40 channels of 3x3 and 7x7 cross a 256-value chunk.
const CONVS: &[Conv] = &[
    conv([8, 5], [40, 1], [3, 3], [1, 1], [1, 1], [1, 1]),
    conv([16, 6], [3, 2], [2, 2], [1, 1], [1, 1], [1, 1]),
    conv([9, 4], [5, 2], [2, 3], [1, 1], [0, 1], [1, 1]),
    conv([17, 9], [8, 1], [7, 7], [1, 1], [3, 3], [1, 1]),
    conv([15, 12], [3, 3], [4, 4], [2, 2], [1, 1], [1, 1]),
    conv([16, 7], [4, 2], [4, 3], [2, 1], [1, 1], [1, 1]),
    conv([33, 5], [2, 2], [8, 3], [4, 1], [2, 1], [1, 1]),
    conv([13, 10], [3, 2], [3, 2], [1, 2], [4, 0], [2, 3]),
    conv([1, 1], [1, 1], [3, 3], [1, 1], [1, 1], [1, 1]),
    conv([12, 9], [3, 2], [3, 2], [2, 1], [-2, -1], [1, 2]),
];

/// Source and destination `[w, h, c, n]`: the decoder's (2, 2), (1, 2) and
/// (1, 4), a factor of 3, uneven factors, repeated planes and a reduction.
const UPSCALES: &[([usize; 4], [usize; 4])] = &[
    ([5, 3, 7, 2], [10, 6, 7, 2]),
    ([8, 5, 3, 2], [16, 5, 3, 2]),
    ([33, 4, 2, 1], [132, 4, 2, 1]),
    ([7, 5, 2, 1], [21, 15, 2, 1]),
    ([7, 5, 2, 3], [16, 9, 2, 3]),
    ([3, 2, 2, 2], [6, 4, 4, 6]),
    ([16, 9, 3, 1], [5, 4, 3, 1]),
];

/// Distinct finite values with signs and fractions f16 has to round.
fn values(n: usize) -> Vec<f32> {
    (0..n).map(|i| ((i * 7919 + 13) % 100_003) as f32 / 997.0 - 50.0).collect()
}

fn f32_bytes(v: &[f32]) -> Vec<u8> {
    v.iter().flat_map(|x| x.to_le_bytes()).collect()
}

fn leaf(ctx: &mut Context, name: String, dims: [usize; 4], data: &[f32]) -> TensorId {
    let dims = dims.map(|d| d as i64);
    let id = ctx.new_named_tensor(name, TensorType::F32, 4, &dims, BufferUsage::Weights).unwrap();
    ctx.write_tensor_data(id, &f32_bytes(data)).unwrap();
    id
}

fn im2col(c: &Conv, src: &[f32]) -> Vec<f32> {
    let ([iw, ih], [kw, kh]) = (c.input, c.kernel);
    let out = |a: usize| {
        let padded = c.input[a].checked_add_signed(2 * c.pad[a]).unwrap();
        (padded - c.dilation[a] * (c.kernel[a] - 1) - 1) / c.stride[a] + 1
    };
    let at = |a: usize, o: usize, k: usize| {
        (o * c.stride[a] + k * c.dilation[a]).checked_add_signed(-c.pad[a]).filter(|&v| v < c.input[a])
    };
    let mut want = Vec::new();
    for n in 0..c.batch {
        for (oh, ow) in (0..out(1)).flat_map(|oh| (0..out(0)).map(move |ow| (oh, ow))) {
            for i in 0..c.channels * kh * kw {
                let (ch, ky, kx) = (i / (kh * kw), i / kw % kh, i % kw);
                want.push(match (at(0, ow, kx), at(1, oh, ky)) {
                    (Some(x), Some(y)) => src[((n * c.channels + ch) * ih + y) * iw + x],
                    _ => 0.0,
                });
            }
        }
    }
    want
}

/// `value(x, y, c, n)` of the source over the destination's extents.
fn upscale(s: [usize; 4], d: [usize; 4], align: bool, value: impl Fn([usize; 4]) -> f32) -> Vec<f32> {
    let from = |a: usize, i: usize| {
        let sf = if align && a < 2 && d[a] > 1 && s[a] > 1 {
            (d[a] - 1) as f32 / (s[a] - 1) as f32
        } else {
            d[a] as f32 / s[a] as f32
        };
        (i as f32 / sf) as usize
    };
    let mut want = Vec::new();
    for i in 0..d.iter().product() {
        let (x, y, c, n) = (i % d[0], i / d[0] % d[1], i / (d[0] * d[1]) % d[2], i / (d[0] * d[1] * d[2]));
        want.push(value([from(0, x), from(1, y), from(2, c), from(3, n)]));
    }
    want
}

/// Runs every case as one graph through `run`, which returns the bytes of the
/// wanted tensors in order. The bits must agree:
/// both ops only move values.
pub fn check(run: impl FnOnce(&Context, &Graph, &[TensorId]) -> Vec<Vec<u8>>) {
    let mut ctx = Context::new(InitParams { mem_size: 16 << 20, mem_buffer: None, no_alloc: false });
    let act = BufferUsage::Activations;
    let mut cases: Vec<(String, TensorId, Vec<u8>)> = Vec::new();
    for (i, c) in CONVS.iter().enumerate() {
        let ([iw, ih], [kw, kh]) = (c.input, c.kernel);
        let src = values(iw * ih * c.channels * c.batch);
        let x = leaf(&mut ctx, format!("conv{i}.x"), [iw, ih, c.channels, c.batch], &src);
        let k = leaf(&mut ctx, format!("conv{i}.k"), [kw, kh, c.channels, 1], &vec![0.0; kw * kh * c.channels]);
        let want = im2col(c, &src);
        for ty in [TensorType::F32, TensorType::F16] {
            let ([s0, s1], [p0, p1], [d0, d1]) =
                (c.stride.map(|v| v as i32), c.pad.map(|v| v as i32), c.dilation.map(|v| v as i32));
            let out = ctx.im2col(k, x, s0, s1, p0, p1, d0, d1, true, ty, act).unwrap();
            let bytes = if ty == TensorType::F16 {
                want.iter().flat_map(|&v| f32_to_f16_rn(v).to_le_bytes()).collect()
            } else {
                f32_bytes(&want)
            };
            cases.push((format!("im2col {i} {ty:?}"), out, bytes));
        }
    }
    let up = |ctx: &mut Context, src: TensorId, d: [usize; 4], align: bool| {
        let [w, h, c, n] = d.map(|v| v as i64);
        ctx.upscale_ext(src, w, h, c, n, ScaleMode::Nearest, align, false, act).unwrap()
    };
    for (i, &(s, d)) in UPSCALES.iter().enumerate() {
        let src = values(s.iter().product());
        let x = leaf(&mut ctx, format!("up{i}.x"), s, &src);
        for align in [false, true] {
            let out = up(&mut ctx, x, d, align);
            let want = upscale(s, d, align, |[x, y, c, n]| src[((n * s[2] + c) * s[1] + y) * s[0] + x]);
            cases.push((format!("upscale {i} align={align}"), out, f32_bytes(&want)));
        }
    }
    // A transposed view: every source stride is read, none assumed packed.
    let (w, h, ch) = (6usize, 4usize, 3usize);
    let src = values(w * h * ch);
    let x = leaf(&mut ctx, "up.view".to_string(), [w, h, ch, 1], &src);
    let view = ctx.permute(x, [1, 0, 2, 3]).unwrap();
    let out = up(&mut ctx, view, [2 * h, 4 * w, ch, 1], false);
    let want = upscale([h, w, ch, 1], [2 * h, 4 * w, ch, 1], false, |[x, y, c, _]| src[(c * h + x) * w + y]);
    cases.push(("upscale of a transposed view".to_string(), out, f32_bytes(&want)));

    // A convolution as the decoder lowers it, im2col into a matrix product, on
    // an upscaled input. Small integers, so every GEMM precision is exact.
    let (s, d, oc) = ([6usize, 5, 4, 2], [12usize, 5, 4, 2], 6usize);
    let ints = |n: usize, m: usize| (0..n).map(|i| (i * 31 % m) as f32 - (m / 2) as f32).collect::<Vec<_>>();
    let src = ints(s.iter().product(), 15);
    let x = leaf(&mut ctx, "net.x".to_string(), s, &src);
    let x = up(&mut ctx, x, d, false);
    let c = conv([d[0], d[1]], [d[2], d[3]], [3, 3], [1, 1], [1, 1], [1, 1]);
    let (cols, rows) = (9 * d[2], d[0] * d[1] * d[3]);
    let k = leaf(&mut ctx, "net.k".to_string(), [3, 3, d[2], 1], &vec![0.0; cols]);
    let weights = ints(cols * oc, 7);
    let w = leaf(&mut ctx, "net.w".to_string(), [cols, oc, 1, 1], &weights);
    let col = ctx.im2col(k, x, 1, 1, 1, 1, 1, 1, true, TensorType::F32, act).unwrap();
    let col = ctx.reshape(col, &[cols as i64, rows as i64]).unwrap();
    let out = ctx.mul_mat(w, col, act).unwrap();
    let up_src = upscale(s, d, false, |[x, y, c, n]| src[((n * s[2] + c) * s[1] + y) * s[0] + x]);
    let want: Vec<f32> = im2col(&c, &up_src)
        .chunks(cols)
        .flat_map(|x| weights.chunks(cols).map(move |w| w.iter().zip(x).map(|(a, b)| a * b).sum::<f32>()))
        .collect();
    cases.push(("upscale, im2col, matrix product".to_string(), out, f32_bytes(&want)));

    let mut graph = Graph::new();
    let wanted: Vec<TensorId> = cases.iter().map(|c| c.1).collect();
    for &id in &wanted {
        graph.build_forward_expand(&ctx, id).unwrap();
    }
    let got = run(&ctx, &graph, &wanted);
    assert_eq!(got.len(), cases.len());
    for ((what, _, want), got) in cases.iter().zip(&got) {
        assert_eq!(got.len(), want.len(), "{what}: length");
        if let Some(at) = got.iter().zip(want).position(|(g, w)| g != w) {
            panic!("{what}: byte {at} of {} differs", want.len());
        }
    }
}
