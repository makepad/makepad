//! CPU references of the slice 5e1 kernels (geometry, paint extras, training), one
//! per C entry point of the retired geometry.cu, paint_extras.cu and train.cu.

use makepad_ai_cuda::geometry_ops::{GeometryCamera, GeometryParams, GeometrySweep};

fn gelu_tanh(x: f32) -> f32 {
    (0.7978846 * (x + 0.044715 * x * x * x)).tanh()
}

fn sigmoid(x: f32) -> f32 {
    1.0 / (1.0 + (-x).exp())
}

fn capped_exp(x: f32) -> f32 {
    x.min(10.0).exp()
}

fn activation(x: f32, op: i32) -> f32 {
    match op {
        0 => 0.5 * x * (1.0 + gelu_tanh(x)),
        1 => x / (1.0 + (-x).exp()),
        2 => x.max(0.0),
        3 if x > 0.0 => x,
        3 => 0.1 * x,
        4 => x.tanh(),
        5 => sigmoid(x),
        _ => capped_exp(x),
    }
}

fn activation_grad(x: f32, op: i32) -> f32 {
    match op {
        0 => {
            let t = gelu_tanh(x);
            0.5 * (1.0 + t) + 0.5 * x * (1.0 - t * t) * 0.7978846 * (1.0 + 3.0 * 0.044715 * x * x)
        }
        1 => {
            let s = sigmoid(x);
            s * (1.0 + x * (1.0 - s))
        }
        2 | 3 if x > 0.0 => 1.0,
        2 => 0.0,
        3 => 0.1,
        4 => {
            let t = x.tanh();
            1.0 - t * t
        }
        5 => {
            let s = sigmoid(x);
            s * (1.0 - s)
        }
        _ if x < 10.0 => x.exp(),
        _ => 0.0,
    }
}

/// Apply the selected activation to each element.
pub fn act_fwd(x: &[f32], y: &mut [f32], n: usize, op: i32) {
    for i in 0..n {
        y[i] = activation(x[i], op);
    }
}

/// Accumulate the activation's input gradient.
pub fn act_bwd(x: &[f32], d: &[f32], dx: &mut [f32], n: usize, op: i32) {
    for i in 0..n {
        dx[i] += d[i] * activation_grad(x[i], op);
    }
}

/// Add two tensors elementwise.
pub fn add(a: &[f32], b: &[f32], y: &mut [f32], n: usize) {
    for i in 0..n {
        y[i] = a[i] + b[i];
    }
}

/// Multiply two tensors elementwise.
pub fn mul(a: &[f32], b: &[f32], y: &mut [f32], n: usize) {
    for i in 0..n {
        y[i] = a[i] * b[i];
    }
}

/// Multiply every input element by a scalar.
pub fn scale(x: &[f32], y: &mut [f32], s: f32, n: usize) {
    for i in 0..n {
        y[i] = x[i] * s;
    }
}

/// Add a scaled tensor to the destination.
pub fn axpy(x: &[f32], y: &mut [f32], s: f32, n: usize) {
    for i in 0..n {
        y[i] += s * x[i];
    }
}

/// Accumulate the elementwise product of two tensors.
pub fn mul_acc(x: &[f32], other: &[f32], y: &mut [f32], n: usize) {
    for i in 0..n {
        y[i] += x[i] * other[i];
    }
}

/// Fill the first n elements with a constant.
pub fn fill(y: &mut [f32], v: f32, n: usize) {
    y[..n].fill(v);
}

/// Add the scaled first input element to the first output element.
pub fn axpy_scalar(x: &[f32], y: &mut [f32], s: f32) {
    y[0] += s * x[0];
}

/// Take the natural logarithm after adding epsilon.
pub fn log_eps(x: &[f32], y: &mut [f32], eps: f32, n: usize) {
    for i in 0..n {
        y[i] = (x[i] + eps).ln();
    }
}

/// Accumulate the input gradient of the shifted logarithm.
pub fn log_eps_bwd(x: &[f32], d: &[f32], dx: &mut [f32], eps: f32, n: usize) {
    for i in 0..n {
        dx[i] += d[i] / (x[i] + eps);
    }
}

/// Add the same vector to each row.
pub fn add_row(x: &[f32], v: &[f32], y: &mut [f32], rows: usize, cols: usize) {
    for i in 0..rows * cols {
        y[i] = x[i] + v[i % cols];
    }
}

/// Multiply each column by its corresponding vector element.
pub fn mul_row(x: &[f32], v: &[f32], y: &mut [f32], rows: usize, cols: usize) {
    for i in 0..rows * cols {
        y[i] = x[i] * v[i % cols];
    }
}

/// Accumulate the input gradient of column-wise scaling.
pub fn mul_row_bwd_x(d: &[f32], v: &[f32], dx: &mut [f32], rows: usize, cols: usize) {
    for i in 0..rows * cols {
        dx[i] += d[i] * v[i % cols];
    }
}

/// Multiply each row by its corresponding scalar.
pub fn mul_col(x: &[f32], s: &[f32], y: &mut [f32], rows: usize, cols: usize) {
    for i in 0..rows * cols {
        y[i] = x[i] * s[i / cols];
    }
}

/// Accumulate the input gradient of row-wise scaling.
pub fn mul_col_bwd_x(d: &[f32], s: &[f32], dx: &mut [f32], rows: usize, cols: usize) {
    for i in 0..rows * cols {
        dx[i] += d[i] * s[i / cols];
    }
}

/// Accumulate a dot product per column, or a column sum when x is absent.
pub fn col_dot_acc(d: &[f32], x: Option<&[f32]>, dv: &mut [f32], rows: usize, cols: usize) {
    for c in 0..cols {
        let mut sum = 0.0;
        for r in 0..rows {
            let i = r * cols + c;
            sum += x.map_or(d[i], |x| d[i] * x[i]);
        }
        dv[c] += sum;
    }
}

fn dot(a: &[f32], b: &[f32]) -> f32 {
    let mut sum = 0.0;
    for i in 0..a.len() {
        sum += a[i] * b[i];
    }
    sum
}

/// Accumulate a dot product per row.
pub fn row_dot_acc(d: &[f32], x: &[f32], ds: &mut [f32], rows: usize, cols: usize) {
    for r in 0..rows {
        let row = r * cols..(r + 1) * cols;
        ds[r] += dot(&d[row.clone()], &x[row]);
    }
}

fn write_or_add(dst: &mut f32, v: f32, acc: i32) {
    if acc != 0 {
        *dst += v;
    } else {
        *dst = v;
    }
}

/// Copy or accumulate a rectangular strip between row-major matrices.
pub fn copy_cols(
    src: &[f32], src_cols: usize, src_off: usize, dst: &mut [f32], dst_cols: usize,
    dst_off: usize, rows: usize, width: usize, acc: i32,
) {
    for r in 0..rows {
        for c in 0..width {
            write_or_add(&mut dst[r * dst_cols + dst_off + c], src[r * src_cols + src_off + c], acc);
        }
    }
}

/// Gather rows from x in index order.
pub fn gather_rows(x: &[f32], idx: &[u32], y: &mut [f32], rows_out: usize, cols: usize) {
    for r in 0..rows_out {
        let src = idx[r] as usize * cols;
        y[r * cols..(r + 1) * cols].copy_from_slice(&x[src..src + cols]);
    }
}

/// Add rows into indexed destinations, including repeated indices.
pub fn scatter_rows_acc(d: &[f32], idx: &[u32], dx: &mut [f32], rows_out: usize, cols: usize) {
    for r in 0..rows_out {
        for c in 0..cols {
            dx[idx[r] as usize * cols + c] += d[r * cols + c];
        }
    }
}

// A convolution tap cannot cross a segment boundary, including the final partial segment.
fn segment_row(row: usize, offset: i64, seg: usize, rows: usize) -> Option<usize> {
    let base = row / seg * seg;
    let local = (row - base) as i64 + offset;
    if local < 0 || local as usize >= seg.min(rows - base) {
        None
    } else {
        Some(base + local as usize)
    }
}

/// Unfold a dilated temporal convolution into zero-padded rows of taps.
pub fn im2col(x: &[f32], col: &mut [f32], rows: usize, channels: usize, k: i32, dil: i32, seg: usize) {
    let pad = (k - 1) * dil / 2;
    for r in 0..rows {
        for j in 0..k {
            let src = segment_row(r, i64::from(j) * i64::from(dil) - i64::from(pad), seg, rows);
            let dst = (r * k as usize + j as usize) * channels;
            for c in 0..channels {
                col[dst + c] = src.map_or(0.0, |s| x[s * channels + c]);
            }
        }
    }
}

/// Fold dilated tap gradients back into their source rows.
pub fn col2im_acc(dcol: &[f32], dx: &mut [f32], rows: usize, channels: usize, k: i32, dil: i32, seg: usize) {
    let pad = (k - 1) * dil / 2;
    for s in 0..rows {
        for c in 0..channels {
            let mut sum = 0.0;
            for j in 0..k {
                let offset = i64::from(pad) - i64::from(j) * i64::from(dil);
                if let Some(r) = segment_row(s, offset, seg, rows) {
                    sum += dcol[(r * k as usize + j as usize) * channels + c];
                }
            }
            dx[s * channels + c] += sum;
        }
    }
}

/// Convolve each channel independently within each temporal segment.
pub fn dwconv(x: &[f32], w: &[f32], y: &mut [f32], rows: usize, channels: usize, k: i32, seg: usize) {
    let pad = (k - 1) / 2;
    for r in 0..rows {
        for c in 0..channels {
            let mut sum = 0.0;
            for j in 0..k {
                if let Some(s) = segment_row(r, i64::from(j - pad), seg, rows) {
                    sum += x[s * channels + c] * w[j as usize * channels + c];
                }
            }
            y[r * channels + c] = sum;
        }
    }
}

/// Accumulate depthwise convolution input gradients.
pub fn dwconv_bwd_x(d: &[f32], w: &[f32], dx: &mut [f32], rows: usize, channels: usize, k: i32, seg: usize) {
    let pad = (k - 1) / 2;
    for s in 0..rows {
        for c in 0..channels {
            let mut sum = 0.0;
            for j in 0..k {
                if let Some(r) = segment_row(s, i64::from(pad - j), seg, rows) {
                    sum += d[r * channels + c] * w[j as usize * channels + c];
                }
            }
            dx[s * channels + c] += sum;
        }
    }
}

/// Accumulate depthwise convolution weight gradients over all rows.
pub fn dwconv_bwd_w(d: &[f32], x: &[f32], dw: &mut [f32], rows: usize, channels: usize, k: i32, seg: usize) {
    let pad = (k - 1) / 2;
    for j in 0..k {
        for c in 0..channels {
            let mut sum = 0.0;
            for r in 0..rows {
                if let Some(s) = segment_row(r, i64::from(j - pad), seg, rows) {
                    sum += d[r * channels + c] * x[s * channels + c];
                }
            }
            dw[j as usize * channels + c] += sum;
        }
    }
}

/// Normalize each row and save its reciprocal standard deviation.
pub fn layer_norm(x: &[f32], xhat: &mut [f32], rstd: &mut [f32], rows: usize, cols: usize) {
    for r in 0..rows {
        let start = r * cols;
        let row = &x[start..start + cols];
        let mean = row.iter().fold(0.0, |sum, &v| sum + v) / cols as f32;
        let mut sum = 0.0;
        for &v in row {
            let e = v - mean;
            sum += e * e;
        }
        let rs = 1.0 / (sum / cols as f32 + 1e-5).sqrt();
        rstd[r] = rs;
        for c in 0..cols {
            xhat[start + c] = (row[c] - mean) * rs;
        }
    }
}

/// Accumulate the gradient through per-row layer normalization.
pub fn layer_norm_bwd(d: &[f32], xhat: &[f32], rstd: &[f32], dx: &mut [f32], rows: usize, cols: usize) {
    for r in 0..rows {
        let start = r * cols;
        let dr = &d[start..start + cols];
        let xr = &xhat[start..start + cols];
        let m1 = dr.iter().fold(0.0, |sum, &v| sum + v) / cols as f32;
        let m2 = dot(dr, xr) / cols as f32;
        for c in 0..cols {
            dx[start + c] += rstd[r] * (dr[c] - m1 - xr[c] * m2);
        }
    }
}

/// Rotate paired head components by their segment-relative position.
pub fn rope(
    x: &[f32], y: &mut [f32], rows: usize, channels: usize, heads: i32, seg: usize, sign: f32, acc: i32,
) {
    let dim = channels / heads as usize;
    let half = dim / 2;
    for r in 0..rows {
        for h in 0..heads as usize {
            for q in 0..half {
                let freq = 10000.0_f32.powf(-(q as f32) / half as f32);
                let (sn, cs) = ((r % seg) as f32 * freq).sin_cos();
                let a = r * channels + h * dim + q;
                let b = a + half;
                write_or_add(&mut y[a], x[a] * cs - sign * x[b] * sn, acc);
                write_or_add(&mut y[b], sign * x[a] * sn + x[b] * cs, acc);
            }
        }
    }
}

// Corresponding starts of one head vector in token-major and head-major order.
fn head_offsets(b: usize, t: usize, h: usize, seq: usize, heads: usize, dim: usize) -> (usize, usize) {
    (((b * seq + t) * heads + h) * dim, ((b * heads + h) * seq + t) * dim)
}

fn pack_heads(x: &[f32], y: &mut [f32], batch: usize, seq: usize, heads: usize, dim: usize) {
    for b in 0..batch {
        for h in 0..heads {
            for t in 0..seq {
                let (src, dst) = head_offsets(b, t, h, seq, heads, dim);
                y[dst..dst + dim].copy_from_slice(&x[src..src + dim]);
            }
        }
    }
}

fn unpack_heads(x: &[f32], y: &mut [f32], batch: usize, seq: usize, heads: usize, dim: usize, acc: i32) {
    for b in 0..batch {
        for h in 0..heads {
            for t in 0..seq {
                let (dst, src) = head_offsets(b, t, h, seq, heads, dim);
                for e in 0..dim {
                    write_or_add(&mut y[dst + e], x[src + e], acc);
                }
            }
        }
    }
}

/// Move head vectors from token-major to head-major order within each batch item.
pub fn split_heads(x: &[f32], y: &mut [f32], batch: usize, seq: usize, heads: i32, dim: i32) {
    pack_heads(x, y, batch, seq, heads as usize, dim as usize);
}

/// Copy or accumulate head-major vectors into token-major order.
pub fn merge_heads(x: &[f32], y: &mut [f32], batch: usize, seq: usize, heads: i32, dim: i32, acc: i32) {
    unpack_heads(x, y, batch, seq, heads as usize, dim as usize, acc);
}

/// Apply scaled softmax in place, masking keys beyond each item's valid length.
pub fn softmax_rows(
    s: &mut [f32], rows: usize, queries: usize, keys: usize, heads: i32, key_len: Option<&[u32]>, scale: f32,
) {
    for r in 0..rows {
        let row = &mut s[r * keys..(r + 1) * keys];
        let valid = key_len.map_or(keys, |lens| keys.min(lens[r / (heads as usize * queries)] as usize));
        let max = row[..valid].iter().fold(-1e30_f32, |m, &v| m.max(v * scale));
        let mut sum = 0.0;
        for (j, v) in row.iter_mut().enumerate() {
            *v = if j < valid { (*v * scale - max).exp() } else { 0.0 };
            sum += *v;
        }
        let inv = 1.0 / sum.max(1e-30);
        for v in row {
            *v *= inv;
        }
    }
}

/// Replace probability gradients with gradients of the unscaled logits.
pub fn softmax_bwd_rows(p: &[f32], dp: &mut [f32], rows: usize, keys: usize, scale: f32) {
    for r in 0..rows {
        let pr = &p[r * keys..(r + 1) * keys];
        let dr = &mut dp[r * keys..(r + 1) * keys];
        let sum = dot(pr, dr);
        for j in 0..keys {
            dr[j] = pr[j] * (dr[j] - sum) * scale;
        }
    }
}

/// Add weighted L1 or squared loss to out and write its per-element gradients.
pub fn loss(
    x: &[f32], t: &[f32], w: Option<&[f32]>, col_lim: Option<&[u32]>, seg: usize,
    g: &mut [f32], out: &mut [f32], rows: usize, cols: usize, inv_denom: f32, sq: i32,
) {
    let mut sum = 0.0;
    for i in 0..rows * cols {
        let r = i / cols;
        let mut weight = w.map_or(1.0, |w| w[r]);
        if col_lim.is_some_and(|lim| i % cols >= lim[r / seg] as usize) {
            weight = 0.0;
        }
        let e = x[i] - t[i];
        if sq != 0 {
            sum += weight * e * e;
            g[i] = 2.0 * weight * e * inv_denom;
        } else {
            let sign = if e > 0.0 { 1.0 } else if e < 0.0 { -1.0 } else { 0.0 };
            sum += weight * e.abs();
            g[i] = weight * sign * inv_denom;
        }
    }
    out[0] += sum * inv_denom;
}

/// Scale loss gradients by the upstream scalar and add them to dx.
pub fn scaled_acc(g: &[f32], d: &[f32], dx: &mut [f32], n: usize) {
    for i in 0..n {
        dx[i] += g[i] * d[0];
    }
}

/// Add mean binary cross entropy from logits to out and write its gradients.
pub fn bce(x: &[f32], t: &[f32], g: &mut [f32], out: &mut [f32], n: usize) {
    let inv = 1.0 / n as f32;
    let mut sum = 0.0;
    for i in 0..n {
        let z = x[i];
        sum += z.max(0.0) - z * t[i] + (-z.abs()).exp().ln_1p();
        g[i] = (sigmoid(z) - t[i]) * inv;
    }
    out[0] += sum * inv;
}

// Rotate a harmonic bin by the normalized phase and retain its norms for the gradient.
fn harmonic_bin(a: f32, b: f32, hr: f32, hi: f32) -> (f32, f32, f32, f32) {
    let m2 = a * a + b * b + 1e-6;
    let m = m2.sqrt();
    let (cs, sn) = (a / m, b / m);
    (hr * cs - hi * sn, hr * sn + hi * cs, m2, m)
}

/// Mix the phase-rotated harmonic spectrum and noise spectrum with learned gains.
pub fn hn_filter(
    gh: &[f32], gn: &[f32], pa: &[f32], pb: &[f32], hr: &[f32], hi: &[f32],
    nr: &[f32], ni: &[f32], y: &mut [f32], rows: usize, bins: usize,
) {
    for i in 0..rows * bins {
        let (xr, xi, _, _) = harmonic_bin(pa[i], pb[i], hr[i], hi[i]);
        let (ah, an) = (capped_exp(gh[i]), capped_exp(gn[i]));
        let dst = i / bins * 2 * bins + i % bins;
        y[dst] = ah * xr + an * nr[i];
        y[dst + bins] = ah * xi + an * ni[i];
    }
}

/// Accumulate the requested harmonic/noise gain and phase gradients.
pub fn hn_filter_bwd(
    d: &[f32], gh: &[f32], gn: &[f32], pa: &[f32], pb: &[f32], hr: &[f32], hi: &[f32],
    nr: &[f32], ni: &[f32], mut dgh: Option<&mut [f32]>, mut dgn: Option<&mut [f32]>,
    mut dpa: Option<&mut [f32]>, mut dpb: Option<&mut [f32]>, rows: usize, bins: usize,
) {
    for i in 0..rows * bins {
        let src = i / bins * 2 * bins + i % bins;
        let (dyr, dyi) = (d[src], d[src + bins]);
        let (a, b) = (pa[i], pb[i]);
        let (xr, xi, m2, m) = harmonic_bin(a, b, hr[i], hi[i]);
        let (ah, an) = (capped_exp(gh[i]), capped_exp(gn[i]));
        if let Some(buf) = dgh.as_deref_mut() {
            buf[i] += (dyr * xr + dyi * xi) * ah * if gh[i] < 10.0 { 1.0 } else { 0.0 };
        }
        if let Some(buf) = dgn.as_deref_mut() {
            buf[i] += (dyr * nr[i] + dyi * ni[i]) * an * if gn[i] < 10.0 { 1.0 } else { 0.0 };
        }
        let dcs = ah * (dyr * hr[i] + dyi * hi[i]);
        let dsn = ah * (-dyr * hi[i] + dyi * hr[i]);
        let mcube = m2 * m;
        if let Some(buf) = dpa.as_deref_mut() {
            buf[i] += dcs * (b * b + 1e-6) / mcube - dsn * a * b / mcube;
        }
        if let Some(buf) = dpb.as_deref_mut() {
            buf[i] += dsn * (a * a + 1e-6) / mcube - dcs * a * b / mcube;
        }
    }
}

/// Transform each complex row in place with an unscaled radix-2 FFT.
pub fn fft(re: &mut [f32], im: &mut [f32], batch: usize, n: i32, inverse: i32) {
    let n = n as usize;
    let sign = if inverse != 0 { 1.0 } else { -1.0 };
    for b in 0..batch {
        let re = &mut re[b * n..(b + 1) * n];
        let im = &mut im[b * n..(b + 1) * n];
        for i in 1..n {
            let j = i.reverse_bits() >> (usize::BITS - n.trailing_zeros());
            if i < j {
                re.swap(i, j);
                im.swap(i, j);
            }
        }
        let mut len = 2;
        while len <= n {
            let half = len / 2;
            for k in 0..half {
                let angle = sign * std::f64::consts::TAU * k as f64 / len as f64;
                let (wi, wr) = angle.sin_cos();
                let (wi, wr) = (wi as f32, wr as f32);
                for base in (0..n).step_by(len) {
                    let a = base + k;
                    let b = a + half;
                    let tr = re[b] * wr - im[b] * wi;
                    let ti = re[b] * wi + im[b] * wr;
                    re[b] = re[a] - tr;
                    im[b] = im[a] - ti;
                    re[a] += tr;
                    im[a] += ti;
                }
            }
            len *= 2;
        }
    }
}

/// Extract centered, zero-padded STFT frames with a window and optional sample gain.
pub fn frame(
    x: &[f32], gain: Option<&[f32]>, win: &[f32], re: &mut [f32], im: &mut [f32],
    batch: usize, len: usize, frames: usize, n: i32, hop: i32,
) {
    for b in 0..batch {
        for f in 0..frames {
            for k in 0..n as usize {
                let src = f as i64 * i64::from(hop) - i64::from(n / 2) + k as i64;
                let dst = (b * frames + f) * n as usize + k;
                re[dst] = if src >= 0 && (src as usize) < len {
                    let s = src as usize;
                    x[b * len + s] * win[k] * gain.map_or(1.0, |g| g[s])
                } else {
                    0.0
                };
                im[dst] = 0.0;
            }
        }
    }
}

/// Extract and scale all nonnegative-frequency bins, including imaginary edges.
pub fn half(fr: &[f32], fi: &[f32], hr: &mut [f32], hi: &mut [f32], rows: usize, n: i32, scale: f32) {
    let n = n as usize;
    let bins = n / 2 + 1;
    for r in 0..rows {
        for q in 0..bins {
            hr[r * bins + q] = fr[r * n + q] * scale;
            hi[r * bins + q] = fi[r * n + q] * scale;
        }
    }
}

/// Extract a weighted half spectrum with real DC and Nyquist bins.
pub fn half_c(
    fr: &[f32], fi: &[f32], hr: &mut [f32], hi: &mut [f32], rows: usize, n: i32, c_edge: f32, c_mid: f32,
) {
    let n = n as usize;
    let bins = n / 2 + 1;
    for r in 0..rows {
        for q in 0..bins {
            let edge = q == 0 || q == n / 2;
            let c = if edge { c_edge } else { c_mid };
            hr[r * bins + q] = fr[r * n + q] * c;
            hi[r * bins + q] = if edge { 0.0 } else { fi[r * n + q] * c };
        }
    }
}

/// Expand a weighted half spectrum by conjugate reflection.
pub fn hermitian(
    hr: &[f32], hi: &[f32], fr: &mut [f32], fi: &mut [f32], rows: usize, n: i32, c_edge: f32, c_mid: f32,
) {
    let n = n as usize;
    let bins = n / 2 + 1;
    for r in 0..rows {
        for k in 0..n {
            let q = if k < bins { k } else { n - k };
            let edge = q == 0 || q == n / 2;
            let c = if edge { c_edge } else { c_mid };
            let vi = if edge { 0.0 } else { hi[r * bins + q] * c };
            fr[r * n + k] = hr[r * bins + q] * c;
            fi[r * n + k] = if k < bins { vi } else { -vi };
        }
    }
}

/// Sum overlapping windowed frames into waveforms, optionally normalizing and accumulating.
pub fn overlap_add(
    fr: &[f32], win: &[f32], norm: Option<&[f32]>, y: &mut [f32], batch: usize,
    len: usize, frames: usize, n: i32, hop: i32, scale: f32, acc: i32,
) {
    let (hop, n) = (i64::from(hop), i64::from(n));
    for b in 0..batch {
        for s in 0..len {
            let center = s as i64 + n / 2;
            let lo = ((center - n + hop) / hop).max(0);
            let hi = (center / hop).min(frames as i64 - 1);
            let mut sum = 0.0;
            for f in lo..=hi {
                let k = center - f * hop;
                if (0..n).contains(&k) {
                    let i = (b * frames + f as usize) * n as usize + k as usize;
                    sum += win[k as usize] * fr[i];
                }
            }
            sum *= scale * norm.map_or(1.0, |norm| norm[s]);
            write_or_add(&mut y[b * len + s], sum, acc);
        }
    }
}

/// Compute smoothed complex magnitudes.
pub fn mag(re: &[f32], im: &[f32], m: &mut [f32], n: usize) {
    for i in 0..n {
        m[i] = (re[i] * re[i] + im[i] * im[i] + 1e-9).sqrt();
    }
}

/// Write real and imaginary gradients of the smoothed magnitude.
pub fn mag_bwd(d: &[f32], re: &[f32], im: &[f32], m: &[f32], dre: &mut [f32], dim: &mut [f32], n: usize) {
    for i in 0..n {
        let s = d[i] / m[i];
        dre[i] = s * re[i];
        dim[i] = s * im[i];
    }
}

/// Split the real and imaginary halves of each packed row into separate planes.
pub fn split_ri(y: &[f32], re: &mut [f32], im: &mut [f32], rows: usize, bins: usize) {
    for r in 0..rows {
        let start = r * 2 * bins;
        re[r * bins..(r + 1) * bins].copy_from_slice(&y[start..start + bins]);
        im[r * bins..(r + 1) * bins].copy_from_slice(&y[start + bins..start + 2 * bins]);
    }
}

/// Add real and imaginary planes into their respective halves of each packed row.
pub fn join_ri_acc(re: &[f32], im: &[f32], y: &mut [f32], rows: usize, bins: usize) {
    for r in 0..rows {
        for q in 0..bins {
            let dst = r * 2 * bins + q;
            y[dst] += re[r * bins + q];
            y[dst + bins] += im[r * bins + q];
        }
    }
}

/// Add the squared gradient norm to the existing scalar.
pub fn sumsq(g: &[f32], n: usize, out: &mut [f32]) {
    out[0] += dot(&g[..n], &g[..n]);
}

/// Update AdamW moments and parameters with optional gradient scaling.
pub fn adamw(
    p: &mut [f32], g: &[f32], m: &mut [f32], v: &mut [f32], n: usize,
    lr: f32, b1: f32, b2: f32, eps: f32, wd: f32, bc1: f32, bc2: f32, gscale: Option<&[f32]>,
) {
    let gs = gscale.map_or(1.0, |s| s[0]);
    for i in 0..n {
        let gi = g[i] * gs;
        m[i] = b1 * m[i] + (1.0 - b1) * gi;
        v[i] = b2 * v[i] + (1.0 - b2) * gi * gi;
        let update = (m[i] / bc1) / ((v[i] / bc2).sqrt() + eps);
        p[i] = p[i] * (1.0 - lr * wd) - lr * update;
    }
}

/// Compute the gradient scale that clips its norm to max_norm.
pub fn clip_scale(sumsq: &[f32], max_norm: f32, scale: &mut [f32]) {
    let norm = sumsq[0].sqrt();
    scale[0] = if norm > max_norm { max_norm / norm } else { 1.0 };
}

/// Update the exponential moving average in place.
pub fn ema(e: &mut [f32], p: &[f32], decay: f32, n: usize) {
    for i in 0..n {
        e[i] = decay * e[i] + (1.0 - decay) * p[i];
    }
}

const SPLITMIX_STEP: u64 = 0x9e3779b97f4a7c15;

fn mix64(mut z: u64) -> u64 {
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
    z ^ (z >> 31)
}

// cospif for the Box-Muller angle in [0, 2). Reduce before multiplying by pi
// so half-integers are exact and angles near a zero keep their precision.
fn cos_pi(x: f32) -> f32 {
    let quadrant = (2.0 * x).round();
    let angle = (x - 0.5 * quadrant) * std::f32::consts::PI;
    match quadrant as u32 & 3 {
        0 => angle.cos(),
        2 => -angle.cos(),
        _ if angle == 0.0 => 0.0,
        1 => -angle.sin(),
        _ => angle.sin(),
    }
}

/// Generate one standard normal per index from a pair of SplitMix64 counters.
pub fn randn(y: &mut [f32], n: usize, seed: u64) {
    for i in 0..n {
        let counter = seed.wrapping_add((i as u64).wrapping_mul(2).wrapping_mul(SPLITMIX_STEP));
        let a = mix64(counter);
        let b = mix64(counter.wrapping_add(SPLITMIX_STEP));
        let u1 = ((a >> 40) + 1) as f32 * (1.0 / 16777217.0_f32);
        let u2 = (b >> 40) as f32 * (1.0 / 16777216.0_f32);
        y[i] = (-2.0 * u1.ln()).sqrt() * cos_pi(2.0 * u2);
    }
}

/// Sum harmonics by sine recurrence with a linear taper near the top frequency.
pub fn harmonic(ph: &[f32], hz: &[f32], amp: &[f32], y: &mut [f32], n: usize, top: f32, level: f32) {
    for i in 0..n {
        let (f, a) = (hz[i], amp[i]);
        let mut sum = 0.0;
        if a > 0.0 && f > 0.0 {
            let taper_lo = top * 0.8;
            let count = (top / f) as i32;
            let c2 = 2.0 * ph[i].cos();
            let (mut prev, mut s) = (0.0, ph[i].sin());
            for k in 1..=count {
                let fk = k as f32 * f;
                let gain = if fk > taper_lo { (top - fk) / (top - taper_lo) } else { 1.0 };
                sum += s * gain;
                (prev, s) = (s, c2 * s - prev);
            }
        }
        y[i] = sum * level * a;
    }
}

/// Convert token/frame dot products into Gaussian log-likelihoods in place.
pub fn mas_logp(dot_buf: &mut [f32], mu: &[f32], mel: &[f32], batch: usize, tokens: i32, frames: i32, dim: i32) {
    let (tokens, frames, dim) = (tokens as usize, frames as usize, dim as usize);
    for b in 0..batch {
        for i in 0..tokens {
            let start = (b * tokens + i) * dim;
            let m = &mu[start..start + dim];
            let mu_sq = dot(m, m);
            for j in 0..frames {
                let start = (b * frames + j) * dim;
                let e = &mel[start..start + dim];
                let score = &mut dot_buf[(b * tokens + i) * frames + j];
                *score = *score - 0.5 * mu_sq - 0.5 * dot(e, e);
            }
        }
    }
}

/// Find the best monotonic alignment in place and backtrack its integer durations.
pub fn mas(
    logp: &mut [f32], n_tok: &[u32], n_frame: &[u32], dur: &mut [u32],
    batch: usize, tokens: i32, frames: i32,
) {
    const NEG: f32 = -1e30;
    let (tokens, frames) = (tokens as usize, frames as usize);
    for b in 0..batch {
        let q = &mut logp[b * tokens * frames..(b + 1) * tokens * frames];
        let counts = &mut dur[b * tokens..(b + 1) * tokens];
        let (nt, nf) = (n_tok[b] as usize, n_frame[b] as usize);
        for i in 1..nt {
            q[i * frames] = NEG;
        }
        for j in 1..nf {
            for i in 0..nt {
                let stay = q[i * frames + j - 1];
                let advance = if i > 0 { q[(i - 1) * frames + j - 1] } else { NEG };
                let best = if i > j || nt - 1 - i > nf - 1 - j { NEG } else { stay.max(advance) };
                q[i * frames + j] = best + q[i * frames + j];
            }
        }
        counts.fill(0);
        let mut i = nt.saturating_sub(1);
        for j in (0..nf).rev() {
            counts[i] += 1;
            // A tie stays on this token unless the diagonal forces a move.
            if i > 0 && j > 0 && (i == j || q[(i - 1) * frames + j - 1] > q[i * frames + j - 1]) {
                i -= 1;
            }
        }
    }
}

/// Expand durations into globally indexed encoder rows and log1p token durations.
pub fn dur_to_idx(dur: &[u32], idx: &mut [u32], logdur: &mut [f32], batch: usize, tokens: i32, frames: i32) {
    let (tokens, frames) = (tokens as usize, frames as usize);
    for b in 0..batch {
        let row = &mut idx[b * frames..(b + 1) * frames];
        let mut f = 0;
        for i in 0..tokens {
            let token = b * tokens + i;
            let d = dur[token];
            logdur[token] = (d as f32).ln_1p();
            let end = f + (frames - f).min(d as usize);
            row[f..end].fill(token as u32);
            f = end;
        }
        if f < frames {
            row[f..].fill(((b + 1) * tokens).wrapping_sub(1) as u32);
        }
    }
}

// Paint extras

/// Transpose a row-major matrix, exchanging its channel and token axes.
pub fn paint_transpose_f32(input: &[f32], output: &mut [f32], rows: u32, cols: u32) {
    for r in 0..rows as usize {
        for c in 0..cols as usize {
            output[c * rows as usize + r] = input[r * cols as usize + c];
        }
    }
}

// Rescale the old partial sum and weight the new value against the same running maximum.
fn attention_weights(max: &mut f32, sum: &mut f32, score: f32) -> (f32, f32) {
    let next = max.max(score);
    let alpha = (*max - next).exp();
    let p = (score - next).exp();
    *sum = *sum * alpha + p;
    *max = next;
    (alpha, p)
}

/// Attend over concatenated albedo and material values, then split each wide output head.
pub fn paint_ref_attn_wide_v_f32(
    q: &[f32], k: &[f32], v_alb: &[f32], v_mr: &[f32], o_alb: &mut [f32], o_mr: &mut [f32],
    q_len: u32, kv_len: u32, hidden: u32, heads: u32, scale: f32,
) {
    if heads == 0 || kv_len == 0 {
        return;
    }
    let hidden = hidden as usize;
    let dim = hidden / heads as usize;
    for qi in 0..q_len as usize {
        for h in 0..heads as usize {
            let row = qi * hidden + h * dim;
            let query = &q[row..row + dim];
            let mut acc = [0.0; 256];
            let (mut max, mut sum) = (f32::NEG_INFINITY, 0.0);
            for ki in 0..kv_len as usize {
                let key = ki * hidden + h * dim;
                let score = dot(query, &k[key..key + dim]) * scale;
                let (alpha, p) = attention_weights(&mut max, &mut sum, score);
                for d in 0..2 * dim {
                    let pack = h * 2 * dim + d;
                    let value = if pack < hidden {
                        v_alb[ki * hidden + pack]
                    } else {
                        v_mr[ki * hidden + (pack - hidden)]
                    };
                    acc[d] *= alpha;
                    acc[d] += p * value;
                }
            }
            let inv = 1.0 / sum.max(1e-12);
            for d in 0..dim {
                o_alb[row + d] = acc[d] * inv;
                o_mr[row + d] = acc[dim + d] * inv;
            }
        }
    }
}

/// Compute independent online-softmax self-attention for each batch item and head.
pub fn paint_attn_batched_self_f32(
    q: &[f32], k: &[f32], v: &[f32], out: &mut [f32], batch: u32, seq: u32, hidden: u32, heads: u32, scale: f32,
) {
    if heads == 0 {
        return;
    }
    let (seq, hidden) = (seq as usize, hidden as usize);
    let dim = hidden / heads as usize;
    for b in 0..batch as usize {
        for h in 0..heads as usize {
            let start = b * seq * hidden + h * dim;
            for qi in 0..seq {
                let row = start + qi * hidden;
                let query = &q[row..row + dim];
                let mut acc = [0.0; 128];
                let (mut max, mut sum) = (f32::NEG_INFINITY, 0.0);
                for ki in 0..seq {
                    let key = start + ki * hidden;
                    let score = dot(query, &k[key..key + dim]) * scale;
                    let (alpha, p) = attention_weights(&mut max, &mut sum, score);
                    for d in 0..dim {
                        acc[d] = acc[d] * alpha + p * v[key + d];
                    }
                }
                let inv = 1.0 / sum.max(1e-12);
                for d in 0..dim {
                    out[row + d] = acc[d] * inv;
                }
            }
        }
    }
}

/// Scale the first n paint tensor elements.
pub fn paint_scale_f32(input: &[f32], output: &mut [f32], factor: f32, n: u32) {
    scale(input, output, factor, n as usize);
}

/// Rotate adjacent component pairs using the token's voxel coordinates on three axes.
pub fn paint_pose_rope_f32(x: &[f32], xyz: &[u32], out: &mut [f32], seq: u32, hidden: u32, heads: u32, voxel_res: u32) {
    if heads == 0 {
        return;
    }
    let dim = hidden / heads;
    let dim_xy = (dim / 8) * 3;
    let dim_z = (dim / 8) * 2;
    let pairs_xy = dim_xy / 2;
    for s in 0..seq as usize {
        for h in 0..heads as usize {
            // The launcher dispatches at most 128 pairs. Incomplete axis pairs are untouched.
            for pair in 0..(dim / 2).min(128) {
                let (axis, local, axis_dim) = if pair < pairs_xy {
                    (0, pair, dim_xy)
                } else if pair < 2 * pairs_xy {
                    (1, pair - pairs_xy, dim_xy)
                } else {
                    let local = pair - 2 * pairs_xy;
                    if local >= dim_z / 2 {
                        break;
                    }
                    (2, local, dim_z)
                };
                let mut pos = xyz[s * 3 + axis];
                if voxel_res > 0 {
                    pos = pos.min(voxel_res - 1);
                }
                let freq = (-10000.0_f32.ln() * (2.0 * local as f32) / axis_dim as f32).exp();
                let (sn, cs) = (pos as f32 * freq).sin_cos();
                let i = s * hidden as usize + h * dim as usize + pair as usize * 2;
                out[i] = x[i] * cs - x[i + 1] * sn;
                out[i + 1] = x[i + 1] * cs + x[i] * sn;
            }
        }
    }
}

/// Pack token-major paint heads into independent head-major sequences.
pub fn paint_pack_heads_f32(input: &[f32], output: &mut [f32], batch: u32, seq: u32, heads: u32, head_dim: u32) {
    pack_heads(input, output, batch as usize, seq as usize, heads as usize, head_dim as usize);
}

/// Restore token-major paint heads from head-major sequences.
pub fn paint_unpack_heads_f32(input: &[f32], output: &mut [f32], batch: u32, seq: u32, heads: u32, head_dim: u32) {
    unpack_heads(input, output, batch as usize, seq as usize, heads as usize, head_dim as usize, 0);
}

/// Compute per-image group statistics in f64 and apply the channel affine transform in f32.
pub fn paint_gn_batched_f32(
    input: &[f32], gamma: &[f32], beta: &[f32], stats: &mut [f32], output: &mut [f32],
    width: u32, height: u32, channels: u32, groups: u32, batch: u32, eps: f32,
) {
    let plane = width as usize * height as usize;
    if plane == 0 || channels == 0 || groups == 0 {
        return;
    }
    let cpg = (channels / groups) as usize;
    let count = (plane * cpg) as f64;
    let batch = batch as usize;
    for b in 0..batch {
        for g in 0..groups as usize {
            let mut sum = 0.0;
            let mut sum_sq = 0.0;
            for c in g * cpg..(g + 1) * cpg {
                let row = (c * batch + b) * plane;
                for &v in &input[row..row + plane] {
                    let v = f64::from(v);
                    sum += v;
                    sum_sq += v * v;
                }
            }
            let mean = sum / count;
            let var = (sum_sq / count - mean * mean).max(0.0);
            let idx = 2 * (b * groups as usize + g);
            stats[idx] = mean as f32;
            stats[idx + 1] = (1.0 / (var + f64::from(eps)).sqrt()) as f32;
            for c in g * cpg..(g + 1) * cpg {
                let row = (c * batch + b) * plane;
                for i in row..row + plane {
                    output[i] = (input[i] - stats[idx]) * stats[idx + 1] * gamma[c] + beta[c];
                }
            }
        }
    }
}

// Plane-based multi-view PatchMatch

type Vec3 = [f32; 3];

fn dot3(a: Vec3, b: Vec3) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn normalize(a: Vec3) -> Vec3 {
    let len = dot3(a, a).sqrt();
    a.map(|v| v / len)
}

#[derive(Clone, Copy)]
struct Pixel {
    x: i64,
    y: i64,
    index: usize,
}

fn ray(camera: &GeometryCamera, pixel: Pixel) -> Vec3 {
    [(pixel.x as f32 - camera.k[2]) / camera.k[0], (pixel.y as f32 - camera.k[3]) / camera.k[1], 1.0]
}

fn draw(seed: u64, iteration: u64, index: usize, slot: u64) -> f32 {
    let counter = seed ^ (iteration << 48) ^ (slot << 40) ^ index as u64;
    let bits = mix64(counter.wrapping_add(SPLITMIX_STEP));
    (2.0 * (bits >> 11) as f64 / 9007199254740992.0 - 1.0) as f32
}

fn random_depth(p: &GeometryParams, u: f32) -> f32 {
    let low = 1.0 / p.depth_max;
    1.0 / (low + (1.0 / p.depth_min - low) * (u + 1.0) * 0.5)
}

fn random_normal(direction: Vec3, u1: f32, u2: f32) -> Vec3 {
    let axis = normalize(direction).map(|v| -v);
    let tangent = normalize([axis[2], 0.0, -axis[0]]);
    let bitangent = [
        axis[1] * tangent[2] - axis[2] * tangent[1],
        axis[2] * tangent[0] - axis[0] * tangent[2],
        axis[0] * tangent[1] - axis[1] * tangent[0],
    ];
    let cosine = (1.0 - u1) * 0.5;
    let azimuth = std::f32::consts::PI * (u2 + 1.0);
    let sine = (1.0 - cosine * cosine).sqrt();
    let (sa, ca) = sincos_device(azimuth);
    normalize(std::array::from_fn(|i| axis[i] * cosine + sine * (tangent[i] * ca + bitangent[i] * sa)))
}

/// (sin x, cos x) as the device computes them (nvcc's sinf/cosf for |x| up to
/// about 2^17): a three-part Cody-Waite reduction by pi/2 and the f32 minimax
/// polynomials, every step one fma. Host sin_cos rounds apart by an ulp, which
/// is enough to send a PatchMatch perturbation to another hypothesis.
fn sincos_device(x: f32) -> (f32, f32) {
    let j = (x * 0.636619747).round_ties_even();
    let mut r = j.mul_add(-1.57079601, x);
    r = j.mul_add(-3.13916473e-7, r);
    r = j.mul_add(-5.39030253e-15, r);
    let s = r * r;
    let mut p = 2.86567956e-6f32.mul_add(s, -1.98559923e-4);
    p = p.mul_add(s, 8.33338592e-3);
    p = p.mul_add(s, -1.66666672e-1);
    let mut sn = p.mul_add(r * s, r);
    let mut q = 2.44677067e-5f32.mul_add(s, -1.38877297e-3);
    q = q.mul_add(s, 4.16666567e-2);
    q = q.mul_add(s, -0.5);
    let mut cs = q.mul_add(s, 1.0);
    let k = (j as i32 as u32) & 3;
    if k & 1 != 0 {
        std::mem::swap(&mut sn, &mut cs);
    }
    if k & 2 != 0 {
        sn = -sn;
    }
    if (k + 1) & 2 != 0 {
        cs = -cs;
    }
    (sn, cs)
}

#[derive(Clone, Copy)]
struct Hypothesis {
    depth: f32,
    normal: Vec3,
    cost: f32,
}

impl Hypothesis {
    fn load(map: &[f32], index: usize) -> Self {
        let p = &map[index * 5..];
        Self { depth: p[0], normal: [p[1], p[2], p[3]], cost: p[4] }
    }

    fn save(self, map: &mut [f32], index: usize) {
        let [nx, ny, nz] = self.normal;
        map[index * 5..index * 5 + 5].copy_from_slice(&[self.depth, nx, ny, nz, self.cost]);
    }
}

// Bilinear sampling includes the last row/column and rejects out-of-image projections.
fn sample(image: &[f32], camera: &GeometryCamera, x: f32, y: f32) -> Option<f32> {
    let xmax = camera.width - 1;
    let ymax = camera.height - 1;
    if !x.is_finite() || !y.is_finite() || x < 0.0 || y < 0.0 || x > xmax as f32 || y > ymax as f32 {
        return None;
    }
    let x0 = (x.floor() as u32).min(xmax);
    let y0 = (y.floor() as u32).min(ymax);
    let x1 = (x0 + 1).min(xmax);
    let y1 = (y0 + 1).min(ymax);
    let (tx, ty) = (x - x0 as f32, y - y0 as f32);
    let at = |x: u32, y: u32| image[y as usize * camera.width as usize + x as usize];
    let a = at(x0, y0) * (1.0 - tx) + at(x1, y0) * tx;
    let b = at(x0, y1) * (1.0 - tx) + at(x1, y1) * tx;
    Some(a * (1.0 - ty) + b * ty)
}

// Construct the plane-induced pixel-to-pixel homography, applying both cameras' intrinsics.
fn homography(reference: &GeometryCamera, source: &GeometryCamera, delta: f32, normal: Vec3) -> [f32; 9] {
    let mut h = [0.0; 9];
    for i in 0..3 {
        let row = i * 3;
        for j in 0..3 {
            h[row + j] = source.rotation[row + j] - source.translation[i] * normal[j] / delta;
        }
        h[row] /= reference.k[0];
        h[row + 1] /= reference.k[1];
        h[row + 2] -= h[row] * reference.k[2] + h[row + 1] * reference.k[3];
    }
    for j in 0..3 {
        h[j] = source.k[0] * h[j] + source.k[2] * h[6 + j];
        h[3 + j] = source.k[1] * h[3 + j] + source.k[3] * h[6 + j];
    }
    h
}

struct PatchMatch<'a> {
    images: &'a [f32],
    cameras: &'a [GeometryCamera],
    p: &'a GeometryParams,
}

impl PatchMatch<'_> {
    fn in_region(&self, x: i64, y: i64) -> bool {
        let radius = i64::from(self.p.radius);
        let r = &self.cameras[0];
        x >= radius && y >= radius && x < i64::from(r.width) - radius && y < i64::from(r.height) - radius
    }

    // Bilaterally weighted normalized cross-correlation. Invalid patches cost 2.
    fn ncc(&self, source: &GeometryCamera, h: &[f32; 9], pixel: Pixel) -> f32 {
        let reference = &self.cameras[0];
        let reference_image = &self.images[reference.offset as usize..];
        let source_image = &self.images[source.offset as usize..];
        let center = reference_image[pixel.index];
        let (mut sw, mut sr, mut ss) = (0.0, 0.0, 0.0);
        let (mut srr, mut sss, mut srs) = (0.0, 0.0, 0.0);
        let mut first = 0.0;
        let span = u64::from(self.p.radius) * 2;
        let offsets = (0..=span).step_by(self.p.step as usize);
        for oy in offsets.clone() {
            for ox in offsets.clone() {
                let dx = ox as f32 - self.p.radius as f32;
                let dy = oy as f32 - self.p.radius as f32;
                let (qx, qy) = (pixel.x as f32 + dx, pixel.y as f32 + dy);
                let Some(rv) = sample(reference_image, reference, qx, qy) else { return 2.0 };
                let w = h[6] * qx + h[7] * qy + h[8];
                if !w.is_finite() || w <= 0.0 {
                    return 2.0;
                }
                let sx = (h[0] * qx + h[1] * qy + h[2]) / w;
                let sy = (h[3] * qx + h[4] * qy + h[5]) / w;
                let Some(sv) = sample(source_image, source, sx, sy) else { return 2.0 };
                if ox == 0 && oy == 0 {
                    first = sv;
                }
                let (rv, sv) = (rv - center, sv - first);
                let (wx, wy) = (dx / self.p.sigma_spatial, dy / self.p.sigma_spatial);
                let wc = rv / self.p.sigma_color;
                let weight = (-0.5 * (wx * wx + wy * wy + wc * wc)).exp();
                sw += weight;
                sr += weight * rv;
                ss += weight * sv;
                srr += weight * rv * rv;
                sss += weight * sv * sv;
                srs += weight * rv * sv;
            }
        }
        let (mr, ms) = (sr / sw, ss / sw);
        let (vr, vs) = (srr / sw - mr * mr, sss / sw - ms * ms);
        if !vr.is_finite() || !vs.is_finite() || vr < 1e-6 || vs < 1e-6 {
            return 2.0;
        }
        let covariance = srs / sw - mr * ms;
        (1.0 - covariance / (vr * vs).sqrt()).max(0.0).min(2.0)
    }

    fn cost(&self, pixel: Pixel, depth: f32, normal: Vec3) -> f32 {
        let reference = &self.cameras[0];
        let nd = dot3(normal, ray(reference, pixel));
        if !depth.is_finite() || depth <= 0.0 || !normal.iter().all(|v| v.is_finite()) || nd >= 0.0 {
            return 2.0;
        }
        let delta = -depth * nd;
        let mut costs = [0.0; 16];
        let mut valid = 0;
        for source in &self.cameras[1..1 + self.p.sources as usize] {
            let h = homography(reference, source, delta, normal);
            let v = self.ncc(source, &h, pixel);
            if v < 2.0 {
                let mut j = valid;
                while j > 0 && v < costs[j - 1] {
                    costs[j] = costs[j - 1];
                    j -= 1;
                }
                costs[j] = v;
                valid += 1;
            }
        }
        let count = valid.min(self.p.top_k as usize);
        if count == 0 {
            return 2.0;
        }
        costs[..count].iter().fold(0.0, |sum, &v| sum + v) / count as f32
    }

    fn consider(&self, pixel: Pixel, best: &mut Hypothesis, depth: f32, normal: Vec3) {
        let cost = self.cost(pixel, depth, normal);
        if cost < best.cost {
            *best = Hypothesis { depth, normal, cost };
        }
    }
}

/// Initialize or rescore each reference pixel's depth, normal and multi-view cost.
pub fn geometry_init(images: &[f32], cameras: &[GeometryCamera], params: &GeometryParams, map: &mut [f32], initial: u32) {
    let ctx = PatchMatch { images, cameras, p: params };
    let r = &cameras[0];
    let count = (params.width as usize * params.height as usize).min(r.width as usize * r.height as usize);
    for index in 0..count {
        let pixel = Pixel { x: (index % r.width as usize) as i64, y: (index / r.width as usize) as i64, index };
        let mut h = if initial != 0 {
            Hypothesis::load(map, index)
        } else {
            let u = |slot| draw(params.seed, 0xffff, index, slot);
            Hypothesis {
                depth: random_depth(params, u(0)),
                normal: random_normal(ray(r, pixel), u(1), u(2)),
                cost: 2.0,
            }
        };
        h.cost = if ctx.in_region(pixel.x, pixel.y) { ctx.cost(pixel, h.depth, h.normal) } else { 2.0 };
        h.save(map, index);
    }
}

/// Propagate and refine plane hypotheses for one checkerboard colour in index order.
pub fn geometry_sweep(
    images: &[f32], cameras: &[GeometryCamera], params: &GeometryParams, map: &mut [f32], sweep: GeometrySweep,
) {
    const NEIGHBOURS: [(i64, i64); 8] = [(0, -1), (0, 1), (-1, 0), (1, 0), (0, -5), (0, 5), (-5, 0), (5, 0)];
    let ctx = PatchMatch { images, cameras, p: params };
    let r = &cameras[0];
    let half_width = (r.width as usize).div_ceil(2);
    let count = (params.width as usize).div_ceil(2) * params.height as usize;
    for i in 0..count {
        let y = (i / half_width) as i64;
        let x = 2 * (i % half_width) as i64 + (i64::from(sweep.colour) + y) % 2;
        if !ctx.in_region(x, y) {
            continue;
        }
        let index = y as usize * r.width as usize + x as usize;
        let pixel = Pixel { x, y, index };
        let mut best = Hypothesis::load(map, index);
        for (dx, dy) in NEIGHBOURS {
            let (nx, ny) = (x + dx, y + dy);
            if ctx.in_region(nx, ny) {
                let neighbour = Hypothesis::load(map, ny as usize * r.width as usize + nx as usize);
                ctx.consider(pixel, &mut best, neighbour.depth, neighbour.normal);
            }
        }

        // Every refinement uses the propagation winner, including after a refinement wins.
        let (d, n) = (best.depth, best.normal);
        let u = |slot| draw(params.seed, sweep.iteration, index, slot);
        let (lo, hi) = (1.0 / params.depth_max, 1.0 / params.depth_min);
        let inverse = 1.0 / d + sweep.scale * 0.25 * (hi - lo) * u(0);
        let dp = 1.0 / inverse.max(lo).min(hi);
        let direction = ray(r, pixel);
        let mut np = std::array::from_fn(|j| n[j] + sweep.scale * 0.5 * u(j as u64 + 1));
        if dot3(np, np) > 0.0 {
            np = normalize(np);
            if dot3(np, direction) >= 0.0 {
                np = np.map(|v| -v);
            }
        } else {
            np = n;
        }
        let dr = random_depth(params, u(4));
        let nr = random_normal(direction, u(5), u(6));
        for (depth, normal) in [(dp, n), (d, np), (dp, np), (dr, n), (d, nr)] {
            ctx.consider(pixel, &mut best, depth, normal);
        }
        best.save(map, index);
    }
}
