#![forbid(unsafe_code)]

//! Pure-Rust FlatBuffer TFLite v3 (`TFL3`) & SentencePiece `ModelProto` synthetic
//! builders for deterministic unit and end-to-end tests (zero external crates).

use super::flatbuf::{
    BuiltinOperator, BuiltinOptions, QuantizationParameters, TensorType, TFLITE_FILE_IDENTIFIER,
    TFLITE_SCHEMA_VERSION,
};
use super::spm::{ModelType, PieceType};

// ---------------------------------------------------------------------------
// Minimal FlatBuffer writer (forward-layout with alignment & vtable support)
// ---------------------------------------------------------------------------

#[derive(Default)]
pub struct FbBuilder {
    buf: Vec<u8>,
}

impl FbBuilder {
    pub fn new() -> Self {
        let mut b = Self { buf: Vec::new() };
        // Reserve 8-byte header: [0..4] root uoffset, [4..8] "TFL3".
        b.buf.extend_from_slice(&[0u8; 4]);
        b.buf.extend_from_slice(TFLITE_FILE_IDENTIFIER);
        b
    }

    pub fn align(&mut self, align: usize) {
        let rem = self.buf.len() % align;
        if rem != 0 {
            self.buf.resize(self.buf.len() + (align - rem), 0);
        }
    }

    pub fn write_u16(&mut self, v: u16) -> usize {
        self.align(2);
        let p = self.buf.len();
        self.buf.extend_from_slice(&v.to_le_bytes());
        p
    }

    pub fn write_u32(&mut self, v: u32) -> usize {
        self.align(4);
        let p = self.buf.len();
        self.buf.extend_from_slice(&v.to_le_bytes());
        p
    }

    pub fn patch_u32(&mut self, at: usize, v: u32) {
        self.buf[at..at + 4].copy_from_slice(&v.to_le_bytes());
    }

    pub fn patch_uoffset(&mut self, field_pos: usize, target_pos: usize) {
        assert!(target_pos >= field_pos + 4, "uoffset must point forward by >= 4");
        self.patch_u32(field_pos, (target_pos - field_pos) as u32);
    }

    pub fn write_string(&mut self, s: &str) -> usize {
        self.align(4);
        let pos = self.buf.len();
        self.buf.extend_from_slice(&(s.len() as u32).to_le_bytes());
        self.buf.extend_from_slice(s.as_bytes());
        self.buf.push(0);
        pos
    }

    pub fn write_u8_vec(&mut self, data: &[u8]) -> usize {
        self.align(4);
        let pos = self.buf.len();
        self.buf.extend_from_slice(&(data.len() as u32).to_le_bytes());
        self.buf.extend_from_slice(data);
        pos
    }

    pub fn write_i32_vec(&mut self, vals: &[i32]) -> usize {
        self.align(4);
        let pos = self.buf.len();
        self.buf.extend_from_slice(&(vals.len() as u32).to_le_bytes());
        for &v in vals {
            self.buf.extend_from_slice(&v.to_le_bytes());
        }
        pos
    }

    pub fn write_i64_vec(&mut self, vals: &[i64]) -> usize {
        // Ensure element data at `pos + 4` is 8-byte aligned.
        self.align(4);
        if (self.buf.len() + 4) % 8 != 0 {
            self.buf.extend_from_slice(&[0u8; 4]);
        }
        let pos = self.buf.len();
        self.buf.extend_from_slice(&(vals.len() as u32).to_le_bytes());
        for &v in vals {
            self.buf.extend_from_slice(&v.to_le_bytes());
        }
        pos
    }

    pub fn write_f32_vec(&mut self, vals: &[f32]) -> usize {
        self.align(4);
        let pos = self.buf.len();
        self.buf.extend_from_slice(&(vals.len() as u32).to_le_bytes());
        for &v in vals {
            self.buf.extend_from_slice(&v.to_le_bytes());
        }
        pos
    }

    /// Writes a vector of `count` forward uoffsets (patched via `targets`).
    pub fn write_uoffset_vec(&mut self, count: usize) -> (usize, Vec<usize>) {
        self.align(4);
        let vec_pos = self.buf.len();
        self.buf.extend_from_slice(&(count as u32).to_le_bytes());
        let mut slots = Vec::with_capacity(count);
        for _ in 0..count {
            slots.push(self.buf.len());
            self.buf.extend_from_slice(&[0u8; 4]);
        }
        (vec_pos, slots)
    }

    /// Writes a table whose vtable is placed BEFORE it (`soffset > 0`), with fields laid out
    /// cleanly and uoffset fields returning their patch positions.
    pub fn write_table(&mut self, fields: &[(usize, FieldVal)]) -> (usize, Vec<(usize, usize)>) {
        let max_slot = fields.iter().map(|(s, _)| *s).max().map_or(0, |m| m + 1);
        let mut offsets = vec![0u16; max_slot];
        let mut body_len = 4usize; // soffset at 0..4
        let mut body_ops: Vec<(usize, usize, FieldVal)> = Vec::new();
        for &(slot, val) in fields {
            let align = val.align();
            let rem = body_len % align;
            if rem != 0 {
                body_len += align - rem;
            }
            offsets[slot] = body_len as u16;
            body_ops.push((slot, body_len, val));
            body_len += val.size();
        }
        // Align table body to 8 if any 8-byte field exists, else 4.
        let table_align = if body_ops.iter().any(|(_, _, v)| v.align() == 8) { 8 } else { 4 };
        self.align(2);
        let vtable_pos = self.buf.len();
        let vtable_len = (4 + 2 * max_slot) as u16;
        self.buf.extend_from_slice(&vtable_len.to_le_bytes());
        self.buf.extend_from_slice(&(body_len as u16).to_le_bytes());
        for off in offsets {
            self.buf.extend_from_slice(&off.to_le_bytes());
        }
        self.align(table_align);
        let table_pos = self.buf.len();
        let soff = (table_pos - vtable_pos) as i32;
        self.buf.extend_from_slice(&soff.to_le_bytes());
        self.buf.resize(table_pos + body_len, 0);

        let mut patches = Vec::new();
        for (slot, rel, val) in body_ops {
            let at = table_pos + rel;
            match val {
                FieldVal::Bool(b) => self.buf[at] = u8::from(b),
                FieldVal::U8(v) => self.buf[at] = v,
                FieldVal::I8(v) => self.buf[at] = v as u8,
                FieldVal::U32(v) => self.buf[at..at + 4].copy_from_slice(&v.to_le_bytes()),
                FieldVal::I32(v) => self.buf[at..at + 4].copy_from_slice(&v.to_le_bytes()),
                FieldVal::U64(v) => self.buf[at..at + 8].copy_from_slice(&v.to_le_bytes()),
                FieldVal::F32(v) => self.buf[at..at + 4].copy_from_slice(&v.to_le_bytes()),
                FieldVal::Ref => patches.push((slot, at)),
            }
        }
        (table_pos, patches)
    }

    pub fn finish(mut self, root_pos: usize) -> Vec<u8> {
        self.patch_u32(0, root_pos as u32);
        self.buf
    }
}

#[derive(Clone, Copy)]
pub enum FieldVal {
    Bool(bool),
    U8(u8),
    I8(i8),
    U32(u32),
    I32(i32),
    U64(u64),
    F32(f32),
    Ref,
}

impl FieldVal {
    fn size(self) -> usize {
        match self {
            Self::Bool(_) | Self::U8(_) | Self::I8(_) => 1,
            Self::U32(_) | Self::I32(_) | Self::F32(_) | Self::Ref => 4,
            Self::U64(_) => 8,
        }
    }
    fn align(self) -> usize {
        self.size()
    }
}

// ---------------------------------------------------------------------------
// High-level TFLite Model builder for tests
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct TestTensor {
    pub name: String,
    pub shape: Vec<i32>,
    pub dtype: TensorType,
    pub data: Option<Vec<u8>>,
    pub quant: Option<QuantizationParameters>,
}

impl TestTensor {
    pub fn activation(name: &str, shape: &[i32], dtype: TensorType) -> Self {
        Self { name: name.into(), shape: shape.to_vec(), dtype, data: None, quant: None }
    }

    pub fn const_f32(name: &str, shape: &[i32], vals: &[f32]) -> Self {
        let bytes = vals.iter().flat_map(|v| v.to_le_bytes()).collect();
        Self { name: name.into(), shape: shape.to_vec(), dtype: TensorType::Float32, data: Some(bytes), quant: None }
    }

    pub fn const_f16(name: &str, shape: &[i32], words: &[u16]) -> Self {
        let bytes = words.iter().flat_map(|v| v.to_le_bytes()).collect();
        Self { name: name.into(), shape: shape.to_vec(), dtype: TensorType::Float16, data: Some(bytes), quant: None }
    }

    pub fn const_i32(name: &str, shape: &[i32], vals: &[i32]) -> Self {
        let bytes = vals.iter().flat_map(|v| v.to_le_bytes()).collect();
        Self { name: name.into(), shape: shape.to_vec(), dtype: TensorType::Int32, data: Some(bytes), quant: None }
    }

    pub fn const_i64(name: &str, shape: &[i32], vals: &[i64]) -> Self {
        let bytes = vals.iter().flat_map(|v| v.to_le_bytes()).collect();
        Self { name: name.into(), shape: shape.to_vec(), dtype: TensorType::Int64, data: Some(bytes), quant: None }
    }

    pub fn const_i8_quant(
        name: &str,
        shape: &[i32],
        vals: &[i8],
        scale: Vec<f32>,
        zero_point: Vec<i64>,
        quantized_dimension: i32,
    ) -> Self {
        let bytes = vals.iter().map(|&v| v as u8).collect();
        Self {
            name: name.into(),
            shape: shape.to_vec(),
            dtype: TensorType::Int8,
            data: Some(bytes),
            quant: Some(QuantizationParameters { scale, zero_point, quantized_dimension }),
        }
    }

    pub fn with_quant(mut self, scale: Vec<f32>, zero_point: Vec<i64>, quantized_dimension: i32) -> Self {
        self.quant = Some(QuantizationParameters { scale, zero_point, quantized_dimension });
        self
    }
}

#[derive(Clone)]
pub struct TestOp {
    pub code: BuiltinOperator,
    pub inputs: Vec<i32>,
    pub outputs: Vec<i32>,
    pub options: BuiltinOptions,
}

#[derive(Clone)]
pub struct TestSubgraph {
    pub name: String,
    pub tensors: Vec<TestTensor>,
    pub inputs: Vec<i32>,
    pub outputs: Vec<i32>,
    pub ops: Vec<TestOp>,
}

#[derive(Clone)]
pub struct TestSignature {
    pub key: String,
    pub subgraph_index: u32,
    pub inputs: Vec<(String, u32)>,
    pub outputs: Vec<(String, u32)>,
}

pub fn build_tflite_model(subgraphs: &[TestSubgraph], signatures: &[TestSignature]) -> Vec<u8> {
    let mut b = FbBuilder::new();
    let mut opcodes: Vec<BuiltinOperator> = Vec::new();
    for sg in subgraphs {
        for op in &sg.ops {
            if !opcodes.contains(&op.code) {
                opcodes.push(op.code);
            }
        }
    }
    let mut buffers: Vec<Option<Vec<u8>>> = vec![None]; // buffer 0 sentinel
    let mut tensor_buf_ids: Vec<Vec<u32>> = Vec::new();
    for sg in subgraphs {
        let mut ids = Vec::new();
        for t in &sg.tensors {
            if let Some(ref data) = t.data {
                let id = buffers.len() as u32;
                buffers.push(Some(data.clone()));
                ids.push(id);
            } else {
                ids.push(0);
            }
        }
        tensor_buf_ids.push(ids);
    }

    let mut root_fields = vec![
        (0, FieldVal::U32(TFLITE_SCHEMA_VERSION)),
        (1, FieldVal::Ref),
        (2, FieldVal::Ref),
        (4, FieldVal::Ref),
    ];
    if !signatures.is_empty() {
        root_fields.push((7, FieldVal::Ref));
    }
    let (root_pos, root_patches) = b.write_table(&root_fields);
    let patch_of = |patches: &[(usize, usize)], slot: usize| {
        patches.iter().find(|(s, _)| *s == slot).unwrap().1
    };

    // 1. operator_codes
    let (oc_vec, oc_slots) = b.write_uoffset_vec(opcodes.len());
    b.patch_uoffset(patch_of(&root_patches, 1), oc_vec);
    for (i, &code) in opcodes.iter().enumerate() {
        let raw = code.code();
        let dep = if raw >= 127 { 127i8 } else { raw as i8 };
        let (tp, _) = b.write_table(&[
            (0, FieldVal::I8(dep)),
            (2, FieldVal::I32(1)),
            (3, FieldVal::I32(raw)),
        ]);
        b.patch_uoffset(oc_slots[i], tp);
    }

    // 2. subgraphs
    let (sg_vec, sg_slots) = b.write_uoffset_vec(subgraphs.len());
    b.patch_uoffset(patch_of(&root_patches, 2), sg_vec);
    for (sgi, sg) in subgraphs.iter().enumerate() {
        let (sg_pos, sg_p) = b.write_table(&[
            (0, FieldVal::Ref),
            (1, FieldVal::Ref),
            (2, FieldVal::Ref),
            (3, FieldVal::Ref),
            (4, FieldVal::Ref),
        ]);
        b.patch_uoffset(sg_slots[sgi], sg_pos);

        let (t_vec, t_slots) = b.write_uoffset_vec(sg.tensors.len());
        b.patch_uoffset(patch_of(&sg_p, 0), t_vec);
        for (ti, t) in sg.tensors.iter().enumerate() {
            let mut tf = vec![
                (0, FieldVal::Ref),
                (1, FieldVal::I8(t.dtype as i8)),
                (2, FieldVal::U32(tensor_buf_ids[sgi][ti])),
                (3, FieldVal::Ref),
            ];
            if t.quant.is_some() {
                tf.push((4, FieldVal::Ref));
            }
            let (tp, tp_p) = b.write_table(&tf);
            b.patch_uoffset(t_slots[ti], tp);
            let sv = b.write_i32_vec(&t.shape);
            b.patch_uoffset(patch_of(&tp_p, 0), sv);
            let nv = b.write_string(&t.name);
            b.patch_uoffset(patch_of(&tp_p, 3), nv);
            if let Some(ref q) = t.quant {
                let (qp, q_p) = b.write_table(&[
                    (2, FieldVal::Ref),
                    (3, FieldVal::Ref),
                    (6, FieldVal::I32(q.quantized_dimension)),
                ]);
                b.patch_uoffset(patch_of(&tp_p, 4), qp);
                let sc = b.write_f32_vec(&q.scale);
                b.patch_uoffset(patch_of(&q_p, 2), sc);
                let zp = b.write_i64_vec(&q.zero_point);
                b.patch_uoffset(patch_of(&q_p, 3), zp);
            }
        }

        let in_v = b.write_i32_vec(&sg.inputs);
        b.patch_uoffset(patch_of(&sg_p, 1), in_v);
        let out_v = b.write_i32_vec(&sg.outputs);
        b.patch_uoffset(patch_of(&sg_p, 2), out_v);

        let (op_vec, op_slots) = b.write_uoffset_vec(sg.ops.len());
        b.patch_uoffset(patch_of(&sg_p, 3), op_vec);
        for (oi, op) in sg.ops.iter().enumerate() {
            let oc_idx = opcodes.iter().position(|c| *c == op.code).unwrap() as u32;
            let opt_tag = options_union_tag(&op.options);
            let mut of = vec![
                (0, FieldVal::U32(oc_idx)),
                (1, FieldVal::Ref),
                (2, FieldVal::Ref),
            ];
            if opt_tag != 0 {
                of.push((3, FieldVal::U8(opt_tag)));
                of.push((4, FieldVal::Ref));
            }
            let (op_pos, op_p) = b.write_table(&of);
            b.patch_uoffset(op_slots[oi], op_pos);
            let iv = b.write_i32_vec(&op.inputs);
            b.patch_uoffset(patch_of(&op_p, 1), iv);
            let ov = b.write_i32_vec(&op.outputs);
            b.patch_uoffset(patch_of(&op_p, 2), ov);
            if opt_tag != 0 {
                let opt_pos = write_options_table(&mut b, &op.options);
                b.patch_uoffset(patch_of(&op_p, 4), opt_pos);
            }
        }

        let name_pos = b.write_string(&sg.name);
        b.patch_uoffset(patch_of(&sg_p, 4), name_pos);
    }

    // 4. buffers
    let (buf_vec, buf_slots) = b.write_uoffset_vec(buffers.len());
    b.patch_uoffset(patch_of(&root_patches, 4), buf_vec);
    for (bi, data_opt) in buffers.iter().enumerate() {
        if let Some(ref data) = data_opt {
            let (bp, bp_p) = b.write_table(&[(0, FieldVal::Ref)]);
            b.patch_uoffset(buf_slots[bi], bp);
            let dv = b.write_u8_vec(data);
            b.patch_uoffset(patch_of(&bp_p, 0), dv);
        } else {
            let (bp, _) = b.write_table(&[]);
            b.patch_uoffset(buf_slots[bi], bp);
        }
    }

    // 7. signature_defs
    if !signatures.is_empty() {
        let (sig_vec, sig_slots) = b.write_uoffset_vec(signatures.len());
        b.patch_uoffset(patch_of(&root_patches, 7), sig_vec);
        for (si, sig) in signatures.iter().enumerate() {
            // Slot 3 is deprecated_tag; slot 4 is subgraph_index!
            let (sp, sp_p) = b.write_table(&[
                (0, FieldVal::Ref),
                (1, FieldVal::Ref),
                (2, FieldVal::Ref),
                (4, FieldVal::U32(sig.subgraph_index)),
            ]);
            b.patch_uoffset(sig_slots[si], sp);
            let write_maps = |b: &mut FbBuilder, items: &[(String, u32)]| {
                let (mv, mslots) = b.write_uoffset_vec(items.len());
                for (mi, (name, ti)) in items.iter().enumerate() {
                    let (mp, mp_p) = b.write_table(&[(0, FieldVal::Ref), (1, FieldVal::U32(*ti))]);
                    b.patch_uoffset(mslots[mi], mp);
                    let np = b.write_string(name);
                    b.patch_uoffset(mp_p[0].1, np);
                }
                mv
            };
            let im = write_maps(&mut b, &sig.inputs);
            b.patch_uoffset(patch_of(&sp_p, 0), im);
            let om = write_maps(&mut b, &sig.outputs);
            b.patch_uoffset(patch_of(&sp_p, 1), om);
            let kp = b.write_string(&sig.key);
            b.patch_uoffset(patch_of(&sp_p, 2), kp);
        }
    }

    b.finish(root_pos)
}

fn options_union_tag(opts: &BuiltinOptions) -> u8 {
    match opts {
        BuiltinOptions::None => 0,
        BuiltinOptions::Conv2D { .. } => 1,
        BuiltinOptions::DepthwiseConv2D { .. } => 2,
        BuiltinOptions::Pool2D { .. } => 5,
        BuiltinOptions::FullyConnected { .. } => 8,
        BuiltinOptions::Softmax { .. } => 9,
        BuiltinOptions::Concatenation { .. } => 10,
        BuiltinOptions::Add { .. } => 11,
        BuiltinOptions::L2Norm { .. } => 12,
        BuiltinOptions::Reshape { .. } => 17,
        BuiltinOptions::Mul { .. } => 21,
        BuiltinOptions::Gather { .. } => 23,
        BuiltinOptions::Reducer { .. } => 27,
        BuiltinOptions::Sub { .. } => 28,
        BuiltinOptions::Div { .. } => 29,
        BuiltinOptions::Squeeze { .. } => 30,
        BuiltinOptions::StridedSlice { .. } => 32,
        BuiltinOptions::Split { .. } => 35,
        BuiltinOptions::Cast { .. } => 37,
        BuiltinOptions::Shape { .. } => 55,
        BuiltinOptions::Pack { .. } => 59,
        BuiltinOptions::Unpack { .. } => 64,
        BuiltinOptions::SplitV { .. } => 79,
        BuiltinOptions::BatchMatMul { .. } => 101,
        BuiltinOptions::Gelu { .. } => 116,
        BuiltinOptions::Empty(t) | BuiltinOptions::Unsupported(t) => *t,
    }
}

fn write_options_table(b: &mut FbBuilder, opts: &BuiltinOptions) -> usize {
    match opts {
        BuiltinOptions::Conv2D {
            padding,
            stride_w,
            stride_h,
            fused_activation,
            dilation_w_factor,
            dilation_h_factor,
        } => {
            b.write_table(&[
                (0, FieldVal::I8(*padding as i8)),
                (1, FieldVal::I32(*stride_w)),
                (2, FieldVal::I32(*stride_h)),
                (3, FieldVal::I8(*fused_activation as i8)),
                (4, FieldVal::I32(*dilation_w_factor)),
                (5, FieldVal::I32(*dilation_h_factor)),
            ])
            .0
        }
        BuiltinOptions::DepthwiseConv2D {
            padding,
            stride_w,
            stride_h,
            depth_multiplier,
            fused_activation,
            dilation_w_factor,
            dilation_h_factor,
        } => {
            b.write_table(&[
                (0, FieldVal::I8(*padding as i8)),
                (1, FieldVal::I32(*stride_w)),
                (2, FieldVal::I32(*stride_h)),
                (3, FieldVal::I32(*depth_multiplier)),
                (4, FieldVal::I8(*fused_activation as i8)),
                (5, FieldVal::I32(*dilation_w_factor)),
                (6, FieldVal::I32(*dilation_h_factor)),
            ])
            .0
        }
        BuiltinOptions::Pool2D {
            padding,
            stride_w,
            stride_h,
            filter_width,
            filter_height,
            fused_activation,
        } => {
            b.write_table(&[
                (0, FieldVal::I8(*padding as i8)),
                (1, FieldVal::I32(*stride_w)),
                (2, FieldVal::I32(*stride_h)),
                (3, FieldVal::I32(*filter_width)),
                (4, FieldVal::I32(*filter_height)),
                (5, FieldVal::I8(*fused_activation as i8)),
            ])
            .0
        }
        BuiltinOptions::FullyConnected {
            fused_activation,
            weights_format,
            keep_num_dims,
            asymmetric_quantize_inputs,
        } => {
            b.write_table(&[
                (0, FieldVal::I8(*fused_activation as i8)),
                (1, FieldVal::I8(*weights_format)),
                (2, FieldVal::Bool(*keep_num_dims)),
                (3, FieldVal::Bool(*asymmetric_quantize_inputs)),
            ])
            .0
        }
        BuiltinOptions::Softmax { beta } => b.write_table(&[(0, FieldVal::F32(*beta))]).0,
        BuiltinOptions::Concatenation { axis, fused_activation } => {
            b.write_table(&[(0, FieldVal::I32(*axis)), (1, FieldVal::I8(*fused_activation as i8))])
                .0
        }
        BuiltinOptions::Add { fused_activation }
        | BuiltinOptions::Sub { fused_activation }
        | BuiltinOptions::Mul { fused_activation }
        | BuiltinOptions::Div { fused_activation }
        | BuiltinOptions::L2Norm { fused_activation } => {
            b.write_table(&[(0, FieldVal::I8(*fused_activation as i8))]).0
        }
        BuiltinOptions::Reshape { new_shape } => {
            let (tp, p) = b.write_table(&[(0, FieldVal::Ref)]);
            let v = b.write_i32_vec(new_shape);
            b.patch_uoffset(p[0].1, v);
            tp
        }
        BuiltinOptions::Gather { axis, batch_dims } => {
            b.write_table(&[(0, FieldVal::I32(*axis)), (1, FieldVal::I32(*batch_dims))]).0
        }
        BuiltinOptions::Reducer { keep_dims } => {
            b.write_table(&[(0, FieldVal::Bool(*keep_dims))]).0
        }
        BuiltinOptions::Squeeze { squeeze_dims } => {
            let (tp, p) = b.write_table(&[(0, FieldVal::Ref)]);
            let v = b.write_i32_vec(squeeze_dims);
            b.patch_uoffset(p[0].1, v);
            tp
        }
        BuiltinOptions::StridedSlice {
            begin_mask,
            end_mask,
            ellipsis_mask,
            new_axis_mask,
            shrink_axis_mask,
            offset,
        } => {
            b.write_table(&[
                (0, FieldVal::I32(*begin_mask)),
                (1, FieldVal::I32(*end_mask)),
                (2, FieldVal::I32(*ellipsis_mask)),
                (3, FieldVal::I32(*new_axis_mask)),
                (4, FieldVal::I32(*shrink_axis_mask)),
                (5, FieldVal::Bool(*offset)),
            ])
            .0
        }
        BuiltinOptions::Split { num_splits } | BuiltinOptions::SplitV { num_splits } => {
            b.write_table(&[(0, FieldVal::I32(*num_splits))]).0
        }
        BuiltinOptions::Cast { in_data_type, out_data_type } => {
            let mut fields = Vec::new();
            if let Some(t) = *in_data_type {
                fields.push((0, FieldVal::I8(t as i8)));
            }
            if let Some(t) = *out_data_type {
                fields.push((1, FieldVal::I8(t as i8)));
            }
            b.write_table(&fields).0
        }
        BuiltinOptions::Shape { out_type } => {
            let mut fields = Vec::new();
            if let Some(t) = *out_type {
                fields.push((0, FieldVal::I8(t as i8)));
            }
            b.write_table(&fields).0
        }
        BuiltinOptions::Pack { values_count, axis } => {
            b.write_table(&[(0, FieldVal::I32(*values_count)), (1, FieldVal::I32(*axis))]).0
        }
        BuiltinOptions::Unpack { num, axis } => {
            b.write_table(&[(0, FieldVal::I32(*num)), (1, FieldVal::I32(*axis))]).0
        }
        BuiltinOptions::BatchMatMul { adj_x, adj_y, asymmetric_quantize_inputs } => {
            b.write_table(&[
                (0, FieldVal::Bool(*adj_x)),
                (1, FieldVal::Bool(*adj_y)),
                (2, FieldVal::Bool(*asymmetric_quantize_inputs)),
            ])
            .0
        }
        BuiltinOptions::Gelu { approximate } => {
            b.write_table(&[(0, FieldVal::Bool(*approximate))]).0
        }
        BuiltinOptions::None | BuiltinOptions::Empty(_) | BuiltinOptions::Unsupported(_) => {
            b.write_table(&[]).0
        }
    }
}

// ---------------------------------------------------------------------------
// SentencePiece ModelProto protobuf builder for tests
// ---------------------------------------------------------------------------

pub fn pb_varint(out: &mut Vec<u8>, mut v: u64) {
    loop {
        let mut b = (v & 0x7F) as u8;
        v >>= 7;
        if v != 0 {
            b |= 0x80;
        }
        out.push(b);
        if v == 0 {
            break;
        }
    }
}

pub fn pb_tag(out: &mut Vec<u8>, field: u32, wire: u8) {
    pb_varint(out, ((field as u64) << 3) | u64::from(wire));
}

pub fn pb_bytes(out: &mut Vec<u8>, field: u32, data: &[u8]) {
    pb_tag(out, field, 2);
    pb_varint(out, data.len() as u64);
    out.extend_from_slice(data);
}

pub fn pb_i32(out: &mut Vec<u8>, field: u32, v: i32) {
    pb_tag(out, field, 0);
    pb_varint(out, i64::from(v) as u64);
}

pub fn pb_f32(out: &mut Vec<u8>, field: u32, v: f32) {
    pb_tag(out, field, 5);
    out.extend_from_slice(&v.to_le_bytes());
}

#[derive(Clone)]
pub struct SpmSpec {
    pub model_type: ModelType,
    pub pieces: Vec<(String, f32, PieceType)>,
    pub byte_fallback: bool,
    pub unk_id: i32,
    pub bos_id: i32,
    pub eos_id: i32,
    pub pad_id: i32,
    pub add_dummy_prefix: bool,
    pub remove_extra_whitespaces: bool,
    pub escape_whitespaces: bool,
    pub normalizer_name: String,
    pub precompiled_charsmap: Vec<u8>,
}

impl SpmSpec {
    pub fn build(&self) -> Vec<u8> {
        let mut out = Vec::new();
        for (piece, score, ptype) in &self.pieces {
            let mut msg = Vec::new();
            pb_bytes(&mut msg, 1, piece.as_bytes());
            pb_f32(&mut msg, 2, *score);
            pb_i32(&mut msg, 3, *ptype as i32);
            pb_bytes(&mut out, 1, &msg);
        }
        let mut trainer = Vec::new();
        pb_i32(&mut trainer, 3, self.model_type as i32);
        pb_i32(&mut trainer, 35, i32::from(self.byte_fallback));
        pb_i32(&mut trainer, 40, self.unk_id);
        pb_i32(&mut trainer, 41, self.bos_id);
        pb_i32(&mut trainer, 42, self.eos_id);
        pb_i32(&mut trainer, 43, self.pad_id);
        pb_bytes(&mut out, 2, &trainer);

        let mut norm = Vec::new();
        if !self.normalizer_name.is_empty() {
            pb_bytes(&mut norm, 1, self.normalizer_name.as_bytes());
        }
        if !self.precompiled_charsmap.is_empty() {
            pb_bytes(&mut norm, 2, &self.precompiled_charsmap);
        }
        pb_i32(&mut norm, 3, i32::from(self.add_dummy_prefix));
        pb_i32(&mut norm, 4, i32::from(self.remove_extra_whitespaces));
        pb_i32(&mut norm, 5, i32::from(self.escape_whitespaces));
        pb_bytes(&mut out, 3, &norm);
        out
    }
}

pub fn make_test_spm(with_byte_fallback: bool) -> Vec<u8> {
    let mut pieces = vec![
        ("<unk>".to_string(), 0.0, PieceType::Unknown),
        ("<s>".to_string(), 0.0, PieceType::Control),
        ("</s>".to_string(), 0.0, PieceType::Control),
        ("<pad>".to_string(), 0.0, PieceType::Control),
        ("[SYNTH]".to_string(), 0.0, PieceType::UserDefined),
        ("\u{2581}".to_string(), -5.0, PieceType::Normal),
        ("\u{2581}warm".to_string(), -1.0, PieceType::Normal),
        ("\u{2581}analog".to_string(), -1.2, PieceType::Normal),
        ("\u{2581}jazz".to_string(), -1.1, PieceType::Normal),
        ("\u{2581}fast".to_string(), -1.0, PieceType::Normal),
        ("\u{2581}break".to_string(), -1.5, PieceType::Normal),
        ("beat".to_string(), -1.3, PieceType::Normal),
        ("\u{2581}drums".to_string(), -1.1, PieceType::Normal),
        ("a".to_string(), -3.0, PieceType::Normal),
        ("b".to_string(), -3.0, PieceType::Normal),
        ("ab".to_string(), -2.0, PieceType::Normal),
        ("bc".to_string(), -2.0, PieceType::Normal),
        ("c".to_string(), -3.0, PieceType::Normal),
    ];
    if with_byte_fallback {
        for b in 0u8..=255 {
            pieces.push((format!("<0x{b:02X}>"), -12.0, PieceType::Byte));
        }
    }
    SpmSpec {
        model_type: ModelType::Unigram,
        pieces,
        byte_fallback: with_byte_fallback,
        unk_id: 0,
        bos_id: 1,
        eos_id: 2,
        pad_id: 3,
        add_dummy_prefix: true,
        remove_extra_whitespaces: true,
        escape_whitespaces: true,
        normalizer_name: "nmt_nfkc_cf".into(),
        precompiled_charsmap: Vec::new(),
    }
    .build()
}
