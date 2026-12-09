#![forbid(unsafe_code)]

//! Padding, cast, squeeze/expand, fill/range/tile/broadcast, and shape TFLite kernels.

use super::ops::inc_coords;
use super::shape::{gather_by_flat_indices, preserve_per_tensor_quant};
use super::{
    broadcast_shape, broadcast_strides, check_host_bytes, checked_numel, normalize_axis, req_input,
    strides_for, TensorData, TensorValue, MAX_EVAL_ELEMENTS,
};
use crate::f16_word_to_f32;
use crate::mrt3::musiccoca::flatbuf::{BuiltinOperator, BuiltinOptions, TensorDesc, TensorType};
use crate::mrt3::musiccoca::MusicCoCaError;
use makepad_ai_loader::quant::bf16_to_f32;

pub(super) fn eval_expand_dims(inputs: &[Option<&TensorValue>]) -> Result<TensorValue, MusicCoCaError> {
    let x = req_input(inputs, 0, "EXPAND_DIMS")?;
    let ax_v = req_input(inputs, 1, "EXPAND_DIMS")?.as_i64_vec()?;
    if ax_v.len() != 1 {
        return Err(MusicCoCaError::ShapeMismatch("EXPAND_DIMS axis must be scalar".into()));
    }
    let ax_i32 = i32::try_from(ax_v[0])
        .map_err(|_| MusicCoCaError::ShapeMismatch("EXPAND_DIMS axis overflows i32".into()))?;
    let axis = normalize_axis(ax_i32, x.shape.len() + 1)?;
    let mut out_shape = x.shape.clone();
    out_shape.insert(axis, 1);
    checked_numel(&out_shape)?;
    Ok(TensorValue {
        dtype: x.dtype,
        shape: out_shape,
        data: x.data.clone(),
        quantization: preserve_per_tensor_quant(&x.quantization),
    })
}

pub(super) fn eval_squeeze(
    opts: &BuiltinOptions,
    inputs: &[Option<&TensorValue>],
) -> Result<TensorValue, MusicCoCaError> {
    let dims = match opts {
        BuiltinOptions::Squeeze { squeeze_dims } => squeeze_dims.as_slice(),
        BuiltinOptions::None => &[],
        _ => return Err(MusicCoCaError::EvalError("SQUEEZE unexpected options".into())),
    };
    let x = req_input(inputs, 0, "SQUEEZE")?;
    let rank = x.shape.len();
    let mut drop_mask = vec![false; rank];
    if dims.is_empty() {
        for d in 0..rank {
            if x.shape[d] == 1 {
                drop_mask[d] = true;
            }
        }
    } else {
        for &raw in dims {
            let a = normalize_axis(raw, rank)?;
            if x.shape[a] != 1 {
                return Err(MusicCoCaError::ShapeMismatch(format!(
                    "SQUEEZE axis {a} has size {}, expected 1",
                    x.shape[a]
                )));
            }
            drop_mask[a] = true;
        }
    }
    let out_shape = x
        .shape
        .iter()
        .enumerate()
        .filter_map(|(i, &d)| (!drop_mask[i]).then_some(d))
        .collect();
    Ok(TensorValue {
        dtype: x.dtype,
        shape: out_shape,
        data: x.data.clone(),
        quantization: preserve_per_tensor_quant(&x.quantization),
    })
}

pub(super) fn eval_pad(
    code: BuiltinOperator,
    inputs: &[Option<&TensorValue>],
) -> Result<TensorValue, MusicCoCaError> {
    let x = req_input(inputs, 0, code.name())?;
    let pad_t = req_input(inputs, 1, code.name())?;
    let rank = x.shape.len();
    if pad_t.shape != [rank, 2] {
        return Err(MusicCoCaError::ShapeMismatch(format!(
            "{}: paddings shape {:?} != [{rank}, 2]",
            code.name(),
            pad_t.shape
        )));
    }
    let pads = pad_t.as_i64_vec()?;
    let mut before = Vec::with_capacity(rank);
    let mut out_shape = Vec::with_capacity(rank);
    for d in 0..rank {
        let pb = usize::try_from(pads[2 * d])
            .map_err(|_| MusicCoCaError::ShapeMismatch("PAD negative/overflowing padding".into()))?;
        let pa = usize::try_from(pads[2 * d + 1])
            .map_err(|_| MusicCoCaError::ShapeMismatch("PAD negative/overflowing padding".into()))?;
        let dim = x.shape[d]
            .checked_add(pb)
            .and_then(|v| v.checked_add(pa))
            .ok_or_else(|| MusicCoCaError::ShapeMismatch("PAD dim overflow".into()))?;
        before.push(pb);
        out_shape.push(dim);
    }
    let numel = checked_numel(&out_shape)?;
    check_host_bytes((numel as u64).saturating_mul(x.data.elem_bytes() as u64), code.name())?;
    let out_strides = strides_for(&out_shape);
    let mut coords = vec![0usize; rank];

    macro_rules! pad_ty {
        ($src:expr, $fill:expr, $variant:ident) => {{
            let mut out = vec![$fill; numel];
            if x.numel() > 0 {
                for &v in $src {
                    let mut oidx = 0;
                    for d in 0..rank {
                        oidx += (coords[d] + before[d]) * out_strides[d];
                    }
                    out[oidx] = v;
                    inc_coords(&mut coords, &x.shape);
                }
            }
            TensorData::$variant(out)
        }};
    }

    let const_opt = if code == BuiltinOperator::PadV2 {
        let c = req_input(inputs, 2, "PADV2")?;
        if c.numel() != 1 {
            return Err(MusicCoCaError::ShapeMismatch(format!(
                "PADV2 constant_values must have 1 element, got {}",
                c.numel()
            )));
        }
        Some(c)
    } else {
        None
    };

    let data = match &x.data {
        TensorData::F32(v) => {
            let fill = match const_opt {
                Some(c) => match &c.data {
                    TensorData::F32(fv) => fv[0],
                    _ => return Err(MusicCoCaError::ShapeMismatch("PADV2 fill dtype must match F32".into())),
                },
                None => 0.0,
            };
            pad_ty!(v, fill, F32)
        }
        TensorData::I32(v) => {
            let fill = match const_opt {
                Some(c) => match &c.data {
                    TensorData::I32(iv) => iv[0],
                    _ => return Err(MusicCoCaError::ShapeMismatch("PADV2 fill dtype must match I32".into())),
                },
                None => 0,
            };
            pad_ty!(v, fill, I32)
        }
        TensorData::I64(v) => {
            let fill = match const_opt {
                Some(c) => match &c.data {
                    TensorData::I64(iv) => iv[0],
                    _ => return Err(MusicCoCaError::ShapeMismatch("PADV2 fill dtype must match I64".into())),
                },
                None => 0,
            };
            pad_ty!(v, fill, I64)
        }
        _ => return Err(MusicCoCaError::EvalError(format!("{}: unsupported dtype {:?}", code.name(), x.dtype))),
    };
    Ok(TensorValue { dtype: data.dtype(), shape: out_shape, data, quantization: None })
}

fn round_f32_to_bf16(v: f32) -> f32 {
    let bits = v.to_bits();
    let word = (bits.wrapping_add(0x7fff + ((bits >> 16) & 1)) >> 16) as u16;
    bf16_to_f32(word)
}

fn round_f32_to_f16(v: f32) -> f32 {
    // IEEE-754 binary16 round-to-nearest-even via bit manipulation (no unsafe).
    let bits = v.to_bits();
    let sign = ((bits >> 16) & 0x8000) as u16;
    let exp = ((bits >> 23) & 0xFF) as i32;
    let frac = bits & 0x007F_FFFF;
    let word = if exp == 0xFF {
        sign | 0x7C00 | if frac != 0 { 0x0200 } else { 0 }
    } else if exp > 142 {
        sign | 0x7C00 // overflow -> inf
    } else if exp < 103 {
        sign // underflow -> signed zero
    } else if exp < 113 {
        let mant = frac | 0x0080_0000;
        let shift = (126 - exp) as u32;
        let half = 1u32 << (shift - 1);
        let rounded = mant + half - 1 + ((mant >> shift) & 1);
        sign | ((rounded >> shift) as u16)
    } else {
        let e16 = (exp - 112) as u32;
        let rounded = frac + 0x0FFF + ((frac >> 13) & 1);
        let (e_out, f_out) = if rounded >= 0x0080_0000 { (e16 + 1, 0) } else { (e16, rounded >> 13) };
        if e_out >= 31 {
            sign | 0x7C00
        } else {
            sign | ((e_out as u16) << 10) | (f_out as u16)
        }
    };
    f16_word_to_f32(word)
}

pub(super) fn eval_cast(
    opts: &BuiltinOptions,
    inputs: &[Option<&TensorValue>],
    out_desc: &TensorDesc,
) -> Result<TensorValue, MusicCoCaError> {
    let x = req_input(inputs, 0, "CAST")?;
    let (in_opt, out_opt) = match *opts {
        BuiltinOptions::Cast { in_data_type, out_data_type } => (in_data_type, out_data_type),
        BuiltinOptions::None => (None, None),
        _ => return Err(MusicCoCaError::EvalError("CAST unexpected options".into())),
    };
    if let Some(in_ty) = in_opt {
        let ok = x.dtype == in_ty
            || (matches!(in_ty, TensorType::Float16 | TensorType::BFloat16) && x.dtype == TensorType::Float32);
        if !ok {
            return Err(MusicCoCaError::ShapeMismatch(format!(
                "CAST input dtype {:?} != CastOptions.in_data_type {in_ty:?}",
                x.dtype
            )));
        }
    }
    let target = out_opt.unwrap_or(out_desc.dtype);
    let elem_b = target.byte_size().unwrap_or(4) as u64;
    check_host_bytes((x.numel() as u64).saturating_mul(elem_b), "CAST")?;

    let data = match target {
        TensorType::Float32 | TensorType::Float16 | TensorType::BFloat16 => {
            let mut v: Vec<f32> = match &x.data {
                TensorData::F32(s) => s.clone(),
                TensorData::I32(s) => s.iter().map(|&v| v as f32).collect(),
                TensorData::I64(s) => s.iter().map(|&v| v as f32).collect(),
                TensorData::I8(s) => s.iter().map(|&v| f32::from(v)).collect(),
                TensorData::U8(s) => s.iter().map(|&v| f32::from(v)).collect(),
                TensorData::Bool(s) => s.iter().map(|&b| if b { 1.0 } else { 0.0 }).collect(),
            };
            if target == TensorType::Float16 {
                v.iter_mut().for_each(|z| *z = round_f32_to_f16(*z));
            } else if target == TensorType::BFloat16 {
                v.iter_mut().for_each(|z| *z = round_f32_to_bf16(*z));
            }
            TensorData::F32(v)
        }
        TensorType::Int32 => TensorData::I32(match &x.data {
            TensorData::F32(s) => s.iter().map(|&v| v as i32).collect(),
            TensorData::I32(s) => s.clone(),
            TensorData::I64(s) => s.iter().map(|&v| v as i32).collect(),
            TensorData::I8(s) => s.iter().map(|&v| i32::from(v)).collect(),
            TensorData::U8(s) => s.iter().map(|&v| i32::from(v)).collect(),
            TensorData::Bool(s) => s.iter().map(|&b| i32::from(b)).collect(),
        }),
        TensorType::Int64 => TensorData::I64(match &x.data {
            TensorData::F32(s) => s.iter().map(|&v| v as i64).collect(),
            TensorData::I32(s) => s.iter().map(|&v| i64::from(v)).collect(),
            TensorData::I64(s) => s.clone(),
            TensorData::I8(s) => s.iter().map(|&v| i64::from(v)).collect(),
            TensorData::U8(s) => s.iter().map(|&v| i64::from(v)).collect(),
            TensorData::Bool(s) => s.iter().map(|&b| i64::from(b)).collect(),
        }),
        TensorType::Int8 => TensorData::I8(match &x.data {
            TensorData::F32(s) => s.iter().map(|&v| v as i8).collect(),
            TensorData::I32(s) => s.iter().map(|&v| v as i8).collect(),
            TensorData::I64(s) => s.iter().map(|&v| v as i8).collect(),
            TensorData::I8(s) => s.clone(),
            TensorData::U8(s) => s.iter().map(|&v| v as i8).collect(),
            TensorData::Bool(s) => s.iter().map(|&b| i8::from(b)).collect(),
        }),
        TensorType::UInt8 => TensorData::U8(match &x.data {
            TensorData::F32(s) => s.iter().map(|&v| v as u8).collect(),
            TensorData::I32(s) => s.iter().map(|&v| v as u8).collect(),
            TensorData::I64(s) => s.iter().map(|&v| v as u8).collect(),
            TensorData::I8(s) => s.iter().map(|&v| v as u8).collect(),
            TensorData::U8(s) => s.clone(),
            TensorData::Bool(s) => s.iter().map(|&b| u8::from(b)).collect(),
        }),
        TensorType::Bool => TensorData::Bool(match &x.data {
            TensorData::F32(s) => s.iter().map(|&v| v != 0.0).collect(),
            TensorData::I32(s) => s.iter().map(|&v| v != 0).collect(),
            TensorData::I64(s) => s.iter().map(|&v| v != 0).collect(),
            TensorData::I8(s) => s.iter().map(|&v| v != 0).collect(),
            TensorData::U8(s) => s.iter().map(|&v| v != 0).collect(),
            TensorData::Bool(s) => s.clone(),
        }),
        other => return Err(MusicCoCaError::EvalError(format!("CAST unsupported target dtype {other:?}"))),
    };
    Ok(TensorValue { dtype: data.dtype(), shape: x.shape.clone(), data, quantization: None })
}

pub(super) fn eval_shape(
    opts: &BuiltinOptions,
    inputs: &[Option<&TensorValue>],
    out_desc: &TensorDesc,
) -> Result<TensorValue, MusicCoCaError> {
    let x = req_input(inputs, 0, "SHAPE")?;
    let out_ty = match *opts {
        BuiltinOptions::Shape { out_type } => out_type.unwrap_or(out_desc.dtype),
        BuiltinOptions::None => out_desc.dtype,
        _ => return Err(MusicCoCaError::EvalError("SHAPE unexpected options".into())),
    };
    let shape = vec![x.shape.len()];
    match out_ty {
        TensorType::Int64 => TensorValue::from_i64(shape, x.shape.iter().map(|&d| d as i64).collect()),
        TensorType::Int32 => {
            let vals = x
                .shape
                .iter()
                .map(|&d| i32::try_from(d).map_err(|_| MusicCoCaError::ShapeMismatch("SHAPE dim overflows i32".into())))
                .collect::<Result<Vec<_>, _>>()?;
            TensorValue::from_i32(shape, vals)
        }
        other => Err(MusicCoCaError::EvalError(format!("SHAPE unsupported out_type {other:?}"))),
    }
}

pub(super) fn eval_fill(inputs: &[Option<&TensorValue>]) -> Result<TensorValue, MusicCoCaError> {
    let dims = req_input(inputs, 0, "FILL")?.as_i64_vec()?;
    let val = req_input(inputs, 1, "FILL")?;
    if val.numel() != 1 {
        return Err(MusicCoCaError::ShapeMismatch("FILL value must have 1 element".into()));
    }
    let out_shape = dims
        .iter()
        .map(|&d| usize::try_from(d).map_err(|_| MusicCoCaError::ShapeMismatch("FILL invalid dim".into())))
        .collect::<Result<Vec<_>, _>>()?;
    let numel = checked_numel(&out_shape)?;
    check_host_bytes((numel as u64).saturating_mul(val.data.elem_bytes() as u64), "FILL")?;
    let data = match &val.data {
        TensorData::F32(v) => TensorData::F32(vec![v[0]; numel]),
        TensorData::I32(v) => TensorData::I32(vec![v[0]; numel]),
        TensorData::I64(v) => TensorData::I64(vec![v[0]; numel]),
        TensorData::I8(v) => TensorData::I8(vec![v[0]; numel]),
        TensorData::U8(v) => TensorData::U8(vec![v[0]; numel]),
        TensorData::Bool(v) => TensorData::Bool(vec![v[0]; numel]),
    };
    Ok(TensorValue { dtype: data.dtype(), shape: out_shape, data, quantization: None })
}

pub(super) fn eval_range(inputs: &[Option<&TensorValue>]) -> Result<TensorValue, MusicCoCaError> {
    let s = req_input(inputs, 0, "RANGE")?;
    let l = req_input(inputs, 1, "RANGE")?;
    let d = req_input(inputs, 2, "RANGE")?;
    if s.numel() != 1 || l.numel() != 1 || d.numel() != 1 {
        return Err(MusicCoCaError::ShapeMismatch(format!(
            "RANGE requires three scalar operands (len 1), got ({}, {}, {})",
            s.numel(),
            l.numel(),
            d.numel()
        )));
    }
    match (&s.data, &l.data, &d.data) {
        (TensorData::I32(sv), TensorData::I32(lv), TensorData::I32(dv)) => {
            let (start, limit, delta) = (i128::from(sv[0]), i128::from(lv[0]), i128::from(dv[0]));
            let count = range_int_count(start, limit, delta)?;
            check_host_bytes((count as u64).saturating_mul(4), "RANGE")?;
            let out = (0..count).map(|i| (start + (i as i128) * delta) as i32).collect();
            TensorValue::from_i32(vec![count], out)
        }
        (TensorData::I64(sv), TensorData::I64(lv), TensorData::I64(dv)) => {
            let (start, limit, delta) = (i128::from(sv[0]), i128::from(lv[0]), i128::from(dv[0]));
            let count = range_int_count(start, limit, delta)?;
            check_host_bytes((count as u64).saturating_mul(8), "RANGE")?;
            let out = (0..count).map(|i| (start + (i as i128) * delta) as i64).collect();
            TensorValue::from_i64(vec![count], out)
        }
        (TensorData::F32(sv), TensorData::F32(lv), TensorData::F32(dv)) => {
            let (start, limit, delta) = (f64::from(sv[0]), f64::from(lv[0]), f64::from(dv[0]));
            if !start.is_finite() || !limit.is_finite() || !delta.is_finite() || delta == 0.0 {
                return Err(MusicCoCaError::ShapeMismatch("RANGE invalid float args".into()));
            }
            let count = if (delta > 0.0 && start >= limit) || (delta < 0.0 && start <= limit) {
                0usize
            } else {
                let raw = ((limit - start) / delta).ceil();
                if !raw.is_finite() || raw < 0.0 || raw > MAX_EVAL_ELEMENTS as f64 {
                    return Err(MusicCoCaError::ShapeMismatch("RANGE count exceeds element cap".into()));
                }
                raw as usize
            };
            check_host_bytes((count as u64).saturating_mul(4), "RANGE")?;
            let out = (0..count).map(|i| (start + (i as f64) * delta) as f32).collect();
            TensorValue::from_f32(vec![count], out)
        }
        _ => Err(MusicCoCaError::EvalError("RANGE unsupported or mismatched dtypes".into())),
    }
}

fn range_int_count(start: i128, limit: i128, delta: i128) -> Result<usize, MusicCoCaError> {
    if delta == 0 {
        return Err(MusicCoCaError::ShapeMismatch("RANGE delta cannot be 0".into()));
    }
    if (delta > 0 && start >= limit) || (delta < 0 && start <= limit) {
        return Ok(0);
    }
    let span = (limit - start).unsigned_abs();
    let step = delta.unsigned_abs();
    let count_u128 = span.div_ceil(step);
    if count_u128 > MAX_EVAL_ELEMENTS as u128 {
        return Err(MusicCoCaError::ShapeMismatch("RANGE exceeds element cap".into()));
    }
    Ok(count_u128 as usize)
}

pub(super) fn eval_tile(inputs: &[Option<&TensorValue>]) -> Result<TensorValue, MusicCoCaError> {
    let x = req_input(inputs, 0, "TILE")?;
    let mults = req_input(inputs, 1, "TILE")?.as_i64_vec()?;
    if mults.len() != x.shape.len() {
        return Err(MusicCoCaError::ShapeMismatch("TILE multiples rank mismatch".into()));
    }
    let mut out_shape = Vec::with_capacity(x.shape.len());
    for (d, &m) in mults.iter().enumerate() {
        let mu = usize::try_from(m).map_err(|_| MusicCoCaError::ShapeMismatch("TILE invalid multiple".into()))?;
        out_shape.push(x.shape[d].checked_mul(mu).ok_or_else(|| MusicCoCaError::ShapeMismatch("TILE dim overflow".into()))?);
    }
    let numel = checked_numel(&out_shape)?;
    let in_strides = strides_for(&x.shape);
    let mut coords = vec![0usize; out_shape.len()];
    let os_copy = out_shape.clone();
    gather_by_flat_indices(x, out_shape, numel, |_| {
        let mut src = 0;
        for d in 0..x.shape.len() {
            src += (coords[d] % x.shape[d]) * in_strides[d];
        }
        inc_coords(&mut coords, &os_copy);
        Ok(src)
    })
}

pub(super) fn eval_broadcast_to(inputs: &[Option<&TensorValue>]) -> Result<TensorValue, MusicCoCaError> {
    let x = req_input(inputs, 0, "BROADCAST_TO")?;
    let dims = req_input(inputs, 1, "BROADCAST_TO")?.as_i64_vec()?;
    let target = dims
        .iter()
        .map(|&d| usize::try_from(d).map_err(|_| MusicCoCaError::ShapeMismatch("BROADCAST_TO invalid dim".into())))
        .collect::<Result<Vec<_>, _>>()?;
    let out_shape = broadcast_shape(&x.shape, &target)?;
    if out_shape != target {
        return Err(MusicCoCaError::ShapeMismatch(format!(
            "BROADCAST_TO cannot broadcast {:?} to {target:?}",
            x.shape
        )));
    }
    let numel = checked_numel(&out_shape)?;
    let bstrides = broadcast_strides(&x.shape, &out_shape);
    let mut coords = vec![0usize; out_shape.len()];
    let os_copy = out_shape.clone();
    gather_by_flat_indices(x, out_shape, numel, |_| {
        let mut src = 0;
        for d in 0..os_copy.len() {
            src += coords[d] * bstrides[d];
        }
        inc_coords(&mut coords, &os_copy);
        Ok(src)
    })
}

pub(super) fn eval_zeros_like(inputs: &[Option<&TensorValue>]) -> Result<TensorValue, MusicCoCaError> {
    let x = req_input(inputs, 0, "ZEROS_LIKE")?;
    let n = x.numel();
    check_host_bytes((n as u64).saturating_mul(x.data.elem_bytes() as u64), "ZEROS_LIKE")?;
    let zp = x.quantization.as_ref().and_then(|q| (q.scale.len() == 1).then(|| q.zero_point.first().copied().unwrap_or(0)));
    let (data, quant) = match &x.data {
        TensorData::F32(_) => (TensorData::F32(vec![0.0; n]), None),
        TensorData::I32(_) => (TensorData::I32(vec![0; n]), None),
        TensorData::I64(_) => (TensorData::I64(vec![0; n]), None),
        TensorData::I8(_) => {
            let z = zp.unwrap_or(0).clamp(i64::from(i8::MIN), i64::from(i8::MAX)) as i8;
            (TensorData::I8(vec![z; n]), preserve_per_tensor_quant(&x.quantization))
        }
        TensorData::U8(_) => {
            let z = zp.unwrap_or(0).clamp(0, 255) as u8;
            (TensorData::U8(vec![z; n]), preserve_per_tensor_quant(&x.quantization))
        }
        TensorData::Bool(_) => (TensorData::Bool(vec![false; n]), None),
    };
    Ok(TensorValue { dtype: data.dtype(), shape: x.shape.clone(), data, quantization: quant })
}
