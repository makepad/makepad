//! Core ML specification 7, MIL program version 1 (CoreML6 opset).
//! Wire format reference: <https://apple.github.io/coremltools/mlmodel/Format/MIL.html>
#![forbid(unsafe_code)]

use crate::wire::Message;
use makepad_ai_accel::{AccelError, AccelResult, Attention, ConvAxis, NeuralGraph, Op, Precision, PrecisionPolicy,
    StorageEncoding, TensorSpec, UnsupportedReason, Weights};
use std::{fs, io, path::Path};

const MANIFEST: &str = r#"{
    "fileFormatVersion": "1.0.0",
    "itemInfoEntries": {
        "876FD5B4-C084-42F4-A160-B23D0FD601AB": {
            "author": "com.apple.CoreML", "description": "CoreML Model Specification",
            "name": "model.mlmodel", "path": "com.apple.CoreML/model.mlmodel"
        },
        "62E6A875-E85B-4A26-8146-98D476FBE6CD": {
            "author": "com.apple.CoreML", "description": "CoreML Model Weights",
            "name": "weights", "path": "com.apple.CoreML/weights"
        }
    },
    "rootModelIdentifier": "876FD5B4-C084-42F4-A160-B23D0FD601AB"
}"#;

/// A self-contained, relocatable .mlpackage. No SDK or device is needed to emit it.
pub struct Package {
    pub model: Vec<u8>,
    pub weights: Vec<u8>,
}

/// Optional pointwise transforms for output features. The shared IR's Gelu
/// always means tanh approximation. Exact GELU must be requested explicitly.
#[derive(Clone, Copy, Debug, Default)]
pub enum OutputOp {
    #[default]
    Identity,
    Scale(f32),
    LeakyRelu(f32),
    Clamp { min: f32, max: f32 },
    ExactGelu,
}

impl OutputOp {
    pub(crate) fn parameters(self) -> AccelResult<[u32; 3]> {
        Ok(match self {
            Self::Identity => [0, 0, 0],
            Self::Scale(a) if a.is_finite() => [1, a.to_bits(), 0],
            Self::LeakyRelu(a) if a.is_finite() => [2, a.to_bits(), 0],
            Self::Clamp { min, max } if min.is_finite() && max.is_finite() && min <= max =>
                [3, min.to_bits(), max.to_bits()],
            Self::ExactGelu => [4, 0, 0],
            _ => return Err(AccelError::InvalidResource),
        })
    }
}

impl Package {
    /// The caller supplies a fresh directory name with an .mlpackage extension.
    pub fn write(&self, path: &Path) -> io::Result<()> {
        fs::create_dir(path)?;
        let data = path.join("Data/com.apple.CoreML");
        fs::create_dir_all(data.join("weights"))?;
        fs::write(data.join("weights/weight.bin"), &self.weights)?;
        fs::write(data.join("model.mlmodel"), &self.model)?;
        fs::write(path.join("Manifest.json"), MANIFEST)
    }
}

const STRING: u64 = 2;
const F16: u64 = 10;
const F32: u64 = 11;
const I32: u64 = 23;

// MIL float16 immediates use little-endian bytes. Round the retained
// significand to nearest, breaking ties towards an even low bit.
fn half(value: f32) -> u16 {
    let bits = value.to_bits();
    let sign = (bits >> 16) as u16 & 0x8000;
    let exp = ((bits >> 23) & 255) as i32 - 127;
    if exp < -25 { return sign }
    if exp > 15 { return sign | 0x7c00 | if value.is_nan() { 0x200 } else { 0 } }
    let sig = (bits & 0x7fffff) | 0x800000;
    let shift = 13 + (-14 - exp).max(0);
    let rounded = (sig + (1 << (shift - 1)) - 1 + ((sig >> shift) & 1)) >> shift;
    sign | ((((exp + 14).max(0) as u16) << 10) + rounded as u16)
}

fn tensor_type(msg: &mut Message, dtype: u64, shape: &[usize]) {
    msg.field(1, |tensor| {
        tensor.number(1, dtype);
        tensor.number(2, shape.len() as u64);
        for &dim in shape {
            tensor.field(3, |axis| axis.field(1, |size| size.number(1, dim as u64)));
        }
    });
}

fn named(msg: &mut Message, name: &str, dtype: u64, shape: &[usize]) {
    msg.string(1, name);
    msg.field(2, |ty| tensor_type(ty, dtype, shape));
}

fn feature(msg: &mut Message, name: &str, dtype: u64, shape: &[usize]) {
    msg.string(1, name);
    msg.field(3, |ty| ty.field(5, |array| {
        for &dim in shape { array.number(1, dim as u64) }
        array.number(2, if dtype == F16 { 0x10010 } else { 0x10020 });
    }));
}

fn immediate(msg: &mut Message, dtype: u64, shape: &[usize], field: u64, bytes: &[u8]) {
    msg.field(2, |ty| tensor_type(ty, dtype, shape));
    msg.field(3, |value| value.field(1, |tensor| {
        tensor.field(field, |values| values.bytes(1, bytes));
    }));
}

fn operation(msg: &mut Message, op: &str, name: &str, dtype: u64, shape: &[usize]) {
    msg.string(1, op);
    msg.field(3, |out| named(out, name, dtype, shape));
    msg.entry(5, "name", |v| immediate(v, STRING, &[], 4, name.as_bytes()));
}

#[derive(Clone, Copy)]
struct Var(usize);

impl Var {
    fn name(self) -> String { format!("v{}", self.0) }
}

struct Builder {
    block: Message,
    blob: Vec<u8>,
    next: usize,
    dtype: u64,
}

impl Builder {
    fn var(&mut self) -> Var {
        let v = Var(self.next);
        self.next += 1;
        v
    }

    fn constant(&mut self, dtype: u64, shape: &[usize], value: impl FnOnce(&mut Message)) -> Var {
        let v = self.var();
        self.block.field(3, |op| {
            operation(op, "const", &v.name(), dtype, shape);
            op.entry(5, "val", value);
        });
        v
    }

    fn string(&mut self, s: &str) -> Var {
        self.constant(STRING, &[], |v| immediate(v, STRING, &[], 4, s.as_bytes()))
    }

    fn boolean(&mut self, value: bool) -> Var {
        self.constant(1, &[], |v| immediate(v, 1, &[], 3, &[value as u8]))
    }

    fn float(&mut self, value: f32) -> Var {
        if self.dtype == F16 {
            self.constant(F16, &[], |v| immediate(v, F16, &[], 7, &half(value).to_le_bytes()))
        } else {
            self.constant(F32, &[], |v| immediate(v, F32, &[], 1, &value.to_le_bytes()))
        }
    }

    fn ints(&mut self, numbers: &[usize], scalar: bool) -> AccelResult<Var> {
        let mut packed = Message::default();
        for &n in numbers {
            let n = i32::try_from(n).map_err(|_| AccelError::Unsupported(UnsupportedReason::Shape))?;
            packed.varint(n as u64);
        }
        let dims = [numbers.len()];
        let shape = if scalar { &[][..] } else { &dims[..] };
        Ok(self.constant(I32, shape, |v| immediate(v, I32, shape, 2, &packed.0)))
    }

    // Blob v2 records begin at 64-byte boundaries. References point to the
    // metadata record, which in turn contains the absolute payload offset.
    fn weight(&mut self, shape: &[usize], bytes: &[u8]) -> AccelResult<Var> {
        let offset = self.blob.len().next_multiple_of(64);
        self.blob.try_reserve(offset - self.blob.len() + 64 + bytes.len())
            .map_err(|_| AccelError::Overflow)?;
        self.blob.resize(offset + 64, 0);
        let header = &mut self.blob[offset..];
        header[..4].copy_from_slice(&0xdead_beefu32.to_le_bytes());
        let kind = if self.dtype == F16 { 1u32 } else { 2u32 };
        header[4..8].copy_from_slice(&kind.to_le_bytes());
        header[8..16].copy_from_slice(&(bytes.len() as u64).to_le_bytes());
        header[16..24].copy_from_slice(&((offset + 64) as u64).to_le_bytes());
        self.blob.extend_from_slice(bytes);
        let dtype = self.dtype;
        Ok(self.constant(dtype, shape, |v| {
            v.field(2, |ty| tensor_type(ty, dtype, shape));
            v.field(5, |blob| {
                blob.string(1, "@model_path/weights/weight.bin");
                blob.number(2, offset as u64);
            });
        }))
    }

    fn write_op(&mut self, name: &str, kind: &str, inputs: &[(&str, Var)], dtype: u64, shape: &[usize]) {
        self.block.field(3, |op| {
            operation(op, kind, name, dtype, shape);
            for group in inputs.chunk_by(|a, b| a.0 == b.0) {
                op.entry(2, group[0].0, |a| {
                    for &(_, arg) in group { a.field(1, |b| b.string(1, &arg.name())) }
                });
            }
        });
    }

    fn typed(&mut self, kind: &str, inputs: &[(&str, Var)], dtype: u64, shape: &[usize]) -> Var {
        let output = self.var();
        self.write_op(&output.name(), kind, inputs, dtype, shape);
        output
    }

    fn op(&mut self, kind: &str, args: &[(&str, Var)], shape: &[usize]) -> Var {
        self.typed(kind, args, self.dtype, shape)
    }

    fn transpose(&mut self, x: Var, shape: &[usize], axes: &[usize]) -> AccelResult<Var> {
        let perm = self.ints(axes, false)?;
        let out: Vec<_> = axes.iter().map(|&axis| shape[axis]).collect();
        Ok(self.op("transpose", &[("x", x), ("perm", perm)], &out))
    }

    fn conv(&mut self, args: &[Var], shapes: &[&[usize]], out: &[usize],
        axes: &[ConvAxis], groups: usize) -> AccelResult<Var> {
        // Both activations and filters have their channels last in NeuralGraph.
        let (to_first, to_last): (&[usize], &[usize]) = match axes.len() {
            1 => (&[0, 2, 1], &[0, 2, 1]),
            _ => (&[0, 3, 1, 2], &[0, 2, 3, 1]),
        };
        let x = self.transpose(args[0], shapes[0], to_first)?;
        let w = self.transpose(args[1], shapes[1], to_first)?;
        let mut params = vec![
            ("x", x), ("weight", w), ("groups", self.ints(&[groups], true)?),
            ("pad_type", self.string("custom")),
            ("pad", self.ints(&axes.iter().flat_map(|a| [a.pad_before, a.pad_after]).collect::<Vec<_>>(), false)?),
            ("strides", self.ints(&axes.iter().map(|a| a.stride).collect::<Vec<_>>(), false)?),
            ("dilations", self.ints(&axes.iter().map(|a| a.dilation).collect::<Vec<_>>(), false)?),
        ];
        if let Some(&bias) = args.get(2) { params.push(("bias", bias)) }
        let shape: Vec<_> = to_first.iter().map(|&i| out[i]).collect();
        let y = self.op("conv", &params, &shape);
        self.transpose(y, &shape, to_last)
    }

    fn reshape(&mut self, x: Var, shape: &[usize]) -> AccelResult<Var> {
        let dims = self.ints(shape, false)?;
        Ok(self.op("reshape", &[("x", x), ("shape", dims)], shape))
    }

    fn binary(&mut self, op: &str, x: Var, y: Var, shape: &[usize]) -> Var {
        self.op(op, &[("x", x), ("y", y)], shape)
    }

    fn matmul(&mut self, x: Var, y: Var, transpose_y: bool, shape: &[usize]) -> Var {
        let tx = self.boolean(false);
        let ty = self.boolean(transpose_y);
        self.op("matmul", &[("x", x), ("y", y), ("transpose_x", tx), ("transpose_y", ty)], shape)
    }

    fn softmax(&mut self, x: Var, shape: &[usize]) -> AccelResult<Var> {
        let axis = self.ints(&[shape.len() - 1], true)?;
        Ok(self.op("softmax", &[("x", x), ("axis", axis)], shape))
    }

    fn norm(&mut self, args: &[Var], shape: &[usize], epsilon: f32, center: bool) -> AccelResult<Var> {
        if self.dtype == F16 && !(1..0x7c00).contains(&half(epsilon)) {
            return Err(AccelError::Unsupported(UnsupportedReason::Precision));
        }
        let mut row = shape.to_vec();
        let last = shape.len() - 1;
        row[last] = 1;
        let axes = self.ints(&[last], false)?;
        let keep = self.boolean(true);
        let mean = |b: &mut Self, x| b.op("reduce_mean", &[("x", x), ("axes", axes), ("keep_dims", keep)], &row);
        let mut x = args[0];
        if center {
            let mu = mean(self, x);
            x = self.binary("sub", x, mu, shape);
        }
        let square = self.binary("mul", x, x, shape);
        let variance = mean(self, square);
        let eps = self.float(epsilon);
        let scale = self.op("rsqrt", &[("x", variance), ("epsilon", eps)], &row);
        let mut y = self.binary("mul", x, scale, shape);
        if let Some(&gamma) = args.get(1) { y = self.binary("mul", y, gamma, shape) }
        if let Some(&beta) = args.get(2) { y = self.binary("add", y, beta, shape) }
        Ok(y)
    }

    fn attention(&mut self, args: &[Var], shapes: &[&[usize]], mask: Attention) -> AccelResult<Var> {
        if mask.padding_mask || mask.valid_lengths {
            return Err(AccelError::Unsupported(UnsupportedReason::Operation));
        }
        let [batch, q, width] = *shapes[0] else { return Err(AccelError::InvalidShape) };
        let k = shapes[1][1];
        let h = mask.heads;
        let d = width / h;
        let split = |b: &mut Self, i: usize| {
            let dims = [batch, shapes[i][1], h, d];
            let x = b.reshape(args[i], &dims)?;
            b.transpose(x, &dims, &[0, 2, 1, 3])
        };
        let scores = [batch, h, q, k];
        TensorSpec::dense(scores, StorageEncoding::F32)?;
        let query = split(self, 0)?;
        let key = split(self, 1)?;
        let value = split(self, 2)?;
        let dots = self.matmul(query, key, true, &scores);
        let scale = self.float(1.0 / (d as f32).sqrt());
        let mut logits = self.binary("mul", dots, scale, &scores);
        if mask.causal {
            // Compare broadcast row/column indices. The package stays O(Q+K).
            let rows = self.ints(&(0..q).collect::<Vec<_>>(), false)?;
            let cols = self.ints(&(0..k).collect::<Vec<_>>(), false)?;
            let dims = self.ints(&[q, 1], false)?;
            let row = self.typed("reshape", &[("x", rows), ("shape", dims)], I32, &[q, 1]);
            let keep = self.typed("greater_equal", &[("x", row), ("y", cols)], 1, &[q, k]);
            let neg_inf = self.float(f32::NEG_INFINITY);
            logits = self.op("select", &[("cond", keep), ("a", logits), ("b", neg_inf)], &scores);
        }
        let probs = self.softmax(logits, &scores)?;
        let heads = [batch, h, q, d];
        let result = self.matmul(probs, value, false, &heads);
        let merged = self.transpose(result, &heads, &[0, 2, 1, 3])?;
        self.reshape(merged, shapes[0])
    }

    fn export(&mut self, name: &str, x: Var, shape: &[usize], op: OutputOp, consumed: bool) {
        let mut args = vec![("x", x)];
        let kind = match op {
            // A bare identity can disappear when a projection fuses with
            // its bias consumer, leaving the pre-bias output unwritten.
            OutputOp::Identity if consumed => {
                args.extend([("alpha", self.float(1.0)), ("beta", self.float(0.0))]);
                "linear_activation"
            }
            OutputOp::Identity => "identity",
            OutputOp::Scale(factor) => {
                args.push(("y", self.float(factor)));
                "mul"
            }
            OutputOp::LeakyRelu(slope) => {
                args.push(("alpha", self.float(slope)));
                "leaky_relu"
            }
            OutputOp::Clamp { min, max } => {
                args.extend([("alpha", self.float(min)), ("beta", self.float(max))]);
                "clip"
            }
            OutputOp::ExactGelu => {
                args.push(("mode", self.string("EXACT")));
                "gelu"
            }
        };
        self.write_op(name, kind, &args, self.dtype, shape);
    }

    fn lower(&mut self, op: &Op, args: &[Var], shapes: &[&[usize]], out: &[usize], fixed: bool) -> AccelResult<Var> {
        use Op::*;
        let x = args[0];
        Ok(match op {
            Conv1d { axis, groups } => self.conv(args, shapes, out, &[*axis], *groups)?,
            Conv2d { axes, groups } => self.conv(args, shapes, out, axes, *groups)?,
            Conv1x1 if fixed && (2..=3).contains(&out.len()) => {
                let mut params = vec![("x", x), ("weight", args[1])];
                if let Some(&bias) = args.get(2) { params.push(("bias", bias)) }
                self.op("linear", &params, out)
            }
            MatMul | Conv1x1 => {
                let y = self.matmul(x, args[1], matches!(op, Conv1x1), out);
                if let Some(&bias) = args.get(2) { self.binary("add", y, bias, out) } else { y }
            }
            Add | BiasAdd => self.binary("add", x, args[1], out),
            Mul => self.binary("mul", x, args[1], out),
            Sub => self.binary("sub", x, args[1], out),
            Silu => self.op("silu", &[("x", x)], out),
            Relu => self.op("relu", &[("x", x)], out),
            Sigmoid => self.op("sigmoid", &[("x", x)], out),
            Tanh => self.op("tanh", &[("x", x)], out),
            Gelu => {
                let mode = self.string("TANH_APPROXIMATION");
                self.op("gelu", &[("x", x), ("mode", mode)], out)
            }
            LayerNorm { epsilon } => self.norm(args, out, *epsilon, true)?,
            RmsNorm { epsilon } => self.norm(args, out, *epsilon, false)?,
            Softmax => self.softmax(x, out)?,
            Attention(mask) => self.attention(args, shapes, *mask)?,
            Reshape(dims) => self.reshape(x, dims)?,
            Transpose(axes) => self.transpose(x, shapes[0], axes)?,
            Slice { axis, start, end } => {
                let mut begin = vec![0; out.len()];
                let mut stop = out.to_vec();
                begin[*axis] = *start;
                stop[*axis] = *end;
                let begin = self.ints(&begin, false)?;
                let end = self.ints(&stop, false)?;
                self.op("slice_by_index", &[("x", x), ("begin", begin), ("end", end)], out)
            }
            Concat { axis } => {
                let axis = self.ints(&[*axis], true)?;
                let interleave = self.boolean(false);
                let mut params: Vec<_> = args.iter().map(|&v| ("values", v)).collect();
                params.extend([("axis", axis), ("interleave", interleave)]);
                self.op("concat", &params, out)
            }
            Cast(_) => self.op("identity", &[("x", x)], out), // validation enforces homogeneous types
            StateRead(_) | StateWrite(_) => return Err(AccelError::Unsupported(UnsupportedReason::Operation)),
        })
    }
}

pub(crate) fn validate_tensor(spec: &TensorSpec) -> AccelResult<usize> {
    if !matches!(spec.encoding, StorageEncoding::F32 | StorageEncoding::F16) {
        return Err(AccelError::Unsupported(UnsupportedReason::Precision));
    }
    let bytes = spec.required_bytes()?;
    if bytes > isize::MAX as usize || spec.shape.len() > 5 || spec.shape.iter().any(|&d| d > i32::MAX as usize) {
        return Err(AccelError::Unsupported(UnsupportedReason::Shape));
    }
    if *spec != TensorSpec::dense(&spec.shape[..], spec.encoding)? {
        return Err(AccelError::Unsupported(UnsupportedReason::Layout));
    }
    Ok(bytes)
}

pub fn emit(graph: &NeuralGraph, weights: &Weights) -> AccelResult<Package> {
    emit_with_outputs(graph, weights, &[])
}

/// Supply one transform per graph output, or an empty slice to export unchanged.
pub fn emit_with_outputs(graph: &NeuralGraph, weights: &Weights, outputs: &[OutputOp]) -> AccelResult<Package> {
    if !outputs.is_empty() && outputs.len() != graph.outputs.len() { return Err(AccelError::InvalidShape) }
    for op in outputs { op.parameters()?; }
    let specs = graph.infer()?;
    weights.validate(&graph.weights)?;
    if !graph.states.is_empty() { return Err(AccelError::Unsupported(UnsupportedReason::Operation)) }
    if graph.inputs.is_empty() { return Err(AccelError::Unsupported(UnsupportedReason::Shape)) }
    let (encoding, dtype) = match graph.precision {
        PrecisionPolicy { compute: Precision::F32, accumulate: Precision::F32, reduce: Precision::F32 } =>
            (StorageEncoding::F32, F32),
        PrecisionPolicy { compute: Precision::F16, accumulate: Precision::F16, reduce: Precision::F16 } =>
            (StorageEncoding::F16, F16),
        _ => return Err(AccelError::Unsupported(UnsupportedReason::Precision)),
    };
    for spec in &specs {
        if spec.encoding != encoding {
            return Err(AccelError::Unsupported(UnsupportedReason::Precision));
        }
        validate_tensor(spec)?;
    }
    let mut b = Builder { block: Message::default(), blob: vec![0; 64], next: 0, dtype };
    let count = u32::try_from(graph.weights.len()).map_err(|_| AccelError::Overflow)?;
    b.blob[..4].copy_from_slice(&count.to_le_bytes());
    b.blob[4..8].copy_from_slice(&2u32.to_le_bytes());
    let mut desc = Message::default();
    let mut function = Message::default();
    let mut vars = Vec::with_capacity(specs.len());
    for spec in &graph.inputs {
        let input = b.var();
        function.field(1, |arg| named(arg, &input.name(), dtype, &spec.shape));
        desc.field(1, |f| feature(f, &input.name(), dtype, &spec.shape));
        vars.push(input);
    }
    for (spec, data) in graph.weights.iter().zip(weights.blobs()) {
        vars.push(b.weight(&spec.shape, data)?);
    }
    for node in &graph.nodes {
        let args: Vec<_> = node.inputs.iter().map(|id| vars[id.0]).collect();
        let shapes: Vec<_> = node.inputs.iter().map(|id| specs[id.0].shape.as_slice()).collect();
        let fixed = node.inputs.iter().skip(1).all(|id| {
            (graph.inputs.len()..graph.inputs.len() + graph.weights.len()).contains(&id.0)
        });
        vars.push(b.lower(&node.op, &args, &shapes, &specs[vars.len()].shape, fixed)?);
    }
    let mut consumed = vec![false; vars.len()];
    for node in &graph.nodes {
        for id in &node.inputs { consumed[id.0] = true }
    }
    for (i, id) in graph.outputs.iter().enumerate() {
        let shape = &specs[id.0].shape;
        let name = format!("out{i}");
        let op = outputs.get(i).copied().unwrap_or_default();
        b.export(&name, vars[id.0], shape, op, consumed[id.0]);
        b.block.string(2, &name);
        desc.field(10, |f| feature(f, &name, dtype, shape));
    }
    function.string(2, "CoreML6");
    function.entry(3, "CoreML6", |block| *block = b.block);
    let mut model = Message::default();
    model.number(1, 7);
    model.bytes(2, &desc.0);
    model.field(502, |program| {
        program.number(1, 1);
        program.entry(2, "main", |main| *main = function);
    });
    Ok(Package { model: model.0, weights: b.blob })
}
