#![forbid(unsafe_code)]

//! Elementwise, reduction, comparison, cast, and shape/indexing TFLite kernels.

use super::{
    apply_activation, broadcast_shape, broadcast_strides, check_host_bytes, checked_numel,
    normalize_axis, req_input, strides_for, TensorData, TensorValue,
};
use crate::mrt3::musiccoca::flatbuf::{
    ActivationFunction, BuiltinOperator, BuiltinOptions, TensorType,
};
use crate::mrt3::musiccoca::MusicCoCaError;
use crate::mrt3::ops::gelu_approx;

// ---------------------------------------------------------------------------
// Elementwise Binary & Comparisons & Select
// ---------------------------------------------------------------------------

fn binary_activation(opts: &BuiltinOptions) -> ActivationFunction {
    match *opts {
        BuiltinOptions::Add { fused_activation }
        | BuiltinOptions::Sub { fused_activation }
        | BuiltinOptions::Mul { fused_activation }
        | BuiltinOptions::Div { fused_activation } => fused_activation,
        _ => ActivationFunction::None,
    }
}

pub(super) fn eval_binary(
    code: BuiltinOperator,
    opts: &BuiltinOptions,
    inputs: &[Option<&TensorValue>],
) -> Result<TensorValue, MusicCoCaError> {
    let a = req_input(inputs, 0, code.name())?;
    let b = req_input(inputs, 1, code.name())?;
    let out_shape = broadcast_shape(&a.shape, &b.shape)?;
    let numel = checked_numel(&out_shape)?;
    let sa = broadcast_strides(&a.shape, &out_shape);
    let sb = broadcast_strides(&b.shape, &out_shape);
    let act = binary_activation(opts);

    match (&a.data, &b.data) {
        (TensorData::F32(va), TensorData::F32(vb)) => {
            check_host_bytes((numel as u64).saturating_mul(4), code.name())?;
            let mut out = Vec::with_capacity(numel);
            for_each_broadcast_pair(&out_shape, &sa, &sb, |ia, ib| {
                let (x, y) = (va[ia], vb[ib]);
                let r = match code {
                    BuiltinOperator::Add => x + y,
                    BuiltinOperator::Sub => x - y,
                    BuiltinOperator::Mul => x * y,
                    BuiltinOperator::Div => x / y,
                    BuiltinOperator::SquaredDifference => (x - y) * (x - y),
                    BuiltinOperator::Pow => x.powf(y),
                    BuiltinOperator::Maximum => x.max(y),
                    BuiltinOperator::Minimum => x.min(y),
                    _ => unreachable!(),
                };
                out.push(apply_activation(r, act)?);
                Ok(())
            })?;
            TensorValue::from_f32(out_shape, out)
        }
        (TensorData::I32(va), TensorData::I32(vb)) => {
            if act != ActivationFunction::None {
                return Err(MusicCoCaError::EvalError(format!(
                    "{}: fused activation unsupported on I32",
                    code.name()
                )));
            }
            check_host_bytes((numel as u64).saturating_mul(4), code.name())?;
            let mut out = Vec::with_capacity(numel);
            for_each_broadcast_pair(&out_shape, &sa, &sb, |ia, ib| {
                let (x, y) = (va[ia], vb[ib]);
                let r = match code {
                    BuiltinOperator::Add => x.wrapping_add(y),
                    BuiltinOperator::Sub => x.wrapping_sub(y),
                    BuiltinOperator::Mul => x.wrapping_mul(y),
                    BuiltinOperator::Div => {
                        if y == 0 {
                            return Err(MusicCoCaError::NumericError("I32 division by zero".into()));
                        }
                        x.wrapping_div(y)
                    }
                    BuiltinOperator::SquaredDifference => {
                        let d = x.wrapping_sub(y);
                        d.wrapping_mul(d)
                    }
                    BuiltinOperator::Pow => {
                        if y < 0 {
                            return Err(MusicCoCaError::NumericError("I32 negative exponent".into()));
                        }
                        x.wrapping_pow(y as u32)
                    }
                    BuiltinOperator::Maximum => x.max(y),
                    BuiltinOperator::Minimum => x.min(y),
                    _ => unreachable!(),
                };
                out.push(r);
                Ok(())
            })?;
            TensorValue::from_i32(out_shape, out)
        }
        (TensorData::I64(va), TensorData::I64(vb)) => {
            if act != ActivationFunction::None {
                return Err(MusicCoCaError::EvalError(format!(
                    "{}: fused activation unsupported on I64",
                    code.name()
                )));
            }
            check_host_bytes((numel as u64).saturating_mul(8), code.name())?;
            let mut out = Vec::with_capacity(numel);
            for_each_broadcast_pair(&out_shape, &sa, &sb, |ia, ib| {
                let (x, y) = (va[ia], vb[ib]);
                let r = match code {
                    BuiltinOperator::Add => x.wrapping_add(y),
                    BuiltinOperator::Sub => x.wrapping_sub(y),
                    BuiltinOperator::Mul => x.wrapping_mul(y),
                    BuiltinOperator::Div => {
                        if y == 0 {
                            return Err(MusicCoCaError::NumericError("I64 division by zero".into()));
                        }
                        x.wrapping_div(y)
                    }
                    BuiltinOperator::SquaredDifference => {
                        let d = x.wrapping_sub(y);
                        d.wrapping_mul(d)
                    }
                    BuiltinOperator::Pow => {
                        let exp = u32::try_from(y).map_err(|_| {
                            MusicCoCaError::NumericError(format!("I64 exponent {y} out of u32 range"))
                        })?;
                        x.wrapping_pow(exp)
                    }
                    BuiltinOperator::Maximum => x.max(y),
                    BuiltinOperator::Minimum => x.min(y),
                    _ => unreachable!(),
                };
                out.push(r);
                Ok(())
            })?;
            TensorValue::from_i64(out_shape, out)
        }
        _ => Err(MusicCoCaError::EvalError(format!(
            "{}: mismatched or unsupported dtypes {:?} and {:?}",
            code.name(),
            a.dtype,
            b.dtype
        ))),
    }
}

pub(super) fn eval_compare(
    code: BuiltinOperator,
    inputs: &[Option<&TensorValue>],
) -> Result<TensorValue, MusicCoCaError> {
    let a = req_input(inputs, 0, code.name())?;
    let b = req_input(inputs, 1, code.name())?;
    let out_shape = broadcast_shape(&a.shape, &b.shape)?;
    let numel = checked_numel(&out_shape)?;
    check_host_bytes(numel as u64, code.name())?;
    let sa = broadcast_strides(&a.shape, &out_shape);
    let sb = broadcast_strides(&b.shape, &out_shape);
    let mut out = Vec::with_capacity(numel);

    macro_rules! cmp_loop {
        ($va:expr, $vb:expr) => {
            for_each_broadcast_pair(&out_shape, &sa, &sb, |ia, ib| {
                let (x, y) = ($va[ia], $vb[ib]);
                out.push(match code {
                    BuiltinOperator::Equal => x == y,
                    BuiltinOperator::NotEqual => x != y,
                    BuiltinOperator::Greater => x > y,
                    BuiltinOperator::GreaterEqual => x >= y,
                    BuiltinOperator::Less => x < y,
                    BuiltinOperator::LessEqual => x <= y,
                    _ => unreachable!(),
                });
                Ok(())
            })?
        };
    }

    match (&a.data, &b.data) {
        (TensorData::F32(va), TensorData::F32(vb)) => cmp_loop!(va, vb),
        (TensorData::I32(va), TensorData::I32(vb)) => cmp_loop!(va, vb),
        (TensorData::I64(va), TensorData::I64(vb)) => cmp_loop!(va, vb),
        (TensorData::Bool(va), TensorData::Bool(vb)) => cmp_loop!(va, vb),
        _ => {
            return Err(MusicCoCaError::EvalError(format!(
                "{}: unsupported comparison dtypes {:?} and {:?}",
                code.name(),
                a.dtype,
                b.dtype
            )));
        }
    }
    Ok(TensorValue {
        dtype: TensorType::Bool,
        shape: out_shape,
        data: TensorData::Bool(out),
        quantization: None,
    })
}

pub(super) fn eval_select(
    code: BuiltinOperator,
    inputs: &[Option<&TensorValue>],
) -> Result<TensorValue, MusicCoCaError> {
    let cond = req_input(inputs, 0, code.name())?;
    let x = req_input(inputs, 1, code.name())?;
    let y = req_input(inputs, 2, code.name())?;
    let TensorData::Bool(cb) = &cond.data else {
        return Err(MusicCoCaError::EvalError("SELECT condition must be Bool".into()));
    };

    let (out_shape, sc, sx, sy) = if code == BuiltinOperator::Select {
        if x.shape != y.shape {
            return Err(MusicCoCaError::ShapeMismatch(format!(
                "SELECT requires matching x/y shapes, got {:?} and {:?}",
                x.shape, y.shape
            )));
        }
        let os = x.shape.clone();
        let sc = if cond.shape == os {
            strides_for(&os)
        } else if cond.shape.is_empty() {
            vec![0; os.len()]
        } else if cond.shape.len() == 1 && !os.is_empty() && cond.shape[0] == os[0] {
            let mut s = vec![0; os.len()];
            s[0] = 1;
            s
        } else {
            return Err(MusicCoCaError::ShapeMismatch(format!(
                "SELECT incompatible cond {:?} for {:?}",
                cond.shape, os
            )));
        };
        let sx = strides_for(&os);
        let sy = sx.clone();
        (os, sc, sx, sy)
    } else {
        let xy = broadcast_shape(&x.shape, &y.shape)?;
        let os = broadcast_shape(&cond.shape, &xy)?;
        (
            os.clone(),
            broadcast_strides(&cond.shape, &os),
            broadcast_strides(&x.shape, &os),
            broadcast_strides(&y.shape, &os),
        )
    };
    let numel = checked_numel(&out_shape)?;
    check_host_bytes((numel as u64).saturating_mul(x.data.elem_bytes() as u64), code.name())?;
    let mut coords = vec![0usize; out_shape.len()];

    macro_rules! sel_data {
        ($vx:expr, $vy:expr, $variant:ident) => {{
            let mut out = Vec::with_capacity(numel);
            for _ in 0..numel {
                let (mut ic, mut ix, mut iy) = (0, 0, 0);
                for d in 0..out_shape.len() {
                    ic += coords[d] * sc[d];
                    ix += coords[d] * sx[d];
                    iy += coords[d] * sy[d];
                }
                out.push(if cb[ic] { $vx[ix] } else { $vy[iy] });
                inc_coords(&mut coords, &out_shape);
            }
            TensorData::$variant(out)
        }};
    }

    let data = match (&x.data, &y.data) {
        (TensorData::F32(vx), TensorData::F32(vy)) => sel_data!(vx, vy, F32),
        (TensorData::I32(vx), TensorData::I32(vy)) => sel_data!(vx, vy, I32),
        (TensorData::I64(vx), TensorData::I64(vy)) => sel_data!(vx, vy, I64),
        (TensorData::Bool(vx), TensorData::Bool(vy)) => sel_data!(vx, vy, Bool),
        _ => {
            return Err(MusicCoCaError::EvalError(format!(
                "{}: unsupported dtypes {:?} / {:?}",
                code.name(),
                x.dtype,
                y.dtype
            )));
        }
    };
    Ok(TensorValue {
        dtype: x.dtype,
        shape: out_shape,
        data,
        quantization: None,
    })
}

// ---------------------------------------------------------------------------
// Elementwise Unary
// ---------------------------------------------------------------------------

/// High-precision pure-Rust `erf(x)` (Abramowitz & Stegun 7.1.26, max error < 1.5e-7).
fn erf_f32(x: f32) -> f32 {
    let sign = if x < 0.0 { -1.0 } else { 1.0 };
    let a = f64::from(x.abs());
    let t = 1.0 / (1.0 + 0.327_591_1 * a);
    let poly = t
        * (0.254_829_592
            + t * (-0.284_496_736
                + t * (1.421_413_741 + t * (-1.453_152_027 + t * 1.061_405_429))));
    (sign * (1.0 - poly * (-a * a).exp())) as f32
}

pub(super) fn eval_unary(
    code: BuiltinOperator,
    opts: &BuiltinOptions,
    inputs: &[Option<&TensorValue>],
) -> Result<TensorValue, MusicCoCaError> {
    let x = req_input(inputs, 0, code.name())?;
    let gelu_is_approx = matches!(opts, BuiltinOptions::Gelu { approximate: true });
    match &x.data {
        TensorData::F32(v) => {
            let mut out = Vec::with_capacity(v.len());
            for &z in v {
                let r = match code {
                    BuiltinOperator::Relu => z.max(0.0),
                    BuiltinOperator::ReluN1To1 => z.clamp(-1.0, 1.0),
                    BuiltinOperator::Relu6 => z.clamp(0.0, 6.0),
                    BuiltinOperator::Tanh => z.tanh(),
                    BuiltinOperator::Logistic => 1.0 / (1.0 + (-z).exp()),
                    BuiltinOperator::Gelu => {
                        if gelu_is_approx {
                            gelu_approx(z)
                        } else {
                            0.5 * z * (1.0 + erf_f32(z * std::f32::consts::FRAC_1_SQRT_2))
                        }
                    }
                    BuiltinOperator::Exp => z.exp(),
                    BuiltinOperator::Log => z.ln(),
                    BuiltinOperator::Sqrt => z.sqrt(),
                    BuiltinOperator::Rsqrt => 1.0 / z.sqrt(),
                    BuiltinOperator::Neg => -z,
                    BuiltinOperator::Abs => z.abs(),
                    _ => unreachable!(),
                };
                out.push(r);
            }
            TensorValue::from_f32(x.shape.clone(), out)
        }
        TensorData::I32(v) if matches!(code, BuiltinOperator::Neg | BuiltinOperator::Abs) => {
            let out = v
                .iter()
                .map(|&z| if code == BuiltinOperator::Neg { z.wrapping_neg() } else { z.wrapping_abs() })
                .collect();
            TensorValue::from_i32(x.shape.clone(), out)
        }
        TensorData::I64(v) if matches!(code, BuiltinOperator::Neg | BuiltinOperator::Abs) => {
            let out = v
                .iter()
                .map(|&z| if code == BuiltinOperator::Neg { z.wrapping_neg() } else { z.wrapping_abs() })
                .collect();
            TensorValue::from_i64(x.shape.clone(), out)
        }
        _ => Err(MusicCoCaError::EvalError(format!(
            "{}: unsupported dtype {:?}",
            code.name(),
            x.dtype
        ))),
    }
}

// ---------------------------------------------------------------------------
// Reductions: MEAN, SUM, REDUCE_MAX, REDUCE_MIN
// ---------------------------------------------------------------------------

pub(super) fn eval_reduce(
    code: BuiltinOperator,
    opts: &BuiltinOptions,
    inputs: &[Option<&TensorValue>],
) -> Result<TensorValue, MusicCoCaError> {
    let keep_dims = matches!(opts, BuiltinOptions::Reducer { keep_dims: true });
    let x = req_input(inputs, 0, code.name())?;
    let axes_t = req_input(inputs, 1, code.name())?;
    let rank = x.shape.len();
    let mut reduce_mask = vec![false; rank];
    for raw_a in axes_t.as_i64_vec()? {
        let a = i32::try_from(raw_a).map_err(|_| MusicCoCaError::ShapeMismatch("axis overflow".into()))?;
        reduce_mask[normalize_axis(a, rank)?] = true;
    }

    let mut out_shape = Vec::new();
    let mut reduced_count = 1usize;
    for d in 0..rank {
        if reduce_mask[d] {
            reduced_count = reduced_count.saturating_mul(x.shape[d]);
            if keep_dims {
                out_shape.push(1);
            }
        } else {
            out_shape.push(x.shape[d]);
        }
    }
    let out_numel = checked_numel(&out_shape)?;
    if out_numel == 0 {
        let data = match &x.data {
            TensorData::F32(_) => TensorData::F32(Vec::new()),
            TensorData::I32(_) if code != BuiltinOperator::Mean => TensorData::I32(Vec::new()),
            TensorData::I64(_) if code != BuiltinOperator::Mean => TensorData::I64(Vec::new()),
            _ => {
                return Err(MusicCoCaError::EvalError(format!(
                    "{}: unsupported dtype {:?}",
                    code.name(),
                    x.dtype
                )));
            }
        };
        return Ok(TensorValue { dtype: x.dtype, shape: out_shape, data, quantization: None });
    }
    check_host_bytes((out_numel as u64).saturating_mul(x.data.elem_bytes() as u64), code.name())?;
    if reduced_count == 0
        && matches!(code, BuiltinOperator::Mean | BuiltinOperator::ReduceMax | BuiltinOperator::ReduceMin)
    {
        return Err(MusicCoCaError::EvalError(format!("{}: reduction over zero elements", code.name())));
    }

    // Map each input coordinate to its output flat index.
    let out_strides = {
        let s = strides_for(&out_shape);
        let mut full = vec![0usize; rank];
        let mut oi = 0;
        for d in 0..rank {
            if reduce_mask[d] {
                if keep_dims {
                    oi += 1;
                }
            } else {
                full[d] = s[oi];
                oi += 1;
            }
        }
        full
    };

    match &x.data {
        TensorData::F32(v) => {
            let init = match code {
                BuiltinOperator::Mean | BuiltinOperator::Sum => 0.0f32,
                BuiltinOperator::ReduceMax => f32::NEG_INFINITY,
                BuiltinOperator::ReduceMin => f32::INFINITY,
                _ => unreachable!(),
            };
            let mut out = vec![init; out_numel];
            let mut coords = vec![0usize; rank];
            for &val in v {
                let mut oidx = 0;
                for d in 0..rank {
                    oidx += coords[d] * out_strides[d];
                }
                match code {
                    BuiltinOperator::Mean | BuiltinOperator::Sum => out[oidx] += val,
                    BuiltinOperator::ReduceMax => out[oidx] = out[oidx].max(val),
                    BuiltinOperator::ReduceMin => out[oidx] = out[oidx].min(val),
                    _ => unreachable!(),
                }
                inc_coords(&mut coords, &x.shape);
            }
            if code == BuiltinOperator::Mean {
                let inv = 1.0 / reduced_count as f32;
                for o in &mut out {
                    *o *= inv;
                }
            }
            TensorValue::from_f32(out_shape, out)
        }
        TensorData::I32(v) if code != BuiltinOperator::Mean => {
            let init = match code {
                BuiltinOperator::Sum => 0i32,
                BuiltinOperator::ReduceMax => i32::MIN,
                BuiltinOperator::ReduceMin => i32::MAX,
                _ => unreachable!(),
            };
            let mut out = vec![init; out_numel];
            let mut coords = vec![0usize; rank];
            for &val in v {
                let mut oidx = 0;
                for d in 0..rank {
                    oidx += coords[d] * out_strides[d];
                }
                match code {
                    BuiltinOperator::Sum => out[oidx] = out[oidx].wrapping_add(val),
                    BuiltinOperator::ReduceMax => out[oidx] = out[oidx].max(val),
                    BuiltinOperator::ReduceMin => out[oidx] = out[oidx].min(val),
                    _ => unreachable!(),
                }
                inc_coords(&mut coords, &x.shape);
            }
            TensorValue::from_i32(out_shape, out)
        }
        TensorData::I64(v) if code != BuiltinOperator::Mean => {
            let init = match code {
                BuiltinOperator::Sum => 0i64,
                BuiltinOperator::ReduceMax => i64::MIN,
                BuiltinOperator::ReduceMin => i64::MAX,
                _ => unreachable!(),
            };
            let mut out = vec![init; out_numel];
            let mut coords = vec![0usize; rank];
            for &val in v {
                let mut oidx = 0;
                for d in 0..rank {
                    oidx += coords[d] * out_strides[d];
                }
                match code {
                    BuiltinOperator::Sum => out[oidx] = out[oidx].wrapping_add(val),
                    BuiltinOperator::ReduceMax => out[oidx] = out[oidx].max(val),
                    BuiltinOperator::ReduceMin => out[oidx] = out[oidx].min(val),
                    _ => unreachable!(),
                }
                inc_coords(&mut coords, &x.shape);
            }
            TensorValue::from_i64(out_shape, out)
        }
        _ => Err(MusicCoCaError::EvalError(format!(
            "{}: unsupported dtype {:?}",
            code.name(),
            x.dtype
        ))),
    }
}

// ---------------------------------------------------------------------------
// Internal iteration helpers
// ---------------------------------------------------------------------------

pub(super) fn inc_coords(coords: &mut [usize], shape: &[usize]) {
    for d in (0..shape.len()).rev() {
        coords[d] += 1;
        if coords[d] < shape[d] {
            break;
        }
        coords[d] = 0;
    }
}

fn for_each_broadcast_pair(
    out_shape: &[usize],
    sa: &[usize],
    sb: &[usize],
    mut f: impl FnMut(usize, usize) -> Result<(), MusicCoCaError>,
) -> Result<(), MusicCoCaError> {
    let numel = checked_numel(out_shape)?;
    let mut coords = vec![0usize; out_shape.len()];
    for _ in 0..numel {
        let (mut ia, mut ib) = (0usize, 0usize);
        for d in 0..out_shape.len() {
            ia += coords[d] * sa[d];
            ib += coords[d] * sb[d];
        }
        f(ia, ib)?;
        inc_coords(&mut coords, out_shape);
    }
    Ok(())
}

