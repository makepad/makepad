#![forbid(unsafe_code)]

//! Pure-Rust TensorFlow Lite subgraph evaluator.
//!
//! Preparation validates tensor shapes, constant storage/finiteness, operator
//! order/dependencies, optional `-1` slots, exact option union tags, and multi-output
//! arity before any execution occurs. Dead intermediates and unused op outputs are
//! dropped immediately after each operator completes.

mod misc;
mod nn;
mod ops;
mod shape;
mod validate;

use self::validate::{is_optional_input_slot, is_supported_storage_dtype, validate_operator_contract};
use super::flatbuf::{
    ActivationFunction, BuiltinOperator, BuiltinOptions, QuantizationParameters, SubGraphDesc,
    TensorDesc, TensorType, TfliteModel,
};
use super::MusicCoCaError;
use crate::f16_word_to_f32;
use makepad_ai_loader::host_floor;
use makepad_ai_loader::quant::bf16_to_f32;
use std::sync::Arc;

/// Hard upper bound on elements in a single evaluated intermediate tensor.
pub const MAX_EVAL_ELEMENTS: usize = 64 * 1024 * 1024;
/// Maximum tensor rank supported during evaluation.
pub const MAX_EVAL_RANK: usize = 8;

#[derive(Clone, Debug, PartialEq)]
pub enum TensorData {
    F32(Vec<f32>),
    I32(Vec<i32>),
    I64(Vec<i64>),
    I8(Vec<i8>),
    U8(Vec<u8>),
    Bool(Vec<bool>),
}

impl TensorData {
    pub fn len(&self) -> usize {
        match self {
            Self::F32(v) => v.len(),
            Self::I32(v) => v.len(),
            Self::I64(v) => v.len(),
            Self::I8(v) => v.len(),
            Self::U8(v) => v.len(),
            Self::Bool(v) => v.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn dtype(&self) -> TensorType {
        match self {
            Self::F32(_) => TensorType::Float32,
            Self::I32(_) => TensorType::Int32,
            Self::I64(_) => TensorType::Int64,
            Self::I8(_) => TensorType::Int8,
            Self::U8(_) => TensorType::UInt8,
            Self::Bool(_) => TensorType::Bool,
        }
    }

    pub fn elem_bytes(&self) -> usize {
        match self {
            Self::F32(_) | Self::I32(_) => 4,
            Self::I64(_) => 8,
            Self::I8(_) | Self::U8(_) | Self::Bool(_) => 1,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct TensorValue {
    pub dtype: TensorType,
    pub shape: Vec<usize>,
    pub data: TensorData,
    pub quantization: Option<QuantizationParameters>,
}

impl TensorValue {
    pub fn from_f32(shape: Vec<usize>, data: Vec<f32>) -> Result<Self, MusicCoCaError> {
        let numel = checked_numel(&shape)?;
        if data.len() != numel {
            return Err(MusicCoCaError::ShapeMismatch(format!(
                "f32 tensor data len {} != shape {shape:?} ({numel})",
                data.len()
            )));
        }
        Ok(Self { dtype: TensorType::Float32, shape, data: TensorData::F32(data), quantization: None })
    }

    pub fn from_i32(shape: Vec<usize>, data: Vec<i32>) -> Result<Self, MusicCoCaError> {
        let numel = checked_numel(&shape)?;
        if data.len() != numel {
            return Err(MusicCoCaError::ShapeMismatch(format!(
                "i32 tensor data len {} != shape {shape:?} ({numel})",
                data.len()
            )));
        }
        Ok(Self { dtype: TensorType::Int32, shape, data: TensorData::I32(data), quantization: None })
    }

    pub fn from_i64(shape: Vec<usize>, data: Vec<i64>) -> Result<Self, MusicCoCaError> {
        let numel = checked_numel(&shape)?;
        if data.len() != numel {
            return Err(MusicCoCaError::ShapeMismatch(format!(
                "i64 tensor data len {} != shape {shape:?} ({numel})",
                data.len()
            )));
        }
        Ok(Self { dtype: TensorType::Int64, shape, data: TensorData::I64(data), quantization: None })
    }

    pub fn validate(&self) -> Result<(), MusicCoCaError> {
        if self.dtype != self.data.dtype() {
            return Err(MusicCoCaError::ShapeMismatch(format!(
                "TensorValue dtype {:?} disagrees with storage {:?}",
                self.dtype,
                self.data.dtype()
            )));
        }
        let numel = checked_numel(&self.shape)?;
        if self.data.len() != numel {
            return Err(MusicCoCaError::ShapeMismatch(format!(
                "TensorValue storage len {} != shape {:?} ({numel})",
                self.data.len(),
                self.shape
            )));
        }
        Ok(())
    }

    pub fn numel(&self) -> usize {
        self.data.len()
    }

    pub fn as_f32(&self) -> Result<&[f32], MusicCoCaError> {
        match &self.data {
            TensorData::F32(v) => Ok(v),
            other => Err(MusicCoCaError::EvalError(format!(
                "expected Float32 tensor, got {:?}",
                other.dtype()
            ))),
        }
    }

    pub fn as_i64_vec(&self) -> Result<Vec<i64>, MusicCoCaError> {
        match &self.data {
            TensorData::I32(v) => Ok(v.iter().map(|&x| i64::from(x)).collect()),
            TensorData::I64(v) => Ok(v.clone()),
            other => Err(MusicCoCaError::EvalError(format!(
                "expected integer index/shape tensor (I32/I64), got {:?}",
                other.dtype()
            ))),
        }
    }
}

/// Validated, immutable execution plan for a single TFLite subgraph or signature.
#[derive(Clone, Debug)]
pub struct PreparedSubgraph {
    model: Arc<TfliteModel>,
    subgraph_index: usize,
    input_tensors: Vec<usize>,
    output_tensors: Vec<usize>,
    input_names: Vec<String>,
    output_names: Vec<String>,
    is_constant: Vec<bool>,
    last_use: Vec<Option<usize>>,
}

impl PreparedSubgraph {
    pub fn subgraph_index(&self) -> usize {
        self.subgraph_index
    }
    pub fn input_tensors(&self) -> &[usize] {
        &self.input_tensors
    }
    pub fn output_tensors(&self) -> &[usize] {
        &self.output_tensors
    }
    pub fn input_names(&self) -> &[String] {
        &self.input_names
    }
    pub fn output_names(&self) -> &[String] {
        &self.output_names
    }

    /// Prepare the named `SignatureDef`, or subgraph 0 when `signature_key` is `None`.
    pub fn prepare(model: Arc<TfliteModel>, signature_key: Option<&str>) -> Result<Self, MusicCoCaError> {
        let (subgraph_index, input_tensors, output_tensors, input_names, output_names) =
            if let Some(key) = signature_key {
                let sig = model.find_signature(key).ok_or_else(|| {
                    MusicCoCaError::InvalidSignature(format!("TFLite signature '{key}' not found"))
                })?;
                (
                    sig.subgraph_index,
                    sig.inputs.iter().map(|m| m.tensor_index).collect(),
                    sig.outputs.iter().map(|m| m.tensor_index).collect(),
                    sig.inputs.iter().map(|m| m.name.clone()).collect(),
                    sig.outputs.iter().map(|m| m.name.clone()).collect(),
                )
            } else {
                let sg = model
                    .subgraphs
                    .first()
                    .ok_or_else(|| MusicCoCaError::MalformedFlatBuffer("model has no subgraph 0".into()))?;
                (
                    0,
                    sg.inputs.clone(),
                    sg.outputs.clone(),
                    sg.inputs.iter().map(|&ti| sg.tensors[ti].name.clone()).collect(),
                    sg.outputs.iter().map(|&ti| sg.tensors[ti].name.clone()).collect(),
                )
            };
        Self::prepare_explicit(model, subgraph_index, input_tensors, output_tensors, input_names, output_names)
    }

    pub fn prepare_subgraph_index(model: Arc<TfliteModel>, subgraph_index: usize) -> Result<Self, MusicCoCaError> {
        let (inputs, outputs, in_names, out_names) = {
            let sg = model.subgraphs.get(subgraph_index).ok_or_else(|| {
                MusicCoCaError::InvalidSignature(format!(
                    "subgraph index {subgraph_index} out of range ({})",
                    model.subgraphs.len()
                ))
            })?;
            (
                sg.inputs.clone(),
                sg.outputs.clone(),
                sg.inputs.iter().map(|&ti| sg.tensors[ti].name.clone()).collect(),
                sg.outputs.iter().map(|&ti| sg.tensors[ti].name.clone()).collect(),
            )
        };
        Self::prepare_explicit(model, subgraph_index, inputs, outputs, in_names, out_names)
    }

    fn prepare_explicit(
        model: Arc<TfliteModel>,
        subgraph_index: usize,
        input_tensors: Vec<usize>,
        output_tensors: Vec<usize>,
        input_names: Vec<String>,
        output_names: Vec<String>,
    ) -> Result<Self, MusicCoCaError> {
        let sg = model.subgraphs.get(subgraph_index).ok_or_else(|| {
            MusicCoCaError::MalformedFlatBuffer(format!("subgraph index {subgraph_index} out of range"))
        })?;
        let num_tensors = sg.tensors.len();
        let mut available = vec![false; num_tensors];
        let mut is_constant = vec![false; num_tensors];
        let mut produced_by_op = vec![false; num_tensors];

        let mut seen_inputs = vec![false; num_tensors];
        for &ti in &input_tensors {
            if ti >= num_tensors {
                return Err(MusicCoCaError::MalformedFlatBuffer(format!("input tensor index {ti} out of range")));
            }
            if seen_inputs[ti] {
                return Err(MusicCoCaError::InvalidSignature(format!("duplicate input tensor binding {ti}")));
            }
            seen_inputs[ti] = true;
            available[ti] = true;
        }

        // Seed constant tensors (including valid 0-element constants with nonzero buffer) and validate storage.
        for (ti, td) in sg.tensors.iter().enumerate() {
            if td.is_variable {
                return Err(MusicCoCaError::EvalError(format!("variable tensor '{}' is not supported", td.name)));
            }
            if td.has_sparsity {
                return Err(MusicCoCaError::EvalError(format!("sparse tensor '{}' is not supported", td.name)));
            }
            let raw = model.buffer_bytes(td.buffer)?;
            let numel = checked_numel(&td.shape)?;
            let is_zero_const = td.buffer != 0 && numel == 0 && !seen_inputs[ti];
            if !raw.is_empty() || is_zero_const {
                if seen_inputs[ti] {
                    return Err(MusicCoCaError::MalformedFlatBuffer(format!(
                        "subgraph input tensor {ti} also carries constant buffer data"
                    )));
                }
                if !is_supported_storage_dtype(td.dtype) {
                    return Err(MusicCoCaError::EvalError(format!(
                        "unsupported constant tensor dtype {:?} on '{}'",
                        td.dtype, td.name
                    )));
                }
                let elem_bytes = td.dtype.byte_size().unwrap();
                let expected_bytes = numel
                    .checked_mul(elem_bytes)
                    .ok_or_else(|| MusicCoCaError::MalformedFlatBuffer("constant byte size overflow".into()))?;
                if raw.len() != expected_bytes {
                    return Err(MusicCoCaError::MalformedFlatBuffer(format!(
                        "constant tensor {ti} ('{}') buffer has {} bytes, expected {expected_bytes}",
                        td.name,
                        raw.len()
                    )));
                }
                is_constant[ti] = true;
                available[ti] = true;
            }
        }

        let mut last_use: Vec<Option<usize>> = vec![None; num_tensors];
        for (op_idx, op) in sg.operators.iter().enumerate() {
            let opcode = &model.operator_codes[op.opcode_index];
            validate_operator_contract(subgraph_index, op_idx, opcode, op)?;
            for (slot, &in_idx) in op.inputs.iter().enumerate() {
                if in_idx == -1 {
                    if !is_optional_input_slot(opcode.builtin_code, slot) {
                        return Err(MusicCoCaError::MalformedFlatBuffer(format!(
                            "subgraph {subgraph_index} op {op_idx} ({}) illegal optional -1 at slot {slot}",
                            opcode.builtin_code.name()
                        )));
                    }
                    continue;
                }
                let ti = in_idx as usize;
                if !available[ti] {
                    return Err(MusicCoCaError::MalformedFlatBuffer(format!(
                        "subgraph {subgraph_index} op {op_idx} ({}) reads unavailable tensor {ti} ('{}')",
                        opcode.builtin_code.name(),
                        sg.tensors[ti].name
                    )));
                }
                last_use[ti] = Some(op_idx);
            }
            for &out_idx in &op.outputs {
                let ti = out_idx as usize;
                if seen_inputs[ti] || is_constant[ti] || produced_by_op[ti] {
                    return Err(MusicCoCaError::MalformedFlatBuffer(format!(
                        "subgraph {subgraph_index} op {op_idx} writes to already-defined tensor {ti}"
                    )));
                }
                produced_by_op[ti] = true;
                available[ti] = true;
            }
        }

        for &ti in &output_tensors {
            if ti >= num_tensors || !available[ti] {
                return Err(MusicCoCaError::MalformedFlatBuffer(format!(
                    "subgraph {subgraph_index} output tensor {ti} is never produced"
                )));
            }
            last_use[ti] = Some(usize::MAX);
        }

        Ok(Self {
            model,
            subgraph_index,
            input_tensors,
            output_tensors,
            input_names,
            output_names,
            is_constant,
            last_use,
        })
    }

    pub fn subgraph(&self) -> &SubGraphDesc {
        &self.model.subgraphs[self.subgraph_index]
    }

    pub fn input_desc(&self, pos: usize) -> Option<&TensorDesc> {
        self.input_tensors.get(pos).map(|&ti| &self.subgraph().tensors[ti])
    }

    pub fn output_desc(&self, pos: usize) -> Option<&TensorDesc> {
        self.output_tensors.get(pos).map(|&ti| &self.subgraph().tensors[ti])
    }

    /// Execute the prepared subgraph with positional inputs matching `self.input_tensors()`.
    pub fn run(&self, inputs: &[TensorValue]) -> Result<Vec<TensorValue>, MusicCoCaError> {
        if inputs.len() != self.input_tensors.len() {
            return Err(MusicCoCaError::ShapeMismatch(format!(
                "expected {} graph inputs, got {}",
                self.input_tensors.len(),
                inputs.len()
            )));
        }
        let sg = self.subgraph();
        let mut slots: Vec<Option<TensorValue>> = vec![None; sg.tensors.len()];
        for (&ti, val) in self.input_tensors.iter().zip(inputs) {
            val.validate()?;
            check_value_matches_desc(&sg.tensors[ti], val, true)?;
            slots[ti] = Some(val.clone());
        }

        for (op_idx, op) in sg.operators.iter().enumerate() {
            let opcode = &self.model.operator_codes[op.opcode_index];
            for &in_idx in &op.inputs {
                if in_idx >= 0 {
                    let ti = in_idx as usize;
                    if self.is_constant[ti] && slots[ti].is_none() {
                        slots[ti] = Some(decode_constant(&self.model, &sg.tensors[ti])?);
                    }
                }
            }

            let in_refs: Vec<Option<&TensorValue>> = op
                .inputs
                .iter()
                .map(|&idx| if idx < 0 { None } else { slots[idx as usize].as_ref() })
                .collect();
            let out_descs: Vec<&TensorDesc> = op.outputs.iter().map(|&idx| &sg.tensors[idx as usize]).collect();

            let produced = dispatch_op(
                self.subgraph_index,
                op_idx,
                opcode.builtin_code,
                opcode.version,
                &op.builtin_options,
                &in_refs,
                &out_descs,
            )?;

            if produced.len() != op.outputs.len() {
                return Err(MusicCoCaError::EvalError(format!(
                    "op {op_idx} ({}) produced {} outputs, expected {}",
                    opcode.builtin_code.name(),
                    produced.len(),
                    op.outputs.len()
                )));
            }
            for (&out_ti, val) in op.outputs.iter().zip(produced) {
                let ti = out_ti as usize;
                val.validate()?;
                check_value_matches_desc(&sg.tensors[ti], &val, false)?;
                // Discard outputs with zero consumers immediately instead of retaining them until run end.
                if self.last_use[ti].is_some() {
                    slots[ti] = Some(val);
                }
            }

            for &in_idx in &op.inputs {
                if in_idx >= 0 {
                    let ti = in_idx as usize;
                    if self.last_use[ti] == Some(op_idx) {
                        slots[ti] = None;
                    }
                }
            }
        }

        let mut results = Vec::with_capacity(self.output_tensors.len());
        for &ti in &self.output_tensors {
            let val = if let Some(v) = slots[ti].clone() {
                v
            } else if self.is_constant[ti] {
                decode_constant(&self.model, &sg.tensors[ti])?
            } else {
                return Err(MusicCoCaError::EvalError(format!("output tensor {ti} missing after execution")));
            };
            results.push(val);
        }
        Ok(results)
    }
}

fn check_value_matches_desc(desc: &TensorDesc, val: &TensorValue, check_shape: bool) -> Result<(), MusicCoCaError> {
    let dtype_ok = val.dtype == desc.dtype
        || (matches!(desc.dtype, TensorType::Float16 | TensorType::BFloat16)
            && val.dtype == TensorType::Float32);
    if !dtype_ok {
        return Err(MusicCoCaError::ShapeMismatch(format!(
            "tensor '{}' dtype {:?} does not match expected {:?}",
            desc.name, val.dtype, desc.dtype
        )));
    }
    if !check_shape {
        return Ok(());
    }
    if !desc.shape_signature.is_empty() {
        if val.shape.len() != desc.shape_signature.len() {
            return Err(MusicCoCaError::ShapeMismatch(format!(
                "input '{}' rank {} != signature {:?}",
                desc.name,
                val.shape.len(),
                desc.shape_signature
            )));
        }
        for (&actual, &sig_d) in val.shape.iter().zip(&desc.shape_signature) {
            if sig_d >= 0 && actual != sig_d as usize {
                return Err(MusicCoCaError::ShapeMismatch(format!(
                    "input '{}' shape {:?} mismatches signature {:?}",
                    desc.name, val.shape, desc.shape_signature
                )));
            }
        }
    } else if val.shape != desc.shape {
        return Err(MusicCoCaError::ShapeMismatch(format!(
            "input '{}' shape {:?} != expected {:?}",
            desc.name, val.shape, desc.shape
        )));
    }
    Ok(())
}

fn decode_constant(model: &TfliteModel, desc: &TensorDesc) -> Result<TensorValue, MusicCoCaError> {
    let raw = model.buffer_bytes(desc.buffer)?;
    let numel = checked_numel(&desc.shape)?;
    let decoded_elem_bytes: u64 = match desc.dtype {
        TensorType::Float32 | TensorType::Float16 | TensorType::BFloat16 | TensorType::Int32 => 4,
        TensorType::Int64 => 8,
        TensorType::Int8 | TensorType::UInt8 | TensorType::Bool => 1,
        other => {
            return Err(MusicCoCaError::EvalError(format!(
                "unsupported constant dtype {other:?} on '{}'",
                desc.name
            )));
        }
    };
    check_host_bytes((numel as u64).saturating_mul(decoded_elem_bytes), &desc.name)?;
    let data = match desc.dtype {
        TensorType::Float32 => {
            let vals: Vec<f32> = raw
                .chunks_exact(4)
                .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
                .collect();
            if vals.iter().any(|v| !v.is_finite()) {
                return Err(MusicCoCaError::NumericError(format!(
                    "constant f32 tensor '{}' contains non-finite value",
                    desc.name
                )));
            }
            TensorData::F32(vals)
        }
        TensorType::Float16 => {
            let vals: Vec<f32> = raw
                .chunks_exact(2)
                .map(|b| f16_word_to_f32(u16::from_le_bytes([b[0], b[1]])))
                .collect();
            if vals.iter().any(|v| !v.is_finite()) {
                return Err(MusicCoCaError::NumericError(format!(
                    "constant f16 tensor '{}' contains non-finite value",
                    desc.name
                )));
            }
            TensorData::F32(vals)
        }
        TensorType::BFloat16 => {
            let vals: Vec<f32> = raw
                .chunks_exact(2)
                .map(|b| bf16_to_f32(u16::from_le_bytes([b[0], b[1]])))
                .collect();
            if vals.iter().any(|v| !v.is_finite()) {
                return Err(MusicCoCaError::NumericError(format!(
                    "constant bf16 tensor '{}' contains non-finite value",
                    desc.name
                )));
            }
            TensorData::F32(vals)
        }
        TensorType::Int32 => TensorData::I32(
            raw.chunks_exact(4)
                .map(|b| i32::from_le_bytes([b[0], b[1], b[2], b[3]]))
                .collect(),
        ),
        TensorType::Int64 => TensorData::I64(
            raw.chunks_exact(8)
                .map(|b| i64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]))
                .collect(),
        ),
        TensorType::Int8 => TensorData::I8(raw.iter().map(|&b| b as i8).collect()),
        TensorType::UInt8 => TensorData::U8(raw.to_vec()),
        TensorType::Bool => TensorData::Bool(raw.iter().map(|&b| b != 0).collect()),
        _ => unreachable!(),
    };
    Ok(TensorValue {
        // Widened Float16/BFloat16 constants store F32 data, keeping `dtype == data.dtype()`.
        dtype: data.dtype(),
        shape: desc.shape.clone(),
        data,
        quantization: desc.quantization.clone(),
    })
}

fn dispatch_op(
    subgraph: usize,
    op_index: usize,
    code: BuiltinOperator,
    version: i32,
    opts: &BuiltinOptions,
    inputs: &[Option<&TensorValue>],
    out_descs: &[&TensorDesc],
) -> Result<Vec<TensorValue>, MusicCoCaError> {
    let single = |r: Result<TensorValue, MusicCoCaError>| r.map(|v| vec![v]);
    match code {
        BuiltinOperator::Conv2D => single(nn::eval_conv_2d(opts, inputs, out_descs[0])),
        BuiltinOperator::DepthwiseConv2D => single(nn::eval_depthwise_conv_2d(opts, inputs, out_descs[0])),
        BuiltinOperator::AveragePool2D => single(nn::eval_pool_2d(opts, inputs, false, out_descs[0])),
        BuiltinOperator::MaxPool2D => single(nn::eval_pool_2d(opts, inputs, true, out_descs[0])),
        BuiltinOperator::FullyConnected => single(nn::eval_fully_connected(opts, inputs, out_descs[0])),
        BuiltinOperator::BatchMatMul => single(nn::eval_batch_matmul(opts, inputs, out_descs[0])),
        BuiltinOperator::Softmax => single(nn::eval_softmax(opts, inputs, out_descs[0])),
        BuiltinOperator::L2Normalization => single(nn::eval_l2_normalization(opts, inputs, out_descs[0])),
        BuiltinOperator::Quantize => single(nn::eval_quantize(inputs, out_descs[0])),
        BuiltinOperator::Dequantize => single(nn::eval_dequantize(inputs)),
        BuiltinOperator::Add
        | BuiltinOperator::Sub
        | BuiltinOperator::Mul
        | BuiltinOperator::Div
        | BuiltinOperator::SquaredDifference
        | BuiltinOperator::Pow
        | BuiltinOperator::Maximum
        | BuiltinOperator::Minimum => single(ops::eval_binary(code, opts, inputs)),
        BuiltinOperator::Equal
        | BuiltinOperator::NotEqual
        | BuiltinOperator::Greater
        | BuiltinOperator::GreaterEqual
        | BuiltinOperator::Less
        | BuiltinOperator::LessEqual => single(ops::eval_compare(code, inputs)),
        BuiltinOperator::Select | BuiltinOperator::SelectV2 => single(ops::eval_select(code, inputs)),
        BuiltinOperator::Relu
        | BuiltinOperator::ReluN1To1
        | BuiltinOperator::Relu6
        | BuiltinOperator::Tanh
        | BuiltinOperator::Logistic
        | BuiltinOperator::Gelu
        | BuiltinOperator::Exp
        | BuiltinOperator::Log
        | BuiltinOperator::Sqrt
        | BuiltinOperator::Rsqrt
        | BuiltinOperator::Neg
        | BuiltinOperator::Abs => single(ops::eval_unary(code, opts, inputs)),
        BuiltinOperator::Mean
        | BuiltinOperator::Sum
        | BuiltinOperator::ReduceMax
        | BuiltinOperator::ReduceMin => single(ops::eval_reduce(code, opts, inputs)),
        BuiltinOperator::Reshape => single(shape::eval_reshape(opts, inputs)),
        BuiltinOperator::Transpose => single(shape::eval_transpose(inputs)),
        BuiltinOperator::Slice => single(shape::eval_slice(inputs)),
        BuiltinOperator::StridedSlice => single(shape::eval_strided_slice(opts, inputs)),
        BuiltinOperator::Concatenation => single(shape::eval_concatenation(opts, inputs)),
        BuiltinOperator::Gather => single(shape::eval_gather(opts, inputs)),
        BuiltinOperator::Pack => single(shape::eval_pack(opts, inputs)),
        BuiltinOperator::Unpack => shape::eval_unpack(opts, inputs, out_descs.len()),
        BuiltinOperator::Split => shape::eval_split(opts, inputs, out_descs.len()),
        BuiltinOperator::SplitV => shape::eval_split_v(opts, inputs, out_descs.len()),
        BuiltinOperator::ExpandDims => single(misc::eval_expand_dims(inputs)),
        BuiltinOperator::Squeeze => single(misc::eval_squeeze(opts, inputs)),
        BuiltinOperator::Pad | BuiltinOperator::PadV2 => single(misc::eval_pad(code, inputs)),
        BuiltinOperator::Cast => single(misc::eval_cast(opts, inputs, out_descs[0])),
        BuiltinOperator::Shape => single(misc::eval_shape(opts, inputs, out_descs[0])),
        BuiltinOperator::Fill => single(misc::eval_fill(inputs)),
        BuiltinOperator::Range => single(misc::eval_range(inputs)),
        BuiltinOperator::Tile => single(misc::eval_tile(inputs)),
        BuiltinOperator::BroadcastTo => single(misc::eval_broadcast_to(inputs)),
        BuiltinOperator::ZerosLike => single(misc::eval_zeros_like(inputs)),
        other => Err(MusicCoCaError::UnsupportedOp {
            subgraph,
            op_index,
            code: other.code(),
            name: other.name().to_owned(),
            version,
        }),
    }
}

// ---------------------------------------------------------------------------
// Shared checked shape, stride, broadcast, and allocation helpers
// ---------------------------------------------------------------------------

pub(super) fn req_input<'a>(
    inputs: &'a [Option<&'a TensorValue>],
    slot: usize,
    op_name: &str,
) -> Result<&'a TensorValue, MusicCoCaError> {
    inputs
        .get(slot)
        .and_then(|x| *x)
        .ok_or_else(|| MusicCoCaError::EvalError(format!("{op_name}: missing mandatory input {slot}")))
}

pub(super) fn checked_numel(shape: &[usize]) -> Result<usize, MusicCoCaError> {
    if shape.len() > MAX_EVAL_RANK {
        return Err(MusicCoCaError::ShapeMismatch(format!(
            "tensor rank {} exceeds limit {MAX_EVAL_RANK}",
            shape.len()
        )));
    }
    let mut total = 1usize;
    for &d in shape {
        if d > MAX_EVAL_ELEMENTS {
            return Err(MusicCoCaError::ShapeMismatch(format!(
                "shape {shape:?} dim {d} exceeds cap {MAX_EVAL_ELEMENTS}"
            )));
        }
        total = total
            .checked_mul(d)
            .ok_or_else(|| MusicCoCaError::ShapeMismatch(format!("shape {shape:?} overflows element count")))?;
        if total > MAX_EVAL_ELEMENTS {
            return Err(MusicCoCaError::ShapeMismatch(format!(
                "shape {shape:?} element count {total} exceeds cap {MAX_EVAL_ELEMENTS}"
            )));
        }
    }
    Ok(total)
}

pub(super) fn check_host_bytes(bytes: u64, what: &str) -> Result<(), MusicCoCaError> {
    if bytes > 4 * 1024 * 1024 {
        host_floor::check(bytes, format!("mrt3 musiccoca {what}"))
            .map_err(MusicCoCaError::EvalError)?;
    }
    Ok(())
}

pub(super) fn normalize_axis(axis: i32, rank: usize) -> Result<usize, MusicCoCaError> {
    let r = rank as i64;
    let a = i64::from(axis);
    let norm = if a < 0 { a + r } else { a };
    if norm < 0 || norm >= r {
        return Err(MusicCoCaError::ShapeMismatch(format!("axis {axis} out of range for rank {rank}")));
    }
    Ok(norm as usize)
}

pub(super) fn strides_for(shape: &[usize]) -> Vec<usize> {
    let mut s = vec![1usize; shape.len()];
    for i in (0..shape.len().saturating_sub(1)).rev() {
        s[i] = s[i + 1].saturating_mul(shape[i + 1]);
    }
    s
}

pub(super) fn broadcast_shape(a: &[usize], b: &[usize]) -> Result<Vec<usize>, MusicCoCaError> {
    let rank = a.len().max(b.len());
    if rank > MAX_EVAL_RANK {
        return Err(MusicCoCaError::ShapeMismatch(format!("broadcast rank {rank} exceeds limit {MAX_EVAL_RANK}")));
    }
    let mut out = vec![0usize; rank];
    for i in 0..rank {
        let da = if i + a.len() >= rank { a[i + a.len() - rank] } else { 1 };
        let db = if i + b.len() >= rank { b[i + b.len() - rank] } else { 1 };
        out[i] = if da == db {
            da
        } else if da == 1 {
            db
        } else if db == 1 {
            da
        } else {
            return Err(MusicCoCaError::ShapeMismatch(format!("cannot broadcast shapes {a:?} and {b:?}")));
        };
    }
    checked_numel(&out)?;
    Ok(out)
}

pub(super) fn broadcast_strides(src_shape: &[usize], dst_shape: &[usize]) -> Vec<usize> {
    let src_s = strides_for(src_shape);
    let pad = dst_shape.len() - src_shape.len();
    let mut out = vec![0usize; dst_shape.len()];
    for i in 0..src_shape.len() {
        out[pad + i] = if src_shape[i] == 1 { 0 } else { src_s[i] };
    }
    out
}

pub(super) fn apply_activation(v: f32, act: ActivationFunction) -> Result<f32, MusicCoCaError> {
    Ok(match act {
        ActivationFunction::None => v,
        ActivationFunction::Relu => v.max(0.0),
        ActivationFunction::ReluN1To1 => v.clamp(-1.0, 1.0),
        ActivationFunction::Relu6 => v.clamp(0.0, 6.0),
        ActivationFunction::Tanh => v.tanh(),
        ActivationFunction::SignBit => {
            return Err(MusicCoCaError::EvalError("ActivationFunction::SignBit is not supported".into()));
        }
    })
}
