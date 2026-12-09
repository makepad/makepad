#![forbid(unsafe_code)]

//! Shape, indexing, slicing, concatenation, pack/unpack, and split TFLite kernels.

use super::ops::inc_coords;
use super::{
    apply_activation, check_host_bytes, checked_numel, normalize_axis, req_input, strides_for,
    TensorData, TensorValue,
};
use crate::mrt3::musiccoca::flatbuf::{
    ActivationFunction, BuiltinOptions, QuantizationParameters,
};
use crate::mrt3::musiccoca::MusicCoCaError;

/// Preserves per-tensor quantization across layout-changing ops, dropping per-channel
/// metadata whose axis/length would become stale after reshape/transpose/slice/gather.
pub(super) fn preserve_per_tensor_quant(
    q: &Option<QuantizationParameters>,
) -> Option<QuantizationParameters> {
    q.as_ref().filter(|qp| qp.scale.len() <= 1).cloned()
}

pub(super) fn eval_reshape(
    opts: &BuiltinOptions,
    inputs: &[Option<&TensorValue>],
) -> Result<TensorValue, MusicCoCaError> {
    let x = req_input(inputs, 0, "RESHAPE")?;
    let raw_dims: Vec<i64> = if let Some(Some(shape_t)) = inputs.get(1) {
        shape_t.as_i64_vec()?
    } else if let BuiltinOptions::Reshape { new_shape } = opts {
        new_shape.iter().map(|&d| i64::from(d)).collect()
    } else {
        return Err(MusicCoCaError::EvalError("RESHAPE missing target shape".into()));
    };
    let total = x.numel();
    let mut out_shape = Vec::with_capacity(raw_dims.len());
    let mut infer_idx: Option<usize> = None;
    let mut known_prod = 1usize;
    for (i, &d) in raw_dims.iter().enumerate() {
        if d == -1 {
            if infer_idx.is_some() {
                return Err(MusicCoCaError::ShapeMismatch("RESHAPE has multiple -1 dims".into()));
            }
            infer_idx = Some(i);
            out_shape.push(1);
        } else if d < 0 {
            return Err(MusicCoCaError::ShapeMismatch(format!("RESHAPE negative dim {d}")));
        } else {
            let du = usize::try_from(d).map_err(|_| MusicCoCaError::ShapeMismatch("RESHAPE dim overflow".into()))?;
            known_prod = known_prod
                .checked_mul(du)
                .ok_or_else(|| MusicCoCaError::ShapeMismatch("RESHAPE product overflow".into()))?;
            out_shape.push(du);
        }
    }
    if let Some(idx) = infer_idx {
        if known_prod == 0 || total % known_prod != 0 {
            return Err(MusicCoCaError::ShapeMismatch(format!(
                "RESHAPE cannot infer -1 for {total} elements and known product {known_prod}"
            )));
        }
        out_shape[idx] = total / known_prod;
    }
    if checked_numel(&out_shape)? != total {
        return Err(MusicCoCaError::ShapeMismatch(format!(
            "RESHAPE element count mismatch: {:?} ({total}) -> {out_shape:?}",
            x.shape
        )));
    }
    Ok(TensorValue {
        dtype: x.dtype,
        shape: out_shape,
        data: x.data.clone(),
        quantization: preserve_per_tensor_quant(&x.quantization),
    })
}

pub(super) fn eval_transpose(inputs: &[Option<&TensorValue>]) -> Result<TensorValue, MusicCoCaError> {
    let x = req_input(inputs, 0, "TRANSPOSE")?;
    let perm_t = req_input(inputs, 1, "TRANSPOSE")?;
    let rank = x.shape.len();
    let perm_raw = perm_t.as_i64_vec()?;
    if perm_raw.len() != rank {
        return Err(MusicCoCaError::ShapeMismatch(format!(
            "TRANSPOSE perm len {} != rank {rank}",
            perm_raw.len()
        )));
    }
    let mut seen = vec![false; rank];
    let mut perm = Vec::with_capacity(rank);
    for p in perm_raw {
        let pu = usize::try_from(p).map_err(|_| MusicCoCaError::ShapeMismatch(format!("TRANSPOSE invalid perm {p}")))?;
        if pu >= rank || seen[pu] {
            return Err(MusicCoCaError::ShapeMismatch(format!("TRANSPOSE invalid perm entry {p}")));
        }
        seen[pu] = true;
        perm.push(pu);
    }
    let out_shape: Vec<usize> = perm.iter().map(|&p| x.shape[p]).collect();
    let os_copy = out_shape.clone();
    let in_strides = strides_for(&x.shape);
    let numel = x.numel();
    let mut coords = vec![0usize; rank];

    gather_by_flat_indices(x, out_shape, numel, |_| {
        let mut src = 0usize;
        for (od, &id) in perm.iter().enumerate() {
            src += coords[od] * in_strides[id];
        }
        inc_coords(&mut coords, &os_copy);
        Ok(src)
    })
}

pub(super) fn eval_slice(inputs: &[Option<&TensorValue>]) -> Result<TensorValue, MusicCoCaError> {
    let x = req_input(inputs, 0, "SLICE")?;
    let begin_raw = req_input(inputs, 1, "SLICE")?.as_i64_vec()?;
    let size_raw = req_input(inputs, 2, "SLICE")?.as_i64_vec()?;
    let rank = x.shape.len();
    if begin_raw.len() != rank || size_raw.len() != rank {
        return Err(MusicCoCaError::ShapeMismatch("SLICE begin/size rank mismatch".into()));
    }
    let mut begins = Vec::with_capacity(rank);
    let mut out_shape = Vec::with_capacity(rank);
    for d in 0..rank {
        let b = begin_raw[d];
        let dim = x.shape[d] as i64;
        if b < 0 || b > dim {
            return Err(MusicCoCaError::ShapeMismatch(format!("SLICE begin[{d}]={b} out of bounds 0..={dim}")));
        }
        let sz = if size_raw[d] == -1 { dim - b } else { size_raw[d] };
        if sz < 0 || sz > dim - b {
            return Err(MusicCoCaError::ShapeMismatch(format!("SLICE size[{d}]={sz} out of bounds")));
        }
        begins.push(b as usize);
        out_shape.push(sz as usize);
    }
    let numel = checked_numel(&out_shape)?;
    let in_strides = strides_for(&x.shape);
    let mut coords = vec![0usize; rank];
    let os_copy = out_shape.clone();
    gather_by_flat_indices(x, out_shape, numel, |_| {
        let mut src = 0;
        for d in 0..rank {
            src += (begins[d] + coords[d]) * in_strides[d];
        }
        inc_coords(&mut coords, &os_copy);
        Ok(src)
    })
}

pub(super) fn eval_strided_slice(
    opts: &BuiltinOptions,
    inputs: &[Option<&TensorValue>],
) -> Result<TensorValue, MusicCoCaError> {
    let (begin_mask, end_mask, ellipsis_mask, new_axis_mask, shrink_axis_mask, offset_mode) =
        match *opts {
            BuiltinOptions::StridedSlice {
                begin_mask,
                end_mask,
                ellipsis_mask,
                new_axis_mask,
                shrink_axis_mask,
                offset,
            } => (begin_mask, end_mask, ellipsis_mask, new_axis_mask, shrink_axis_mask, offset),
            BuiltinOptions::None => (0, 0, 0, 0, 0, false),
            _ => return Err(MusicCoCaError::EvalError("STRIDED_SLICE unexpected options".into())),
        };
    let x = req_input(inputs, 0, "STRIDED_SLICE")?;
    let begin_raw = req_input(inputs, 1, "STRIDED_SLICE")?.as_i64_vec()?;
    let end_raw = req_input(inputs, 2, "STRIDED_SLICE")?.as_i64_vec()?;
    let stride_raw = req_input(inputs, 3, "STRIDED_SLICE")?.as_i64_vec()?;
    let n_specs = begin_raw.len();
    if end_raw.len() != n_specs || stride_raw.len() != n_specs {
        return Err(MusicCoCaError::ShapeMismatch("STRIDED_SLICE spec lengths mismatch".into()));
    }
    if n_specs > 31 {
        return Err(MusicCoCaError::ShapeMismatch(format!(
            "STRIDED_SLICE spec count {n_specs} exceeds 31-bit mask width"
        )));
    }
    // Reject negative masks or bits set outside the supplied spec domain `0..n_specs`.
    let valid_bits = if n_specs == 0 { 0i32 } else { (1i32 << (n_specs as u32)) - 1 };
    for (name, mask) in [
        ("begin_mask", begin_mask),
        ("end_mask", end_mask),
        ("ellipsis_mask", ellipsis_mask),
        ("new_axis_mask", new_axis_mask),
        ("shrink_axis_mask", shrink_axis_mask),
    ] {
        if mask < 0 || (mask & !valid_bits) != 0 {
            return Err(MusicCoCaError::ShapeMismatch(format!(
                "STRIDED_SLICE {name} (0x{mask:x}) has bits outside 0..{n_specs}"
            )));
        }
    }
    if ellipsis_mask.count_ones() > 1 {
        return Err(MusicCoCaError::ShapeMismatch("STRIDED_SLICE multiple ellipsis bits".into()));
    }

    let mut new_axis_count = 0usize;
    let mut has_ellipsis = false;
    for i in 0..n_specs {
        let bit = 1i32 << (i as u32);
        if (ellipsis_mask & bit) != 0 {
            has_ellipsis = true;
        } else if (new_axis_mask & bit) != 0 {
            new_axis_count += 1;
        }
    }
    let non_new_non_ell = n_specs
        .checked_sub(new_axis_count)
        .and_then(|v| v.checked_sub(usize::from(has_ellipsis)))
        .ok_or_else(|| MusicCoCaError::ShapeMismatch("STRIDED_SLICE axis count underflow".into()))?;
    if non_new_non_ell > x.shape.len() {
        return Err(MusicCoCaError::ShapeMismatch("STRIDED_SLICE too many axis specs".into()));
    }
    let ellipsis_axes = x.shape.len() - non_new_non_ell;

    #[derive(Clone, Copy)]
    enum OutAxis {
        FromInput { in_axis: usize, start: i128, stride: i128 },
        NewAxis,
    }
    let mut fixed_in = vec![None::<usize>; x.shape.len()];
    let mut out_axes: Vec<OutAxis> = Vec::new();
    let mut out_shape: Vec<usize> = Vec::new();
    let mut cur_in = 0usize;

    for i in 0..n_specs {
        let bit = 1i32 << (i as u32);
        if (ellipsis_mask & bit) != 0 {
            for _ in 0..ellipsis_axes {
                let dim = *x.shape.get(cur_in).ok_or_else(|| {
                    MusicCoCaError::ShapeMismatch("STRIDED_SLICE ellipsis exceeded input rank".into())
                })?;
                out_axes.push(OutAxis::FromInput { in_axis: cur_in, start: 0, stride: 1 });
                out_shape.push(dim);
                cur_in += 1;
            }
            continue;
        }
        if (new_axis_mask & bit) != 0 {
            out_axes.push(OutAxis::NewAxis);
            out_shape.push(1);
            continue;
        }
        let dim = *x.shape.get(cur_in).ok_or_else(|| {
            MusicCoCaError::ShapeMismatch("STRIDED_SLICE spec exceeded input rank".into())
        })? as i128;
        let stride = i128::from(stride_raw[i]);
        if stride == 0 {
            return Err(MusicCoCaError::ShapeMismatch("STRIDED_SLICE stride cannot be 0".into()));
        }
        let shrink = (shrink_axis_mask & bit) != 0;
        let b_mask = (begin_mask & bit) != 0;
        let e_mask = (end_mask & bit) != 0;
        if shrink {
            let mut idx = i128::from(begin_raw[i]);
            if idx < 0 {
                idx += dim;
            }
            if idx < 0 || idx >= dim {
                return Err(MusicCoCaError::ShapeMismatch(format!(
                    "STRIDED_SLICE shrink index {} out of bounds for dim {dim}",
                    begin_raw[i]
                )));
            }
            fixed_in[cur_in] = Some(idx as usize);
            cur_in += 1;
            continue;
        }
        let (start, stop) = if stride > 0 {
            let b = if b_mask {
                0
            } else {
                let mut v = i128::from(begin_raw[i]);
                if v < 0 {
                    v += dim;
                }
                v.clamp(0, dim)
            };
            let e = if e_mask {
                dim
            } else if offset_mode {
                (b + i128::from(end_raw[i])).clamp(0, dim)
            } else {
                let mut v = i128::from(end_raw[i]);
                if v < 0 {
                    v += dim;
                }
                v.clamp(0, dim)
            };
            (b, e)
        } else {
            let b = if b_mask {
                dim - 1
            } else {
                let mut v = i128::from(begin_raw[i]);
                if v < 0 {
                    v += dim;
                }
                v.clamp(-1, dim - 1)
            };
            let e = if e_mask {
                -1
            } else if offset_mode {
                (b + i128::from(end_raw[i])).clamp(-1, dim - 1)
            } else {
                let mut v = i128::from(end_raw[i]);
                if v < 0 {
                    v += dim;
                }
                v.clamp(-1, dim - 1)
            };
            (b, e)
        };
        let len = if stride > 0 {
            if stop <= start { 0 } else { ((stop - start - 1) / stride + 1) as usize }
        } else if start <= stop {
            0
        } else {
            ((start - stop - 1) / (-stride) + 1) as usize
        };
        out_axes.push(OutAxis::FromInput { in_axis: cur_in, start, stride });
        out_shape.push(len);
        cur_in += 1;
    }
    while cur_in < x.shape.len() {
        let dim = x.shape[cur_in];
        out_axes.push(OutAxis::FromInput { in_axis: cur_in, start: 0, stride: 1 });
        out_shape.push(dim);
        cur_in += 1;
    }

    let numel = checked_numel(&out_shape)?;
    let in_strides = strides_for(&x.shape);
    let mut coords = vec![0usize; out_shape.len()];
    let os_copy = out_shape.clone();
    gather_by_flat_indices(x, out_shape, numel, |_| {
        let mut src = 0usize;
        for (ia, fixed) in fixed_in.iter().enumerate() {
            if let Some(f) = fixed {
                src += f * in_strides[ia];
            }
        }
        for (od, &ax) in out_axes.iter().enumerate() {
            if let OutAxis::FromInput { in_axis, start, stride } = ax {
                let idx = (start + (coords[od] as i128) * stride) as usize;
                src += idx * in_strides[in_axis];
            }
        }
        inc_coords(&mut coords, &os_copy);
        Ok(src)
    })
}

pub(super) fn eval_concatenation(
    opts: &BuiltinOptions,
    inputs: &[Option<&TensorValue>],
) -> Result<TensorValue, MusicCoCaError> {
    let (raw_axis, act) = match *opts {
        BuiltinOptions::Concatenation { axis, fused_activation } => (axis, fused_activation),
        _ => return Err(MusicCoCaError::EvalError("CONCATENATION missing options".into())),
    };
    if inputs.is_empty() {
        return Err(MusicCoCaError::EvalError("CONCATENATION requires >= 1 input".into()));
    }
    let first = req_input(inputs, 0, "CONCATENATION")?;
    if act != ActivationFunction::None && !matches!(first.data, TensorData::F32(_)) {
        return Err(MusicCoCaError::EvalError(
            "CONCATENATION fused activation unsupported on non-F32 tensors".into(),
        ));
    }
    let rank = first.shape.len();
    let axis = normalize_axis(raw_axis, rank)?;
    let mut out_shape = first.shape.clone();
    out_shape[axis] = 0;

    let mut tensors = Vec::with_capacity(inputs.len());
    for i in 0..inputs.len() {
        let t = req_input(inputs, i, "CONCATENATION")?;
        if t.data.dtype() != first.data.dtype() || t.shape.len() != rank {
            return Err(MusicCoCaError::ShapeMismatch("CONCATENATION input rank/dtype mismatch".into()));
        }
        for d in 0..rank {
            if d != axis && t.shape[d] != first.shape[d] {
                return Err(MusicCoCaError::ShapeMismatch(format!(
                    "CONCATENATION dim {d} mismatch {:?} vs {:?}",
                    t.shape, first.shape
                )));
            }
        }
        out_shape[axis] = out_shape[axis]
            .checked_add(t.shape[axis])
            .ok_or_else(|| MusicCoCaError::ShapeMismatch("CONCATENATION axis overflow".into()))?;
        tensors.push(t);
    }
    let numel = checked_numel(&out_shape)?;
    check_host_bytes((numel as u64).saturating_mul(first.data.elem_bytes() as u64), "CONCATENATION")?;
    let outer = checked_numel(&out_shape[..axis])?;
    let inner = checked_numel(&out_shape[axis + 1..])?;
    let same_quant = tensors.iter().all(|t| t.quantization == first.quantization);

    macro_rules! concat_ty {
        ($variant:ident, $post:expr) => {{
            let mut out = Vec::with_capacity(numel);
            if numel > 0 {
                for o in 0..outer {
                    for t in &tensors {
                        let TensorData::$variant(v) = &t.data else { unreachable!() };
                        let chunk = t.shape[axis] * inner;
                        for &item in &v[o * chunk..(o + 1) * chunk] {
                            out.push($post(item)?);
                        }
                    }
                }
            }
            TensorData::$variant(out)
        }};
    }

    let data = match &first.data {
        TensorData::F32(_) => concat_ty!(F32, |v| apply_activation(v, act)),
        TensorData::I32(_) => concat_ty!(I32, |v| Ok::<_, MusicCoCaError>(v)),
        TensorData::I64(_) => concat_ty!(I64, |v| Ok::<_, MusicCoCaError>(v)),
        TensorData::I8(_) => concat_ty!(I8, |v| Ok::<_, MusicCoCaError>(v)),
        TensorData::U8(_) => concat_ty!(U8, |v| Ok::<_, MusicCoCaError>(v)),
        TensorData::Bool(_) => concat_ty!(Bool, |v| Ok::<_, MusicCoCaError>(v)),
    };
    Ok(TensorValue {
        dtype: data.dtype(),
        shape: out_shape,
        data,
        quantization: if same_quant { preserve_per_tensor_quant(&first.quantization) } else { None },
    })
}

pub(super) fn eval_gather(
    opts: &BuiltinOptions,
    inputs: &[Option<&TensorValue>],
) -> Result<TensorValue, MusicCoCaError> {
    let (raw_axis, raw_batch_dims) = match *opts {
        BuiltinOptions::Gather { axis, batch_dims } => (axis, batch_dims),
        BuiltinOptions::None => (0, 0),
        _ => return Err(MusicCoCaError::EvalError("GATHER unexpected options".into())),
    };
    let params = req_input(inputs, 0, "GATHER")?;
    let indices = req_input(inputs, 1, "GATHER")?;
    let axis = normalize_axis(raw_axis, params.shape.len())?;
    let batch_dims = if raw_batch_dims < 0 {
        let b = i64::from(raw_batch_dims) + indices.shape.len() as i64;
        if b < 0 {
            return Err(MusicCoCaError::ShapeMismatch("GATHER negative batch_dims out of range".into()));
        }
        b as usize
    } else {
        raw_batch_dims as usize
    };
    if batch_dims > axis || batch_dims > indices.shape.len() {
        return Err(MusicCoCaError::ShapeMismatch(format!(
            "GATHER batch_dims {batch_dims} invalid for axis {axis} and indices {:?}",
            indices.shape
        )));
    }
    if params.shape[..batch_dims] != indices.shape[..batch_dims] {
        return Err(MusicCoCaError::ShapeMismatch("GATHER batch prefix mismatch".into()));
    }
    let idx_vals = indices.as_i64_vec()?;
    let axis_dim = params.shape[axis];
    for &idx in &idx_vals {
        let ok = usize::try_from(idx).is_ok_and(|u| u < axis_dim);
        if !ok {
            return Err(MusicCoCaError::ShapeMismatch(format!(
                "GATHER index {idx} out of bounds 0..{axis_dim}"
            )));
        }
    }

    let mut out_shape = Vec::new();
    out_shape.extend_from_slice(&params.shape[..axis]);
    out_shape.extend_from_slice(&indices.shape[batch_dims..]);
    out_shape.extend_from_slice(&params.shape[axis + 1..]);
    let numel = checked_numel(&out_shape)?;
    check_host_bytes((numel as u64).saturating_mul(params.data.elem_bytes() as u64), "GATHER")?;

    let batch_total = checked_numel(&params.shape[..batch_dims])?;
    let mid_outer = checked_numel(&params.shape[batch_dims..axis])?;
    let idx_inner = checked_numel(&indices.shape[batch_dims..])?;
    let param_inner = checked_numel(&params.shape[axis + 1..])?;

    macro_rules! gather_ty {
        ($src:expr, $variant:ident) => {{
            let mut out = Vec::with_capacity(numel);
            if numel > 0 {
                for b in 0..batch_total {
                    for m in 0..mid_outer {
                        for ii in 0..idx_inner {
                            let sel = idx_vals[b * idx_inner + ii] as usize;
                            let off = (((b * mid_outer + m) * axis_dim) + sel) * param_inner;
                            out.extend_from_slice(&$src[off..off + param_inner]);
                        }
                    }
                }
            }
            TensorData::$variant(out)
        }};
    }

    let data = match &params.data {
        TensorData::F32(v) => gather_ty!(v, F32),
        TensorData::I32(v) => gather_ty!(v, I32),
        TensorData::I64(v) => gather_ty!(v, I64),
        TensorData::I8(v) => gather_ty!(v, I8),
        TensorData::U8(v) => gather_ty!(v, U8),
        TensorData::Bool(v) => gather_ty!(v, Bool),
    };
    Ok(TensorValue {
        dtype: data.dtype(),
        shape: out_shape,
        data,
        quantization: preserve_per_tensor_quant(&params.quantization),
    })
}

/// Writes `PACK` directly from borrowed inputs after validating full output size & host floor.
pub(super) fn eval_pack(
    opts: &BuiltinOptions,
    inputs: &[Option<&TensorValue>],
) -> Result<TensorValue, MusicCoCaError> {
    let (values_count, raw_axis) = match *opts {
        BuiltinOptions::Pack { values_count, axis } => (values_count, axis),
        _ => return Err(MusicCoCaError::EvalError("PACK missing options".into())),
    };
    if values_count <= 0 || values_count as usize != inputs.len() {
        return Err(MusicCoCaError::ShapeMismatch("PACK values_count mismatch".into()));
    }
    let first = req_input(inputs, 0, "PACK")?;
    let axis = normalize_axis(raw_axis, first.shape.len() + 1)?;
    let mut tensors = Vec::with_capacity(inputs.len());
    for i in 0..inputs.len() {
        let t = req_input(inputs, i, "PACK")?;
        if t.shape != first.shape || t.data.dtype() != first.data.dtype() {
            return Err(MusicCoCaError::ShapeMismatch("PACK inputs must share shape and dtype".into()));
        }
        tensors.push(t);
    }
    let mut out_shape = first.shape.clone();
    out_shape.insert(axis, tensors.len());
    let numel = checked_numel(&out_shape)?;
    check_host_bytes((numel as u64).saturating_mul(first.data.elem_bytes() as u64), "PACK")?;
    let outer = checked_numel(&first.shape[..axis])?;
    let inner = checked_numel(&first.shape[axis..])?;
    let same_quant = tensors.iter().all(|t| t.quantization == first.quantization);

    macro_rules! pack_ty {
        ($variant:ident) => {{
            let mut out = Vec::with_capacity(numel);
            if numel > 0 {
                for o in 0..outer {
                    for t in &tensors {
                        let TensorData::$variant(v) = &t.data else { unreachable!() };
                        out.extend_from_slice(&v[o * inner..(o + 1) * inner]);
                    }
                }
            }
            TensorData::$variant(out)
        }};
    }

    let data = match &first.data {
        TensorData::F32(_) => pack_ty!(F32),
        TensorData::I32(_) => pack_ty!(I32),
        TensorData::I64(_) => pack_ty!(I64),
        TensorData::I8(_) => pack_ty!(I8),
        TensorData::U8(_) => pack_ty!(U8),
        TensorData::Bool(_) => pack_ty!(Bool),
    };
    Ok(TensorValue {
        dtype: data.dtype(),
        shape: out_shape,
        data,
        quantization: if same_quant { preserve_per_tensor_quant(&first.quantization) } else { None },
    })
}

pub(super) fn eval_unpack(
    opts: &BuiltinOptions,
    inputs: &[Option<&TensorValue>],
    expected_outputs: usize,
) -> Result<Vec<TensorValue>, MusicCoCaError> {
    let (num, raw_axis) = match *opts {
        BuiltinOptions::Unpack { num, axis } => (num, axis),
        _ => return Err(MusicCoCaError::EvalError("UNPACK missing options".into())),
    };
    let x = req_input(inputs, 0, "UNPACK")?;
    let axis = normalize_axis(raw_axis, x.shape.len())?;
    let num_u = usize::try_from(num).map_err(|_| MusicCoCaError::ShapeMismatch("UNPACK negative num".into()))?;
    if num_u != expected_outputs || num_u != x.shape[axis] {
        return Err(MusicCoCaError::ShapeMismatch(format!(
            "UNPACK num {num_u} != shape[{axis}] ({}) or outputs ({expected_outputs})",
            x.shape[axis]
        )));
    }
    let mut out_shape = x.shape.clone();
    out_shape.remove(axis);
    let parts = split_along_axis(x, axis, &vec![1usize; num_u])?;
    Ok(parts
        .into_iter()
        .map(|mut t| {
            t.shape = out_shape.clone();
            t
        })
        .collect())
}

pub(super) fn eval_split(
    opts: &BuiltinOptions,
    inputs: &[Option<&TensorValue>],
    expected_outputs: usize,
) -> Result<Vec<TensorValue>, MusicCoCaError> {
    let num_splits = match *opts {
        BuiltinOptions::Split { num_splits } if num_splits > 0 => num_splits as usize,
        _ => return Err(MusicCoCaError::EvalError("SPLIT invalid num_splits".into())),
    };
    if num_splits != expected_outputs {
        return Err(MusicCoCaError::ShapeMismatch("SPLIT num_splits != output count".into()));
    }
    let axis_vals = req_input(inputs, 0, "SPLIT")?.as_i64_vec()?;
    if axis_vals.len() != 1 {
        return Err(MusicCoCaError::ShapeMismatch("SPLIT axis must be scalar".into()));
    }
    let axis_i32 = i32::try_from(axis_vals[0])
        .map_err(|_| MusicCoCaError::ShapeMismatch("SPLIT axis overflows i32".into()))?;
    let x = req_input(inputs, 1, "SPLIT")?;
    let axis = normalize_axis(axis_i32, x.shape.len())?;
    if x.shape[axis] % num_splits != 0 {
        return Err(MusicCoCaError::ShapeMismatch("SPLIT dim not divisible by num_splits".into()));
    }
    split_along_axis(x, axis, &vec![x.shape[axis] / num_splits; num_splits])
}

pub(super) fn eval_split_v(
    opts: &BuiltinOptions,
    inputs: &[Option<&TensorValue>],
    expected_outputs: usize,
) -> Result<Vec<TensorValue>, MusicCoCaError> {
    let num_splits = match *opts {
        BuiltinOptions::SplitV { num_splits } if num_splits > 0 => num_splits as usize,
        _ => return Err(MusicCoCaError::EvalError("SPLIT_V invalid num_splits".into())),
    };
    if num_splits != expected_outputs {
        return Err(MusicCoCaError::ShapeMismatch("SPLIT_V num_splits != output count".into()));
    }
    let x = req_input(inputs, 0, "SPLIT_V")?;
    let raw_sizes = req_input(inputs, 1, "SPLIT_V")?.as_i64_vec()?;
    let axis_vals = req_input(inputs, 2, "SPLIT_V")?.as_i64_vec()?;
    if raw_sizes.len() != num_splits || axis_vals.len() != 1 {
        return Err(MusicCoCaError::ShapeMismatch("SPLIT_V size_splits/axis shape mismatch".into()));
    }
    let axis_i32 = i32::try_from(axis_vals[0])
        .map_err(|_| MusicCoCaError::ShapeMismatch("SPLIT_V axis overflows i32".into()))?;
    let axis = normalize_axis(axis_i32, x.shape.len())?;
    let total = x.shape[axis];
    let mut infer = None;
    let mut known_sum = 0usize;
    let mut sizes = vec![0usize; num_splits];
    for (i, &s) in raw_sizes.iter().enumerate() {
        if s == -1 {
            if infer.is_some() {
                return Err(MusicCoCaError::ShapeMismatch("SPLIT_V multiple -1 splits".into()));
            }
            infer = Some(i);
        } else {
            let su = usize::try_from(s)
                .map_err(|_| MusicCoCaError::ShapeMismatch(format!("SPLIT_V invalid split size {s}")))?;
            known_sum = known_sum
                .checked_add(su)
                .ok_or_else(|| MusicCoCaError::ShapeMismatch("SPLIT_V split sum overflow".into()))?;
            sizes[i] = su;
        }
    }
    if let Some(idx) = infer {
        sizes[idx] = total
            .checked_sub(known_sum)
            .ok_or_else(|| MusicCoCaError::ShapeMismatch("SPLIT_V sizes exceed axis dim".into()))?;
    } else if known_sum != total {
        return Err(MusicCoCaError::ShapeMismatch("SPLIT_V sum != axis dim".into()));
    }
    split_along_axis(x, axis, &sizes)
}

fn split_along_axis(
    x: &TensorValue,
    axis: usize,
    sizes: &[usize],
) -> Result<Vec<TensorValue>, MusicCoCaError> {
    check_host_bytes((x.numel() as u64).saturating_mul(x.data.elem_bytes() as u64), "SPLIT")?;
    let outer = checked_numel(&x.shape[..axis])?;
    let inner = checked_numel(&x.shape[axis + 1..])?;
    let axis_len = x.shape[axis];
    let mut out = Vec::with_capacity(sizes.len());
    let mut offset = 0usize;
    let quant = preserve_per_tensor_quant(&x.quantization);
    for &sz in sizes {
        let mut s = x.shape.clone();
        s[axis] = sz;
        let numel = checked_numel(&s)?;
        macro_rules! slice_chunks {
            ($v:expr, $variant:ident) => {{
                let mut dst = Vec::with_capacity(numel);
                if numel > 0 {
                    for o in 0..outer {
                        let base = (o * axis_len + offset) * inner;
                        dst.extend_from_slice(&$v[base..base + sz * inner]);
                    }
                }
                TensorData::$variant(dst)
            }};
        }
        let data = match &x.data {
            TensorData::F32(v) => slice_chunks!(v, F32),
            TensorData::I32(v) => slice_chunks!(v, I32),
            TensorData::I64(v) => slice_chunks!(v, I64),
            TensorData::I8(v) => slice_chunks!(v, I8),
            TensorData::U8(v) => slice_chunks!(v, U8),
            TensorData::Bool(v) => slice_chunks!(v, Bool),
        };
        out.push(TensorValue { dtype: data.dtype(), shape: s, data, quantization: quant.clone() });
        offset += sz;
    }
    Ok(out)
}

pub(super) fn gather_by_flat_indices(
    x: &TensorValue,
    out_shape: Vec<usize>,
    numel: usize,
    mut next_src: impl FnMut(usize) -> Result<usize, MusicCoCaError>,
) -> Result<TensorValue, MusicCoCaError> {
    check_host_bytes((numel as u64).saturating_mul(x.data.elem_bytes() as u64), "gather_idx")?;
    macro_rules! build {
        ($src:expr, $variant:ident) => {{
            let mut out = Vec::with_capacity(numel);
            for i in 0..numel {
                let s = next_src(i)?;
                out.push($src[s]);
            }
            TensorData::$variant(out)
        }};
    }
    let data = match &x.data {
        TensorData::F32(v) => build!(v, F32),
        TensorData::I32(v) => build!(v, I32),
        TensorData::I64(v) => build!(v, I64),
        TensorData::I8(v) => build!(v, I8),
        TensorData::U8(v) => build!(v, U8),
        TensorData::Bool(v) => build!(v, Bool),
    };
    Ok(TensorValue {
        dtype: data.dtype(),
        shape: out_shape,
        data,
        quantization: preserve_per_tensor_quant(&x.quantization),
    })
}
