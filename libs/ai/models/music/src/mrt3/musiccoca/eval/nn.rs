#![forbid(unsafe_code)]

//! Neural-network TFLite kernels: `CONV_2D`, `DEPTHWISE_CONV_2D`, `AVERAGE_POOL_2D`,
//! `MAX_POOL_2D`, `FULLY_CONNECTED`, `BATCH_MATMUL`, `SOFTMAX`, `L2_NORMALIZATION`,
//! `QUANTIZE`, and `DEQUANTIZE`.

use super::{
    apply_activation, broadcast_shape, broadcast_strides, check_host_bytes, checked_numel,
    req_input, strides_for, TensorData, TensorValue,
};
use crate::mrt3::musiccoca::flatbuf::{
    ActivationFunction, BuiltinOptions, Padding, QuantizationParameters, TensorDesc, TensorType,
};
use crate::mrt3::musiccoca::MusicCoCaError;
use crate::mrt3::ops::dot;

// ---------------------------------------------------------------------------
// Quantization / Dequantization helpers (overflow-safe f64 domain)
// ---------------------------------------------------------------------------

fn validate_qparams(
    q: &QuantizationParameters,
    shape: &[usize],
    storage_dtype: TensorType,
    expected_per_channel_axis: Option<usize>,
) -> Result<usize, MusicCoCaError> {
    if q.scale.is_empty() {
        return Err(MusicCoCaError::EvalError("quantization has empty scale".into()));
    }
    if q.scale.iter().any(|&s| !s.is_finite() || s <= 0.0) {
        return Err(MusicCoCaError::NumericError(
            "quantization scale must be positive and finite".into(),
        ));
    }
    if !q.zero_point.is_empty() && q.zero_point.len() != 1 && q.zero_point.len() != q.scale.len() {
        return Err(MusicCoCaError::EvalError(format!(
            "quantization zero_point len {} does not match scale len {}",
            q.zero_point.len(),
            q.scale.len()
        )));
    }
    let (zp_lo, zp_hi) = match storage_dtype {
        TensorType::Int8 => (i64::from(i8::MIN), i64::from(i8::MAX)),
        TensorType::UInt8 => (0i64, 255i64),
        TensorType::Int32 => (i64::from(i32::MIN), i64::from(i32::MAX)),
        _ => (i64::from(i32::MIN), i64::from(i32::MAX)),
    };
    if q.zero_point.iter().any(|&z| z < zp_lo || z > zp_hi) {
        return Err(MusicCoCaError::NumericError(format!(
            "quantization zero_point out of range [{zp_lo}, {zp_hi}] for {storage_dtype:?}"
        )));
    }
    if q.scale.len() == 1 {
        return Ok(0);
    }
    if q.quantized_dimension < 0 {
        return Err(MusicCoCaError::ShapeMismatch(format!(
            "negative quantized_dimension {}",
            q.quantized_dimension
        )));
    }
    let axis = q.quantized_dimension as usize;
    if let Some(exp) = expected_per_channel_axis {
        if axis != exp {
            return Err(MusicCoCaError::ShapeMismatch(format!(
                "per-channel quantized_dimension {axis} != expected axis {exp}"
            )));
        }
    }
    let dim = *shape.get(axis).ok_or_else(|| {
        MusicCoCaError::ShapeMismatch(format!(
            "quantized_dimension {axis} out of bounds for shape {shape:?}"
        ))
    })?;
    if q.scale.len() != dim {
        return Err(MusicCoCaError::ShapeMismatch(format!(
            "per-channel scale len {} != shape[{axis}] ({dim})",
            q.scale.len()
        )));
    }
    Ok(axis)
}

fn dequant_to_f32(t: &TensorValue, expected_axis: Option<usize>) -> Result<Vec<f32>, MusicCoCaError> {
    match &t.data {
        TensorData::F32(v) => Ok(v.clone()),
        TensorData::I8(v) => dequant_slice_f64(
            v.iter().map(|&x| f64::from(x)),
            &t.shape,
            TensorType::Int8,
            t.quantization.as_ref(),
            expected_axis,
        ),
        TensorData::U8(v) => dequant_slice_f64(
            v.iter().map(|&x| f64::from(x)),
            &t.shape,
            TensorType::UInt8,
            t.quantization.as_ref(),
            expected_axis,
        ),
        TensorData::I32(v) => dequant_slice_f64(
            v.iter().map(|&x| f64::from(x)),
            &t.shape,
            TensorType::Int32,
            t.quantization.as_ref(),
            expected_axis,
        ),
        other => Err(MusicCoCaError::EvalError(format!(
            "cannot dequantize {:?} tensor to f32",
            other.dtype()
        ))),
    }
}

fn dequant_slice_f64(
    vals: impl ExactSizeIterator<Item = f64>,
    shape: &[usize],
    storage_dtype: TensorType,
    qopt: Option<&QuantizationParameters>,
    expected_axis: Option<usize>,
) -> Result<Vec<f32>, MusicCoCaError> {
    let n = vals.len();
    check_host_bytes((n as u64).saturating_mul(4), "dequantize")?;
    let Some(q) = qopt else {
        return Err(MusicCoCaError::EvalError(
            "quantized integer tensor missing QuantizationParameters".into(),
        ));
    };
    let axis = validate_qparams(q, shape, storage_dtype, expected_axis)?;
    let mut out = Vec::with_capacity(n);
    if q.scale.len() == 1 {
        let s = f64::from(q.scale[0]);
        let zp = q.zero_point.first().copied().unwrap_or(0) as f64;
        for x in vals {
            out.push((s * (x - zp)) as f32);
        }
    } else {
        let strides = strides_for(shape);
        let axis_stride = strides[axis];
        let axis_len = shape[axis];
        for (idx, x) in vals.enumerate() {
            let ch = (idx / axis_stride) % axis_len;
            let s = f64::from(q.scale[ch]);
            let zp = if q.zero_point.len() > 1 {
                q.zero_point[ch]
            } else {
                q.zero_point.first().copied().unwrap_or(0)
            } as f64;
            out.push((s * (x - zp)) as f32);
        }
    }
    Ok(out)
}

fn quantize_from_f32(
    vals: &[f32],
    shape: &[usize],
    out_desc: &TensorDesc,
) -> Result<TensorValue, MusicCoCaError> {
    let q = out_desc.quantization.as_ref().ok_or_else(|| {
        MusicCoCaError::EvalError("QUANTIZE output missing QuantizationParameters".into())
    })?;
    let axis = validate_qparams(q, shape, out_desc.dtype, None)?;
    check_host_bytes(vals.len() as u64, "quantize")?;
    let strides = strides_for(shape);
    let axis_stride = if q.scale.len() > 1 { strides[axis] } else { 1 };
    let axis_len = if q.scale.len() > 1 { shape[axis] } else { 1 };

    let quant_f64 = |idx: usize, x: f32, lo: f64, hi: f64| -> Result<f64, MusicCoCaError> {
        if !x.is_finite() {
            return Err(MusicCoCaError::NumericError("QUANTIZE saw non-finite float".into()));
        }
        let ch = if q.scale.len() > 1 { (idx / axis_stride) % axis_len } else { 0 };
        let s = f64::from(q.scale[ch]);
        let zp = if q.zero_point.len() > 1 {
            q.zero_point[ch]
        } else {
            q.zero_point.first().copied().unwrap_or(0)
        } as f64;
        // Clamp in f64 before casting so extreme x/s never overflows i64.
        Ok(((f64::from(x) / s).round() + zp).clamp(lo, hi))
    };

    let data = match out_desc.dtype {
        TensorType::Int8 => {
            let mut out = Vec::with_capacity(vals.len());
            for (i, &x) in vals.iter().enumerate() {
                out.push(quant_f64(i, x, -128.0, 127.0)? as i8);
            }
            TensorData::I8(out)
        }
        TensorType::UInt8 => {
            let mut out = Vec::with_capacity(vals.len());
            for (i, &x) in vals.iter().enumerate() {
                out.push(quant_f64(i, x, 0.0, 255.0)? as u8);
            }
            TensorData::U8(out)
        }
        other => {
            return Err(MusicCoCaError::EvalError(format!(
                "QUANTIZE unsupported output dtype {other:?}"
            )));
        }
    };
    Ok(TensorValue {
        dtype: out_desc.dtype,
        shape: shape.to_vec(),
        data,
        quantization: out_desc.quantization.clone(),
    })
}

pub(super) fn eval_dequantize(inputs: &[Option<&TensorValue>]) -> Result<TensorValue, MusicCoCaError> {
    let x = req_input(inputs, 0, "DEQUANTIZE")?;
    let f = dequant_to_f32(x, None)?;
    TensorValue::from_f32(x.shape.clone(), f)
}

pub(super) fn eval_quantize(
    inputs: &[Option<&TensorValue>],
    out_desc: &TensorDesc,
) -> Result<TensorValue, MusicCoCaError> {
    let x = req_input(inputs, 0, "QUANTIZE")?;
    let f = match &x.data {
        TensorData::F32(v) => v.clone(),
        _ => dequant_to_f32(x, None)?,
    };
    quantize_from_f32(&f, &x.shape, out_desc)
}

fn finish_maybe_quantized(
    vals: Vec<f32>,
    shape: Vec<usize>,
    out_desc: &TensorDesc,
) -> Result<TensorValue, MusicCoCaError> {
    match out_desc.dtype {
        TensorType::Float32 | TensorType::Float16 | TensorType::BFloat16 => {
            TensorValue::from_f32(shape, vals)
        }
        TensorType::Int8 | TensorType::UInt8 => quantize_from_f32(&vals, &shape, out_desc),
        other => Err(MusicCoCaError::EvalError(format!(
            "unsupported neural op output dtype {other:?}"
        ))),
    }
}

fn read_bias(
    bias_opt: Option<&TensorValue>,
    out_channels: usize,
    op_name: &str,
) -> Result<Option<Vec<f32>>, MusicCoCaError> {
    let Some(b) = bias_opt else {
        return Ok(None);
    };
    let v = dequant_to_f32(b, Some(0))?;
    if v.len() != out_channels {
        return Err(MusicCoCaError::ShapeMismatch(format!(
            "{op_name}: bias len {} != output channels {out_channels}",
            v.len()
        )));
    }
    Ok(Some(v))
}

fn dynamic_quantize_rows(x: &mut [f32], row_len: usize, asymmetric: bool) {
    if row_len == 0 {
        return;
    }
    for row in x.chunks_exact_mut(row_len) {
        if asymmetric {
            let (mut lo, mut hi) = (0.0f32, 0.0f32);
            for &v in row.iter() {
                lo = lo.min(v);
                hi = hi.max(v);
            }
            let scale = (hi - lo) / 255.0;
            if scale > 0.0 && scale.is_finite() {
                let zp = (-128.0 - lo / scale).round().clamp(-128.0, 127.0);
                for v in row.iter_mut() {
                    let q = (*v / scale + zp).round().clamp(-128.0, 127.0);
                    *v = (q - zp) * scale;
                }
            }
        } else {
            let max_abs = row.iter().fold(0.0f32, |m, &v| m.max(v.abs()));
            let scale = max_abs / 127.0;
            if scale > 0.0 && scale.is_finite() {
                for v in row.iter_mut() {
                    let q = (*v / scale).round().clamp(-127.0, 127.0);
                    *v = q * scale;
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// FULLY_CONNECTED & BATCH_MATMUL
// ---------------------------------------------------------------------------

pub(super) fn eval_fully_connected(
    opts: &BuiltinOptions,
    inputs: &[Option<&TensorValue>],
    out_desc: &TensorDesc,
) -> Result<TensorValue, MusicCoCaError> {
    let (act, weights_format, keep_num_dims, asym_quant) = match *opts {
        BuiltinOptions::FullyConnected {
            fused_activation,
            weights_format,
            keep_num_dims,
            asymmetric_quantize_inputs,
        } => (fused_activation, weights_format, keep_num_dims, asymmetric_quantize_inputs),
        _ => return Err(MusicCoCaError::EvalError("FULLY_CONNECTED missing options".into())),
    };
    if weights_format != 0 {
        return Err(MusicCoCaError::EvalError(format!(
            "FULLY_CONNECTED unsupported weights_format {weights_format}"
        )));
    }
    let input = req_input(inputs, 0, "FULLY_CONNECTED")?;
    let weight = req_input(inputs, 1, "FULLY_CONNECTED")?;
    if weight.shape.len() != 2 {
        return Err(MusicCoCaError::ShapeMismatch(format!(
            "FULLY_CONNECTED weights must be rank 2, got {:?}",
            weight.shape
        )));
    }
    let (units, in_depth) = (weight.shape[0], weight.shape[1]);
    if in_depth == 0 {
        return Err(MusicCoCaError::ShapeMismatch("FULLY_CONNECTED in_depth is 0".into()));
    }
    let out_shape = if keep_num_dims {
        if input.shape.is_empty() || *input.shape.last().unwrap() != in_depth {
            return Err(MusicCoCaError::ShapeMismatch(format!(
                "FULLY_CONNECTED keep_num_dims input {:?} last dim != {in_depth}",
                input.shape
            )));
        }
        let mut s = input.shape.clone();
        *s.last_mut().unwrap() = units;
        s
    } else {
        let total = input.numel();
        if total % in_depth != 0 {
            return Err(MusicCoCaError::ShapeMismatch(format!(
                "FULLY_CONNECTED input elements {total} not divisible by {in_depth}"
            )));
        }
        vec![total / in_depth, units]
    };

    let out_numel = checked_numel(&out_shape)?;
    if out_numel == 0 {
        return finish_maybe_quantized(Vec::new(), out_shape, out_desc);
    }
    check_host_bytes((out_numel as u64).saturating_mul(4), "FULLY_CONNECTED")?;

    let mut x = dequant_to_f32(input, None)?;
    if matches!(input.data, TensorData::F32(_)) && matches!(weight.data, TensorData::I8(_)) {
        dynamic_quantize_rows(&mut x, in_depth, asym_quant);
    }
    let w = dequant_to_f32(weight, Some(0))?;
    let bias = read_bias(inputs.get(2).and_then(|b| *b), units, "FULLY_CONNECTED")?;
    let batch = x.len() / in_depth;
    let mut out = vec![0.0f32; batch * units];
    for b in 0..batch {
        let xr = &x[b * in_depth..(b + 1) * in_depth];
        for o in 0..units {
            let wr = &w[o * in_depth..(o + 1) * in_depth];
            let acc = dot(xr, wr) + bias.as_ref().map_or(0.0, |bv| bv[o]);
            out[b * units + o] = apply_activation(acc, act)?;
        }
    }
    finish_maybe_quantized(out, out_shape, out_desc)
}

pub(super) fn eval_batch_matmul(
    opts: &BuiltinOptions,
    inputs: &[Option<&TensorValue>],
    out_desc: &TensorDesc,
) -> Result<TensorValue, MusicCoCaError> {
    let (adj_x, adj_y, asym_quant) = match *opts {
        BuiltinOptions::BatchMatMul { adj_x, adj_y, asymmetric_quantize_inputs } => {
            (adj_x, adj_y, asymmetric_quantize_inputs)
        }
        BuiltinOptions::None => (false, false, false),
        _ => return Err(MusicCoCaError::EvalError("BATCH_MATMUL unexpected options".into())),
    };
    let lhs = req_input(inputs, 0, "BATCH_MATMUL")?;
    let rhs = req_input(inputs, 1, "BATCH_MATMUL")?;
    if lhs.shape.len() < 2 || rhs.shape.len() < 2 {
        return Err(MusicCoCaError::ShapeMismatch(format!(
            "BATCH_MATMUL requires rank >= 2, got {:?} and {:?}",
            lhs.shape, rhs.shape
        )));
    }
    let (lr, rr) = (lhs.shape.len(), rhs.shape.len());
    let (l_rows, l_cols) = (lhs.shape[lr - 2], lhs.shape[lr - 1]);
    let (r_rows, r_cols) = (rhs.shape[rr - 2], rhs.shape[rr - 1]);
    let (m, k_l) = if adj_x { (l_cols, l_rows) } else { (l_rows, l_cols) };
    let (k_r, n) = if adj_y { (r_cols, r_rows) } else { (r_rows, r_cols) };
    if k_l != k_r {
        return Err(MusicCoCaError::ShapeMismatch(format!(
            "BATCH_MATMUL inner dim mismatch {k_l} != {k_r}"
        )));
    }
    let k = k_l;
    let batch_shape = broadcast_shape(&lhs.shape[..lr - 2], &rhs.shape[..rr - 2])?;
    let mut out_shape = batch_shape.clone();
    out_shape.push(m);
    out_shape.push(n);
    let out_numel = checked_numel(&out_shape)?;
    if out_numel == 0 {
        return finish_maybe_quantized(Vec::new(), out_shape, out_desc);
    }
    check_host_bytes((out_numel as u64).saturating_mul(4), "BATCH_MATMUL")?;

    let mut lf = dequant_to_f32(lhs, None)?;
    if matches!(lhs.data, TensorData::F32(_)) && matches!(rhs.data, TensorData::I8(_)) && !adj_x {
        dynamic_quantize_rows(&mut lf, l_cols, asym_quant);
    }
    let rf = dequant_to_f32(rhs, None)?;
    let batch_total = checked_numel(&batch_shape)?;
    let l_bstrides = broadcast_strides(&lhs.shape[..lr - 2], &batch_shape);
    let r_bstrides = broadcast_strides(&rhs.shape[..rr - 2], &batch_shape);
    let l_mat_size = l_rows.checked_mul(l_cols).ok_or_else(|| MusicCoCaError::ShapeMismatch("lhs mat overflow".into()))?;
    let r_mat_size = r_rows.checked_mul(r_cols).ok_or_else(|| MusicCoCaError::ShapeMismatch("rhs mat overflow".into()))?;
    let out_mat_size = m.checked_mul(n).ok_or_else(|| MusicCoCaError::ShapeMismatch("out mat overflow".into()))?;

    let mut out = vec![0.0f32; out_numel];
    let mut coords = vec![0usize; batch_shape.len()];
    for b in 0..batch_total {
        let (mut lb, mut rb) = (0usize, 0usize);
        for d in 0..batch_shape.len() {
            lb += coords[d] * l_bstrides[d];
            rb += coords[d] * r_bstrides[d];
        }
        let l_slice = &lf[lb * l_mat_size..(lb + 1) * l_mat_size];
        let r_slice = &rf[rb * r_mat_size..(rb + 1) * r_mat_size];
        let o_slice = &mut out[b * out_mat_size..(b + 1) * out_mat_size];
        for i in 0..m {
            for j in 0..n {
                let mut acc = 0.0f32;
                for p in 0..k {
                    let av = if adj_x { l_slice[p * l_cols + i] } else { l_slice[i * l_cols + p] };
                    let bv = if adj_y { r_slice[j * r_cols + p] } else { r_slice[p * r_cols + j] };
                    acc += av * bv;
                }
                o_slice[i * n + j] = acc;
            }
        }
        for d in (0..batch_shape.len()).rev() {
            coords[d] += 1;
            if coords[d] < batch_shape[d] {
                break;
            }
            coords[d] = 0;
        }
    }
    finish_maybe_quantized(out, out_shape, out_desc)
}

// ---------------------------------------------------------------------------
// CONV_2D, DEPTHWISE_CONV_2D, AVERAGE_POOL_2D, MAX_POOL_2D (all NHWC)
// ---------------------------------------------------------------------------

fn compute_padding_2d(
    in_size: usize,
    kernel: usize,
    stride: usize,
    dilation: usize,
    padding: Padding,
) -> Result<(usize, usize), MusicCoCaError> {
    if kernel == 0 || stride == 0 || dilation == 0 {
        return Err(MusicCoCaError::ShapeMismatch(
            "conv/pool kernel, stride, and dilation must be > 0".into(),
        ));
    }
    let eff_k = (kernel - 1)
        .checked_mul(dilation)
        .and_then(|v| v.checked_add(1))
        .ok_or_else(|| MusicCoCaError::ShapeMismatch("effective kernel overflow".into()))?;
    if in_size == 0 {
        return Ok((0, 0));
    }
    match padding {
        Padding::Same => {
            let out = in_size.div_ceil(stride);
            let needed = (out - 1).saturating_mul(stride).saturating_add(eff_k);
            Ok((out, needed.saturating_sub(in_size) / 2))
        }
        Padding::Valid => {
            if in_size < eff_k {
                Ok((0, 0))
            } else {
                Ok(((in_size - eff_k) / stride + 1, 0))
            }
        }
    }
}

pub(super) fn eval_conv_2d(
    opts: &BuiltinOptions,
    inputs: &[Option<&TensorValue>],
    out_desc: &TensorDesc,
) -> Result<TensorValue, MusicCoCaError> {
    let (padding, stride_w, stride_h, act, dil_w, dil_h) = match *opts {
        BuiltinOptions::Conv2D {
            padding,
            stride_w,
            stride_h,
            fused_activation,
            dilation_w_factor,
            dilation_h_factor,
        } => (padding, stride_w, stride_h, fused_activation, dilation_w_factor, dilation_h_factor),
        _ => return Err(MusicCoCaError::EvalError("CONV_2D missing options".into())),
    };
    if stride_w <= 0 || stride_h <= 0 || dil_w <= 0 || dil_h <= 0 {
        return Err(MusicCoCaError::ShapeMismatch("CONV_2D non-positive stride/dilation".into()));
    }
    let input = req_input(inputs, 0, "CONV_2D")?;
    let filter = req_input(inputs, 1, "CONV_2D")?;
    if input.shape.len() != 4 || filter.shape.len() != 4 {
        return Err(MusicCoCaError::ShapeMismatch(format!(
            "CONV_2D expects rank-4 NHWC input and [O,KH,KW,I/g] filter, got {:?} and {:?}",
            input.shape, filter.shape
        )));
    }
    let (n, in_h, in_w, in_c) = (input.shape[0], input.shape[1], input.shape[2], input.shape[3]);
    let (out_c, kh, kw, filt_c) = (filter.shape[0], filter.shape[1], filter.shape[2], filter.shape[3]);
    if filt_c == 0 || in_c % filt_c != 0 {
        return Err(MusicCoCaError::ShapeMismatch(format!(
            "CONV_2D input channels {in_c} not divisible by filter channels {filt_c}"
        )));
    }
    let groups = in_c / filt_c;
    if groups == 0 || out_c % groups != 0 {
        return Err(MusicCoCaError::ShapeMismatch(format!(
            "CONV_2D output channels {out_c} not divisible by groups {groups}"
        )));
    }
    let out_c_per_group = out_c / groups;
    let (sw, sh, dw, dh) = (stride_w as usize, stride_h as usize, dil_w as usize, dil_h as usize);
    let (out_h, pad_top) = compute_padding_2d(in_h, kh, sh, dh, padding)?;
    let (out_w, pad_left) = compute_padding_2d(in_w, kw, sw, dw, padding)?;
    let out_shape = vec![n, out_h, out_w, out_c];
    let out_numel = checked_numel(&out_shape)?;
    if out_numel == 0 {
        return finish_maybe_quantized(Vec::new(), out_shape, out_desc);
    }
    check_host_bytes((out_numel as u64).saturating_mul(4), "CONV_2D")?;

    let x = dequant_to_f32(input, None)?;
    let w = dequant_to_f32(filter, Some(0))?;
    let bias = read_bias(inputs.get(2).and_then(|b| *b), out_c, "CONV_2D")?;

    let mut out = vec![0.0f32; out_numel];
    for batch in 0..n {
        for oy in 0..out_h {
            let iy_origin = (oy * sh) as isize - pad_top as isize;
            for ox in 0..out_w {
                let ix_origin = (ox * sw) as isize - pad_left as isize;
                let o_base = ((batch * out_h + oy) * out_w + ox) * out_c;
                for oc in 0..out_c {
                    let g = oc / out_c_per_group;
                    let ic_base = g * filt_c;
                    let mut acc = bias.as_ref().map_or(0.0, |bv| bv[oc]);
                    for ky in 0..kh {
                        let iy = iy_origin + (ky * dh) as isize;
                        if iy < 0 || iy >= in_h as isize {
                            continue;
                        }
                        for kx in 0..kw {
                            let ix = ix_origin + (kx * dw) as isize;
                            if ix < 0 || ix >= in_w as isize {
                                continue;
                            }
                            let x_off = ((batch * in_h + iy as usize) * in_w + ix as usize) * in_c + ic_base;
                            let w_off = ((oc * kh + ky) * kw + kx) * filt_c;
                            acc += dot(&x[x_off..x_off + filt_c], &w[w_off..w_off + filt_c]);
                        }
                    }
                    out[o_base + oc] = apply_activation(acc, act)?;
                }
            }
        }
    }
    finish_maybe_quantized(out, out_shape, out_desc)
}

pub(super) fn eval_depthwise_conv_2d(
    opts: &BuiltinOptions,
    inputs: &[Option<&TensorValue>],
    out_desc: &TensorDesc,
) -> Result<TensorValue, MusicCoCaError> {
    let (padding, stride_w, stride_h, depth_mult, act, dil_w, dil_h) = match *opts {
        BuiltinOptions::DepthwiseConv2D {
            padding,
            stride_w,
            stride_h,
            depth_multiplier,
            fused_activation,
            dilation_w_factor,
            dilation_h_factor,
        } => (padding, stride_w, stride_h, depth_multiplier, fused_activation, dilation_w_factor, dilation_h_factor),
        _ => return Err(MusicCoCaError::EvalError("DEPTHWISE_CONV_2D missing options".into())),
    };
    if stride_w <= 0 || stride_h <= 0 || dil_w <= 0 || dil_h <= 0 || depth_mult <= 0 {
        return Err(MusicCoCaError::ShapeMismatch(
            "DEPTHWISE_CONV_2D non-positive stride/dilation/depth_multiplier".into(),
        ));
    }
    let input = req_input(inputs, 0, "DEPTHWISE_CONV_2D")?;
    let filter = req_input(inputs, 1, "DEPTHWISE_CONV_2D")?;
    if input.shape.len() != 4 || filter.shape.len() != 4 || filter.shape[0] != 1 {
        return Err(MusicCoCaError::ShapeMismatch(format!(
            "DEPTHWISE_CONV_2D expects NHWC input and [1,KH,KW,C*m] filter, got {:?} and {:?}",
            input.shape, filter.shape
        )));
    }
    let (n, in_h, in_w, in_c) = (input.shape[0], input.shape[1], input.shape[2], input.shape[3]);
    let (kh, kw, out_c) = (filter.shape[1], filter.shape[2], filter.shape[3]);
    let dm = depth_mult as usize;
    if in_c.checked_mul(dm) != Some(out_c) {
        return Err(MusicCoCaError::ShapeMismatch(format!(
            "DEPTHWISE_CONV_2D filter channels {out_c} != in_c ({in_c}) * depth_multiplier ({dm})"
        )));
    }
    let (sw, sh, dw, dh) = (stride_w as usize, stride_h as usize, dil_w as usize, dil_h as usize);
    let (out_h, pad_top) = compute_padding_2d(in_h, kh, sh, dh, padding)?;
    let (out_w, pad_left) = compute_padding_2d(in_w, kw, sw, dw, padding)?;
    let out_shape = vec![n, out_h, out_w, out_c];
    let out_numel = checked_numel(&out_shape)?;
    if out_numel == 0 {
        return finish_maybe_quantized(Vec::new(), out_shape, out_desc);
    }
    check_host_bytes((out_numel as u64).saturating_mul(4), "DEPTHWISE_CONV_2D")?;

    let x = dequant_to_f32(input, None)?;
    // Depthwise filter per-channel quantization strictly uses axis 3.
    let w = dequant_to_f32(filter, Some(3))?;
    let bias = read_bias(inputs.get(2).and_then(|b| *b), out_c, "DEPTHWISE_CONV_2D")?;

    let mut out = vec![0.0f32; out_numel];
    for batch in 0..n {
        for oy in 0..out_h {
            let iy_origin = (oy * sh) as isize - pad_top as isize;
            for ox in 0..out_w {
                let ix_origin = (ox * sw) as isize - pad_left as isize;
                let o_base = ((batch * out_h + oy) * out_w + ox) * out_c;
                for ic in 0..in_c {
                    for m in 0..dm {
                        let oc = ic * dm + m;
                        let mut acc = bias.as_ref().map_or(0.0, |bv| bv[oc]);
                        for ky in 0..kh {
                            let iy = iy_origin + (ky * dh) as isize;
                            if iy < 0 || iy >= in_h as isize {
                                continue;
                            }
                            for kx in 0..kw {
                                let ix = ix_origin + (kx * dw) as isize;
                                if ix < 0 || ix >= in_w as isize {
                                    continue;
                                }
                                let xv = x[((batch * in_h + iy as usize) * in_w + ix as usize) * in_c + ic];
                                let wv = w[(ky * kw + kx) * out_c + oc];
                                acc += xv * wv;
                            }
                        }
                        out[o_base + oc] = apply_activation(acc, act)?;
                    }
                }
            }
        }
    }
    finish_maybe_quantized(out, out_shape, out_desc)
}

pub(super) fn eval_pool_2d(
    opts: &BuiltinOptions,
    inputs: &[Option<&TensorValue>],
    is_max: bool,
    out_desc: &TensorDesc,
) -> Result<TensorValue, MusicCoCaError> {
    let op_name = if is_max { "MAX_POOL_2D" } else { "AVERAGE_POOL_2D" };
    let (padding, stride_w, stride_h, fw, fh, act) = match *opts {
        BuiltinOptions::Pool2D {
            padding,
            stride_w,
            stride_h,
            filter_width,
            filter_height,
            fused_activation,
        } => (padding, stride_w, stride_h, filter_width, filter_height, fused_activation),
        _ => return Err(MusicCoCaError::EvalError(format!("{op_name} missing options"))),
    };
    if stride_w <= 0 || stride_h <= 0 || fw <= 0 || fh <= 0 {
        return Err(MusicCoCaError::ShapeMismatch(format!("{op_name}: non-positive filter/stride")));
    }
    let input = req_input(inputs, 0, op_name)?;
    if input.shape.len() != 4 {
        return Err(MusicCoCaError::ShapeMismatch(format!("{op_name} expects rank-4 NHWC")));
    }
    let (n, in_h, in_w, c) = (input.shape[0], input.shape[1], input.shape[2], input.shape[3]);
    let (sw, sh, kw, kh) = (stride_w as usize, stride_h as usize, fw as usize, fh as usize);
    let (out_h, pad_top) = compute_padding_2d(in_h, kh, sh, 1, padding)?;
    let (out_w, pad_left) = compute_padding_2d(in_w, kw, sw, 1, padding)?;
    let out_shape = vec![n, out_h, out_w, c];
    let out_numel = checked_numel(&out_shape)?;
    if out_numel == 0 {
        return finish_maybe_quantized(Vec::new(), out_shape, out_desc);
    }
    check_host_bytes((out_numel as u64).saturating_mul(4), op_name)?;

    let x = dequant_to_f32(input, None)?;
    let mut out = vec![0.0f32; out_numel];
    for batch in 0..n {
        for oy in 0..out_h {
            // Clip window directly to in-bounds input rows/cols (O(valid cells), immune to huge filter_h/w DoS).
            let iy0 = (oy as i64) * (sh as i64) - (pad_top as i64);
            let iy_lo = iy0.max(0).min(in_h as i64) as usize;
            let iy_hi = (iy0 + kh as i64).clamp(0, in_h as i64) as usize;
            for ox in 0..out_w {
                let ix0 = (ox as i64) * (sw as i64) - (pad_left as i64);
                let ix_lo = ix0.max(0).min(in_w as i64) as usize;
                let ix_hi = (ix0 + kw as i64).clamp(0, in_w as i64) as usize;
                let o_base = ((batch * out_h + oy) * out_w + ox) * c;
                let count = iy_hi.saturating_sub(iy_lo) * ix_hi.saturating_sub(ix_lo);
                for ch in 0..c {
                    let mut acc = if is_max { f32::NEG_INFINITY } else { 0.0 };
                    for iy in iy_lo..iy_hi {
                        for ix in ix_lo..ix_hi {
                            let v = x[((batch * in_h + iy) * in_w + ix) * c + ch];
                            if is_max {
                                acc = acc.max(v);
                            } else {
                                acc += v;
                            }
                        }
                    }
                    let val = if count == 0 {
                        0.0
                    } else if is_max {
                        acc
                    } else {
                        acc / count as f32
                    };
                    out[o_base + ch] = apply_activation(val, act)?;
                }
            }
        }
    }
    finish_maybe_quantized(out, out_shape, out_desc)
}

// ---------------------------------------------------------------------------
// SOFTMAX & L2_NORMALIZATION
// ---------------------------------------------------------------------------

pub(super) fn eval_softmax(
    opts: &BuiltinOptions,
    inputs: &[Option<&TensorValue>],
    out_desc: &TensorDesc,
) -> Result<TensorValue, MusicCoCaError> {
    let beta = match *opts {
        BuiltinOptions::Softmax { beta } => beta,
        BuiltinOptions::None => 1.0,
        _ => return Err(MusicCoCaError::EvalError("SOFTMAX unexpected options".into())),
    };
    if !beta.is_finite() {
        return Err(MusicCoCaError::NumericError("SOFTMAX beta is non-finite".into()));
    }
    let x = req_input(inputs, 0, "SOFTMAX")?;
    let cols = *x
        .shape
        .last()
        .ok_or_else(|| MusicCoCaError::ShapeMismatch("SOFTMAX requires rank >= 1".into()))?;
    let xf = dequant_to_f32(x, None)?;
    if cols == 0 {
        return finish_maybe_quantized(Vec::new(), x.shape.clone(), out_desc);
    }
    check_host_bytes((xf.len() as u64).saturating_mul(4), "SOFTMAX")?;
    let mut out = vec![0.0f32; xf.len()];
    let beta_f64 = f64::from(beta);
    for (src, dst) in xf.chunks_exact(cols).zip(out.chunks_exact_mut(cols)) {
        if beta == 0.0 {
            if src.iter().any(|v| !v.is_finite()) {
                return Err(MusicCoCaError::NumericError("SOFTMAX saw non-finite input".into()));
            }
            dst.fill(1.0 / cols as f32);
            continue;
        }
        // Shift by max of (v * beta) in f64 so negative beta never overflows exp().
        let max_scaled = src
            .iter()
            .map(|&v| f64::from(v) * beta_f64)
            .fold(f64::NEG_INFINITY, f64::max);
        let mut sum = 0.0f64;
        for (o, &v) in dst.iter_mut().zip(src) {
            let e = (f64::from(v) * beta_f64 - max_scaled).exp();
            *o = e as f32;
            sum += e;
        }
        if sum == 0.0 || !sum.is_finite() {
            return Err(MusicCoCaError::NumericError("SOFTMAX denominator underflow/overflow".into()));
        }
        let inv = (1.0 / sum) as f32;
        for o in dst.iter_mut() {
            *o *= inv;
        }
    }
    finish_maybe_quantized(out, x.shape.clone(), out_desc)
}

pub(super) fn eval_l2_normalization(
    opts: &BuiltinOptions,
    inputs: &[Option<&TensorValue>],
    out_desc: &TensorDesc,
) -> Result<TensorValue, MusicCoCaError> {
    let act = match *opts {
        BuiltinOptions::L2Norm { fused_activation } => fused_activation,
        BuiltinOptions::None => ActivationFunction::None,
        _ => return Err(MusicCoCaError::EvalError("L2_NORMALIZATION unexpected options".into())),
    };
    let x = req_input(inputs, 0, "L2_NORMALIZATION")?;
    let cols = *x
        .shape
        .last()
        .ok_or_else(|| MusicCoCaError::ShapeMismatch("L2_NORMALIZATION requires rank >= 1".into()))?;
    let xf = dequant_to_f32(x, None)?;
    if cols == 0 {
        return finish_maybe_quantized(Vec::new(), x.shape.clone(), out_desc);
    }
    check_host_bytes((xf.len() as u64).saturating_mul(4), "L2_NORMALIZATION")?;
    let mut out = vec![0.0f32; xf.len()];
    for (src, dst) in xf.chunks_exact(cols).zip(out.chunks_exact_mut(cols)) {
        // Scaled f64 norm avoids overflow for large finite vectors (e.g. 1e20) and underflow for tiny vectors.
        let max_abs = src.iter().fold(0.0f64, |m, &v| m.max(f64::from(v).abs()));
        if max_abs == 0.0 {
            for o in dst.iter_mut() {
                *o = apply_activation(0.0, act)?;
            }
        } else {
            let scaled_sq: f64 = src.iter().map(|&v| (f64::from(v) / max_abs).powi(2)).sum();
            let norm = max_abs * scaled_sq.sqrt();
            for (o, &v) in dst.iter_mut().zip(src) {
                *o = apply_activation((f64::from(v) / norm) as f32, act)?;
            }
        }
    }
    finish_maybe_quantized(out, x.shape.clone(), out_desc)
}
