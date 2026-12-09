#![forbid(unsafe_code)]

//! TensorFlow Lite v3 (`schema.fbs`, TF 2.18-era) data types, verified `BuiltinOperator`
//! discriminants, and `BuiltinOptions` representations.

use super::super::MusicCoCaError;

/// TFLite v3 file identifier at bytes `4..8`.
pub const TFLITE_FILE_IDENTIFIER: &[u8; 4] = b"TFL3";
pub const TFLITE_SCHEMA_VERSION: u32 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(i8)]
pub enum TensorType {
    Float32 = 0,
    Float16 = 1,
    Int32 = 2,
    UInt8 = 3,
    Int64 = 4,
    String = 5,
    Bool = 6,
    Int16 = 7,
    Complex64 = 8,
    Int8 = 9,
    Float64 = 10,
    Complex128 = 11,
    UInt64 = 12,
    Resource = 13,
    Variant = 14,
    UInt32 = 15,
    UInt16 = 16,
    Int4 = 17,
    BFloat16 = 18,
}

impl TensorType {
    pub fn from_i8(v: i8) -> Result<Self, MusicCoCaError> {
        Ok(match v {
            0 => Self::Float32,
            1 => Self::Float16,
            2 => Self::Int32,
            3 => Self::UInt8,
            4 => Self::Int64,
            5 => Self::String,
            6 => Self::Bool,
            7 => Self::Int16,
            8 => Self::Complex64,
            9 => Self::Int8,
            10 => Self::Float64,
            11 => Self::Complex128,
            12 => Self::UInt64,
            13 => Self::Resource,
            14 => Self::Variant,
            15 => Self::UInt32,
            16 => Self::UInt16,
            17 => Self::Int4,
            18 => Self::BFloat16,
            other => {
                return Err(MusicCoCaError::MalformedFlatBuffer(format!(
                    "unknown TensorType discriminant {other}"
                )));
            }
        })
    }

    pub fn byte_size(self) -> Option<usize> {
        Some(match self {
            Self::Float32 | Self::Int32 | Self::UInt32 => 4,
            Self::Float16 | Self::Int16 | Self::UInt16 | Self::BFloat16 => 2,
            Self::Int64 | Self::UInt64 | Self::Float64 | Self::Complex64 => 8,
            Self::Complex128 => 16,
            Self::UInt8 | Self::Int8 | Self::Bool => 1,
            Self::String | Self::Resource | Self::Variant | Self::Int4 => return None,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i8)]
pub enum Padding {
    Same = 0,
    Valid = 1,
}

impl Padding {
    pub(super) fn from_i8(v: i8) -> Result<Self, MusicCoCaError> {
        match v {
            0 => Ok(Self::Same),
            1 => Ok(Self::Valid),
            other => Err(MusicCoCaError::MalformedFlatBuffer(format!(
                "invalid Padding enum value {other}"
            ))),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i8)]
pub enum ActivationFunction {
    None = 0,
    Relu = 1,
    ReluN1To1 = 2,
    Relu6 = 3,
    Tanh = 4,
    SignBit = 5,
}

impl ActivationFunction {
    pub(super) fn from_i8(v: i8) -> Result<Self, MusicCoCaError> {
        match v {
            0 => Ok(Self::None),
            1 => Ok(Self::Relu),
            2 => Ok(Self::ReluN1To1),
            3 => Ok(Self::Relu6),
            4 => Ok(Self::Tanh),
            5 => Ok(Self::SignBit),
            other => Err(MusicCoCaError::MalformedFlatBuffer(format!(
                "invalid ActivationFunctionType value {other}"
            ))),
        }
    }
}

/// Verified TFLite v3 `BuiltinOperator` numeric discriminants (TF 2.18 `schema.fbs`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BuiltinOperator {
    Add,
    AveragePool2D,
    Concatenation,
    Conv2D,
    DepthwiseConv2D,
    Dequantize,
    FullyConnected,
    L2Normalization,
    Logistic,
    MaxPool2D,
    Mul,
    Relu,
    ReluN1To1,
    Relu6,
    Reshape,
    Softmax,
    Tanh,
    Custom,
    Pad,
    Gather,
    Transpose,
    Mean,
    Sub,
    Div,
    Squeeze,
    StridedSlice,
    Exp,
    Split,
    Cast,
    Maximum,
    Minimum,
    Less,
    Neg,
    PadV2,
    Greater,
    GreaterEqual,
    LessEqual,
    Select,
    Slice,
    Tile,
    ExpandDims,
    Equal,
    NotEqual,
    Log,
    Sum,
    Sqrt,
    Rsqrt,
    Shape,
    Pow,
    ReduceMax,
    Pack,
    Unpack,
    ReduceMin,
    ZerosLike,
    Fill,
    Range,
    SquaredDifference,
    Abs,
    SplitV,
    Quantize,
    SelectV2,
    BatchMatMul,
    BroadcastTo,
    Gelu,
    Unknown(i32),
}

const OP_TABLE: &[(i32, BuiltinOperator, &str)] = &[
    (0, BuiltinOperator::Add, "ADD"),
    (1, BuiltinOperator::AveragePool2D, "AVERAGE_POOL_2D"),
    (2, BuiltinOperator::Concatenation, "CONCATENATION"),
    (3, BuiltinOperator::Conv2D, "CONV_2D"),
    (4, BuiltinOperator::DepthwiseConv2D, "DEPTHWISE_CONV_2D"),
    (6, BuiltinOperator::Dequantize, "DEQUANTIZE"),
    (9, BuiltinOperator::FullyConnected, "FULLY_CONNECTED"),
    (11, BuiltinOperator::L2Normalization, "L2_NORMALIZATION"),
    (14, BuiltinOperator::Logistic, "LOGISTIC"),
    (17, BuiltinOperator::MaxPool2D, "MAX_POOL_2D"),
    (18, BuiltinOperator::Mul, "MUL"),
    (19, BuiltinOperator::Relu, "RELU"),
    (20, BuiltinOperator::ReluN1To1, "RELU_N1_TO_1"),
    (21, BuiltinOperator::Relu6, "RELU6"),
    (22, BuiltinOperator::Reshape, "RESHAPE"),
    (25, BuiltinOperator::Softmax, "SOFTMAX"),
    (28, BuiltinOperator::Tanh, "TANH"),
    (32, BuiltinOperator::Custom, "CUSTOM"),
    (34, BuiltinOperator::Pad, "PAD"),
    (36, BuiltinOperator::Gather, "GATHER"),
    (39, BuiltinOperator::Transpose, "TRANSPOSE"),
    (40, BuiltinOperator::Mean, "MEAN"),
    (41, BuiltinOperator::Sub, "SUB"),
    (42, BuiltinOperator::Div, "DIV"),
    (43, BuiltinOperator::Squeeze, "SQUEEZE"),
    (45, BuiltinOperator::StridedSlice, "STRIDED_SLICE"),
    (47, BuiltinOperator::Exp, "EXP"),
    (49, BuiltinOperator::Split, "SPLIT"),
    (53, BuiltinOperator::Cast, "CAST"),
    (55, BuiltinOperator::Maximum, "MAXIMUM"),
    (57, BuiltinOperator::Minimum, "MINIMUM"),
    (58, BuiltinOperator::Less, "LESS"),
    (59, BuiltinOperator::Neg, "NEG"),
    (60, BuiltinOperator::PadV2, "PADV2"),
    (61, BuiltinOperator::Greater, "GREATER"),
    (62, BuiltinOperator::GreaterEqual, "GREATER_EQUAL"),
    (63, BuiltinOperator::LessEqual, "LESS_EQUAL"),
    (64, BuiltinOperator::Select, "SELECT"),
    (65, BuiltinOperator::Slice, "SLICE"),
    (69, BuiltinOperator::Tile, "TILE"),
    (70, BuiltinOperator::ExpandDims, "EXPAND_DIMS"),
    (71, BuiltinOperator::Equal, "EQUAL"),
    (72, BuiltinOperator::NotEqual, "NOT_EQUAL"),
    (73, BuiltinOperator::Log, "LOG"),
    (74, BuiltinOperator::Sum, "SUM"),
    (75, BuiltinOperator::Sqrt, "SQRT"),
    (76, BuiltinOperator::Rsqrt, "RSQRT"),
    (77, BuiltinOperator::Shape, "SHAPE"),
    (78, BuiltinOperator::Pow, "POW"),
    (82, BuiltinOperator::ReduceMax, "REDUCE_MAX"),
    (83, BuiltinOperator::Pack, "PACK"),
    (88, BuiltinOperator::Unpack, "UNPACK"),
    (89, BuiltinOperator::ReduceMin, "REDUCE_MIN"),
    (93, BuiltinOperator::ZerosLike, "ZEROS_LIKE"),
    (94, BuiltinOperator::Fill, "FILL"),
    (96, BuiltinOperator::Range, "RANGE"),
    (99, BuiltinOperator::SquaredDifference, "SQUARED_DIFFERENCE"),
    (101, BuiltinOperator::Abs, "ABS"),
    (102, BuiltinOperator::SplitV, "SPLIT_V"),
    (114, BuiltinOperator::Quantize, "QUANTIZE"),
    (123, BuiltinOperator::SelectV2, "SELECT_V2"),
    (126, BuiltinOperator::BatchMatMul, "BATCH_MATMUL"),
    (130, BuiltinOperator::BroadcastTo, "BROADCAST_TO"),
    (150, BuiltinOperator::Gelu, "GELU"),
];

impl BuiltinOperator {
    pub fn from_code(code: i32) -> Self {
        OP_TABLE
            .iter()
            .find(|(c, _, _)| *c == code)
            .map_or(Self::Unknown(code), |(_, op, _)| *op)
    }

    pub fn code(self) -> i32 {
        match self {
            Self::Unknown(c) => c,
            other => OP_TABLE
                .iter()
                .find(|(_, op, _)| *op == other)
                .map_or(-1, |(c, _, _)| *c),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Unknown(_) => "UNKNOWN",
            other => OP_TABLE
                .iter()
                .find(|(_, op, _)| *op == other)
                .map_or("UNKNOWN", |(_, _, n)| *n),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum BuiltinOptions {
    None,
    Conv2D {
        padding: Padding,
        stride_w: i32,
        stride_h: i32,
        fused_activation: ActivationFunction,
        dilation_w_factor: i32,
        dilation_h_factor: i32,
    },
    DepthwiseConv2D {
        padding: Padding,
        stride_w: i32,
        stride_h: i32,
        depth_multiplier: i32,
        fused_activation: ActivationFunction,
        dilation_w_factor: i32,
        dilation_h_factor: i32,
    },
    Pool2D {
        padding: Padding,
        stride_w: i32,
        stride_h: i32,
        filter_width: i32,
        filter_height: i32,
        fused_activation: ActivationFunction,
    },
    FullyConnected {
        fused_activation: ActivationFunction,
        weights_format: i8,
        keep_num_dims: bool,
        asymmetric_quantize_inputs: bool,
    },
    Softmax { beta: f32 },
    Concatenation { axis: i32, fused_activation: ActivationFunction },
    Add { fused_activation: ActivationFunction },
    L2Norm { fused_activation: ActivationFunction },
    Reshape { new_shape: Vec<i32> },
    Mul { fused_activation: ActivationFunction },
    Gather { axis: i32, batch_dims: i32 },
    Reducer { keep_dims: bool },
    Sub { fused_activation: ActivationFunction },
    Div { fused_activation: ActivationFunction },
    Squeeze { squeeze_dims: Vec<i32> },
    StridedSlice {
        begin_mask: i32,
        end_mask: i32,
        ellipsis_mask: i32,
        new_axis_mask: i32,
        shrink_axis_mask: i32,
        offset: bool,
    },
    Split { num_splits: i32 },
    Cast { in_data_type: Option<TensorType>, out_data_type: Option<TensorType> },
    Shape { out_type: Option<TensorType> },
    Pack { values_count: i32, axis: i32 },
    Unpack { num: i32, axis: i32 },
    SplitV { num_splits: i32 },
    BatchMatMul { adj_x: bool, adj_y: bool, asymmetric_quantize_inputs: bool },
    Gelu { approximate: bool },
    Empty(u8),
    Unsupported(u8),
}

#[derive(Clone, Debug, PartialEq)]
pub struct QuantizationParameters {
    pub scale: Vec<f32>,
    pub zero_point: Vec<i64>,
    pub quantized_dimension: i32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct OperatorCode {
    pub builtin_code: BuiltinOperator,
    pub custom_code: Option<String>,
    pub version: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BufferRange {
    Empty,
    Slice { start: usize, end: usize },
}

#[derive(Clone, Debug, PartialEq)]
pub struct TensorDesc {
    pub shape: Vec<usize>,
    pub shape_signature: Vec<i32>,
    pub dtype: TensorType,
    pub buffer: usize,
    pub name: String,
    pub quantization: Option<QuantizationParameters>,
    pub is_variable: bool,
    pub has_sparsity: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct OperatorDesc {
    pub opcode_index: usize,
    pub inputs: Vec<i32>,
    pub outputs: Vec<i32>,
    pub builtin_options_tag: u8,
    pub builtin_options: BuiltinOptions,
    pub has_custom_options: bool,
    pub has_builtin_options_2: bool,
    pub has_unsupported_fields: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SubGraphDesc {
    pub name: String,
    pub tensors: Vec<TensorDesc>,
    pub inputs: Vec<usize>,
    pub outputs: Vec<usize>,
    pub operators: Vec<OperatorDesc>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TensorMapEntry {
    pub name: String,
    pub tensor_index: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignatureDef {
    pub signature_key: String,
    pub subgraph_index: usize,
    pub inputs: Vec<TensorMapEntry>,
    pub outputs: Vec<TensorMapEntry>,
}
