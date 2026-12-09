#![forbid(unsafe_code)]

//! Operator contract & option-union validation for TFLite subgraphs during preparation.

use crate::mrt3::musiccoca::flatbuf::{
    BuiltinOperator, BuiltinOptions, OperatorCode, OperatorDesc, TensorType,
};
use crate::mrt3::musiccoca::MusicCoCaError;

pub(super) fn is_supported_storage_dtype(dtype: TensorType) -> bool {
    matches!(
        dtype,
        TensorType::Float32
            | TensorType::Float16
            | TensorType::BFloat16
            | TensorType::Int32
            | TensorType::Int64
            | TensorType::Int8
            | TensorType::UInt8
            | TensorType::Bool
    )
}

pub(super) fn is_optional_input_slot(op: BuiltinOperator, slot: usize) -> bool {
    matches!(
        (op, slot),
        (BuiltinOperator::FullyConnected | BuiltinOperator::Conv2D | BuiltinOperator::DepthwiseConv2D, 2)
    )
}

pub(super) fn validate_operator_contract(
    subgraph: usize,
    op_index: usize,
    opcode: &OperatorCode,
    op: &OperatorDesc,
) -> Result<(), MusicCoCaError> {
    let code = opcode.builtin_code;
    if code == BuiltinOperator::Custom || matches!(code, BuiltinOperator::Unknown(_)) {
        return Err(MusicCoCaError::UnsupportedOp {
            subgraph,
            op_index,
            code: code.code(),
            name: opcode.custom_code.clone().unwrap_or_else(|| code.name().to_owned()),
            version: opcode.version,
        });
    }
    if opcode.version <= 0 {
        return Err(MusicCoCaError::MalformedFlatBuffer(format!(
            "subgraph {subgraph} op {op_index} ({}) has invalid version {}",
            code.name(),
            opcode.version
        )));
    }
    if op.has_custom_options || op.has_builtin_options_2 || op.has_unsupported_fields {
        return Err(MusicCoCaError::UnsupportedOp {
            subgraph,
            op_index,
            code: code.code(),
            name: format!("{}(custom/v2/mutating options)", code.name()),
            version: opcode.version,
        });
    }
    if let BuiltinOptions::Unsupported(tag) = op.builtin_options {
        return Err(MusicCoCaError::MalformedFlatBuffer(format!(
            "subgraph {subgraph} op {op_index} ({}) uses unsupported BuiltinOptions tag {tag}",
            code.name()
        )));
    }

    // Exact per-operator BuiltinOptions tag verification (no cross-op Empty tag mixing).
    let opts_ok = match (&code, &op.builtin_options) {
        (BuiltinOperator::Conv2D, BuiltinOptions::Conv2D { .. }) => true,
        (BuiltinOperator::DepthwiseConv2D, BuiltinOptions::DepthwiseConv2D { .. }) => true,
        (BuiltinOperator::AveragePool2D | BuiltinOperator::MaxPool2D, BuiltinOptions::Pool2D { .. }) => true,
        (BuiltinOperator::FullyConnected, BuiltinOptions::FullyConnected { .. }) => true,
        (BuiltinOperator::Softmax, BuiltinOptions::Softmax { .. } | BuiltinOptions::None) => true,
        (BuiltinOperator::Concatenation, BuiltinOptions::Concatenation { .. }) => true,
        (BuiltinOperator::Add, BuiltinOptions::Add { .. } | BuiltinOptions::None) => true,
        (BuiltinOperator::Sub, BuiltinOptions::Sub { .. } | BuiltinOptions::None) => true,
        (BuiltinOperator::Mul, BuiltinOptions::Mul { .. } | BuiltinOptions::None) => true,
        (BuiltinOperator::Div, BuiltinOptions::Div { .. } | BuiltinOptions::None) => true,
        (BuiltinOperator::L2Normalization, BuiltinOptions::L2Norm { .. } | BuiltinOptions::None) => true,
        (BuiltinOperator::Reshape, BuiltinOptions::Reshape { .. } | BuiltinOptions::None) => true,
        (BuiltinOperator::Gather, BuiltinOptions::Gather { .. } | BuiltinOptions::None) => true,
        (
            BuiltinOperator::Mean | BuiltinOperator::Sum | BuiltinOperator::ReduceMax | BuiltinOperator::ReduceMin,
            BuiltinOptions::Reducer { .. } | BuiltinOptions::None,
        ) => true,
        (BuiltinOperator::Squeeze, BuiltinOptions::Squeeze { .. } | BuiltinOptions::None) => true,
        (BuiltinOperator::StridedSlice, BuiltinOptions::StridedSlice { .. } | BuiltinOptions::None) => true,
        (BuiltinOperator::Split, BuiltinOptions::Split { .. }) => true,
        (BuiltinOperator::SplitV, BuiltinOptions::SplitV { .. }) => true,
        (BuiltinOperator::Cast, BuiltinOptions::Cast { .. } | BuiltinOptions::None) => true,
        (BuiltinOperator::Shape, BuiltinOptions::Shape { .. } | BuiltinOptions::None) => true,
        (BuiltinOperator::Pack, BuiltinOptions::Pack { .. }) => true,
        (BuiltinOperator::Unpack, BuiltinOptions::Unpack { .. }) => true,
        (BuiltinOperator::BatchMatMul, BuiltinOptions::BatchMatMul { .. } | BuiltinOptions::None) => true,
        (BuiltinOperator::Gelu, BuiltinOptions::Gelu { .. } | BuiltinOptions::None) => true,
        // Ops with exact dedicated empty options tables (or NONE=0):
        (BuiltinOperator::Pad, BuiltinOptions::None | BuiltinOptions::Empty(22)) => true,
        (BuiltinOperator::Transpose, BuiltinOptions::None | BuiltinOptions::Empty(26)) => true,
        (BuiltinOperator::Exp, BuiltinOptions::None | BuiltinOptions::Empty(33)) => true,
        (BuiltinOperator::Dequantize, BuiltinOptions::None | BuiltinOptions::Empty(38)) => true,
        (BuiltinOperator::Maximum | BuiltinOperator::Minimum, BuiltinOptions::None | BuiltinOptions::Empty(39)) => true,
        (BuiltinOperator::Less, BuiltinOptions::None | BuiltinOptions::Empty(41)) => true,
        (BuiltinOperator::Neg, BuiltinOptions::None | BuiltinOptions::Empty(42)) => true,
        (BuiltinOperator::PadV2, BuiltinOptions::None | BuiltinOptions::Empty(43)) => true,
        (BuiltinOperator::Greater, BuiltinOptions::None | BuiltinOptions::Empty(44)) => true,
        (BuiltinOperator::GreaterEqual, BuiltinOptions::None | BuiltinOptions::Empty(45)) => true,
        (BuiltinOperator::LessEqual, BuiltinOptions::None | BuiltinOptions::Empty(46)) => true,
        (BuiltinOperator::Select, BuiltinOptions::None | BuiltinOptions::Empty(47)) => true,
        (BuiltinOperator::Slice, BuiltinOptions::None | BuiltinOptions::Empty(48)) => true,
        (BuiltinOperator::Tile, BuiltinOptions::None | BuiltinOptions::Empty(51)) => true,
        (BuiltinOperator::ExpandDims, BuiltinOptions::None | BuiltinOptions::Empty(52)) => true,
        (BuiltinOperator::Equal, BuiltinOptions::None | BuiltinOptions::Empty(53)) => true,
        (BuiltinOperator::NotEqual, BuiltinOptions::None | BuiltinOptions::Empty(54)) => true,
        (BuiltinOperator::Pow, BuiltinOptions::None | BuiltinOptions::Empty(56)) => true,
        (BuiltinOperator::ZerosLike, BuiltinOptions::None | BuiltinOptions::Empty(67)) => true,
        (BuiltinOperator::Fill, BuiltinOptions::None | BuiltinOptions::Empty(68)) => true,
        (BuiltinOperator::Range, BuiltinOptions::None | BuiltinOptions::Empty(73)) => true,
        (BuiltinOperator::SquaredDifference, BuiltinOptions::None | BuiltinOptions::Empty(76)) => true,
        (BuiltinOperator::Abs, BuiltinOptions::None | BuiltinOptions::Empty(78)) => true,
        (BuiltinOperator::Quantize, BuiltinOptions::None | BuiltinOptions::Empty(89)) => true,
        (BuiltinOperator::SelectV2, BuiltinOptions::None | BuiltinOptions::Empty(98)) => true,
        (BuiltinOperator::BroadcastTo, BuiltinOptions::None | BuiltinOptions::Empty(104)) => true,
        // Ops with no dedicated options table in TF schema.fbs:
        (
            BuiltinOperator::Relu
            | BuiltinOperator::ReluN1To1
            | BuiltinOperator::Relu6
            | BuiltinOperator::Tanh
            | BuiltinOperator::Logistic
            | BuiltinOperator::Log
            | BuiltinOperator::Sqrt
            | BuiltinOperator::Rsqrt,
            BuiltinOptions::None,
        ) => true,
        _ => false,
    };
    if !opts_ok {
        return Err(MusicCoCaError::MalformedFlatBuffer(format!(
            "subgraph {subgraph} op {op_index} ({}) has mismatched options tag {}",
            code.name(),
            op.builtin_options_tag
        )));
    }

    // Validate output arity against multi-output options at prepare time (prevents DoS before dispatch).
    let expected_outputs = match (&code, &op.builtin_options) {
        (BuiltinOperator::Split, BuiltinOptions::Split { num_splits })
        | (BuiltinOperator::SplitV, BuiltinOptions::SplitV { num_splits }) => {
            usize::try_from(*num_splits).ok().filter(|&n| n > 0)
        }
        (BuiltinOperator::Unpack, BuiltinOptions::Unpack { num, .. }) => {
            usize::try_from(*num).ok().filter(|&n| n > 0)
        }
        _ => Some(1),
    };
    if Some(op.outputs.len()) != expected_outputs {
        return Err(MusicCoCaError::MalformedFlatBuffer(format!(
            "subgraph {subgraph} op {op_index} ({}) has {} outputs, expected {:?}",
            code.name(),
            op.outputs.len(),
            expected_outputs
        )));
    }
    Ok(())
}
