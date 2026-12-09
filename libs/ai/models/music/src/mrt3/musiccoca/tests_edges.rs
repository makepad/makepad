#![forbid(unsafe_code)]

//! Kernel semantics, quantized ops, and SentencePiece tokenizer edge-case tests.

use super::eval::{PreparedSubgraph, TensorData, TensorValue};
use super::flatbuf::{
    ActivationFunction, BuiltinOperator, BuiltinOptions, Padding, TensorType, TfliteModel,
};
use super::spm::{ModelType, PieceType, SentencePieceTokenizer};
use super::tests_builder::{
    build_tflite_model, make_test_spm, pb_bytes, pb_i32, pb_tag, pb_varint, SpmSpec, TestOp,
    TestSubgraph, TestTensor,
};
use super::MusicCoCaError;
use std::sync::Arc;

// ---------------------------------------------------------------------------
// Kernel semantics & edge cases
// ---------------------------------------------------------------------------

#[test]
fn musiccoca_eval_ops_and_quantized_kernels() {
    // 1. DepthwiseConv2D with per-channel axis-3 INT8 quantization + asymmetric SAME padding
    let dw_sg = TestSubgraph {
        name: "dw".into(),
        tensors: vec![
            TestTensor::activation("x", &[1, 3, 3, 2], TensorType::Float32),
            TestTensor::const_i8_quant(
                "w",
                &[1, 2, 2, 2],
                &[10, 20, 10, 20, 10, 20, 10, 20],
                vec![0.1, 0.05], // channel 0 -> 1.0, channel 1 -> 1.0
                vec![0, 0],
                3,
            ),
            TestTensor::activation("y", &[1, 2, 2, 2], TensorType::Float32),
        ],
        inputs: vec![0],
        outputs: vec![2],
        ops: vec![TestOp {
            code: BuiltinOperator::DepthwiseConv2D,
            inputs: vec![0, 1, -1],
            outputs: vec![2],
            options: BuiltinOptions::DepthwiseConv2D {
                padding: Padding::Same,
                stride_w: 2,
                stride_h: 2,
                depth_multiplier: 1,
                fused_activation: ActivationFunction::None,
                dilation_w_factor: 1,
                dilation_h_factor: 1,
            },
        }],
    };
    let dw_m = Arc::new(TfliteModel::parse(build_tflite_model(&[dw_sg], &[]).into()).unwrap());
    let dw_p = PreparedSubgraph::prepare(dw_m, None).unwrap();
    let x = TensorValue::from_f32(vec![1, 3, 3, 2], vec![1.0; 18]).unwrap();
    let y = dw_p.run(&[x]).unwrap();
    // 3x3 with 2x2 stride 2 SAME -> pad_total=1 -> pad_top=0, pad_bottom=1 -> cells covered: [4, 2, 2, 1]
    assert_eq!(y[0].shape, vec![1, 2, 2, 2]);
    assert_eq!(y[0].as_f32().unwrap(), &[4.0, 4.0, 2.0, 2.0, 2.0, 2.0, 1.0, 1.0]);

    // 2. AveragePool2D & MaxPool2D on NEGATIVE inputs with SAME padding (exclude padding!)
    let pool_sg = TestSubgraph {
        name: "pool".into(),
        tensors: vec![
            TestTensor::activation("x", &[1, 3, 3, 1], TensorType::Float32),
            TestTensor::activation("avg", &[1, 2, 2, 1], TensorType::Float32),
            TestTensor::activation("mx", &[1, 2, 2, 1], TensorType::Float32),
        ],
        inputs: vec![0],
        outputs: vec![1, 2],
        ops: vec![
            TestOp {
                code: BuiltinOperator::AveragePool2D,
                inputs: vec![0],
                outputs: vec![1],
                options: BuiltinOptions::Pool2D {
                    padding: Padding::Same,
                    stride_w: 2,
                    stride_h: 2,
                    filter_width: 2,
                    filter_height: 2,
                    fused_activation: ActivationFunction::None,
                },
            },
            TestOp {
                code: BuiltinOperator::MaxPool2D,
                inputs: vec![0],
                outputs: vec![2],
                options: BuiltinOptions::Pool2D {
                    padding: Padding::Same,
                    stride_w: 2,
                    stride_h: 2,
                    filter_width: 2,
                    filter_height: 2,
                    fused_activation: ActivationFunction::None,
                },
            },
        ],
    };
    let pm = Arc::new(TfliteModel::parse(build_tflite_model(&[pool_sg], &[]).into()).unwrap());
    let pp = PreparedSubgraph::prepare(pm, None).unwrap();
    let px = TensorValue::from_f32(vec![1, 3, 3, 1], vec![-2.0; 9]).unwrap();
    let po = pp.run(&[px]).unwrap();
    assert_eq!(po[0].as_f32().unwrap(), &[-2.0, -2.0, -2.0, -2.0], "avg pool divides by valid cells");
    assert_eq!(po[1].as_f32().unwrap(), &[-2.0, -2.0, -2.0, -2.0], "max pool excludes padded zeros");

    // 3. BatchMatMul with adj_x=true, adj_y=true + Gather(batch_dims=1)
    let bmm_sg = TestSubgraph {
        name: "bmm_gather".into(),
        tensors: vec![
            TestTensor::activation("a", &[2, 3, 2], TensorType::Float32), // adj -> [2, 2, 3]
            TestTensor::activation("b", &[1, 2, 3], TensorType::Float32), // adj -> [1, 3, 2]
            TestTensor::activation("c", &[2, 2, 2], TensorType::Float32),
            TestTensor::const_i32("idx", &[2, 1], &[1, 0]),
            TestTensor::activation("g", &[2, 1, 2], TensorType::Float32),
        ],
        inputs: vec![0, 1],
        outputs: vec![2, 4],
        ops: vec![
            TestOp {
                code: BuiltinOperator::BatchMatMul,
                inputs: vec![0, 1],
                outputs: vec![2],
                options: BuiltinOptions::BatchMatMul {
                    adj_x: true,
                    adj_y: true,
                    asymmetric_quantize_inputs: false,
                },
            },
            TestOp {
                code: BuiltinOperator::Gather,
                inputs: vec![2, 3],
                outputs: vec![4],
                options: BuiltinOptions::Gather { axis: 1, batch_dims: 1 },
            },
        ],
    };
    let bm = Arc::new(TfliteModel::parse(build_tflite_model(&[bmm_sg], &[]).into()).unwrap());
    let bp = PreparedSubgraph::prepare(bm, None).unwrap();
    let a = TensorValue::from_f32(vec![2, 3, 2], vec![1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 2.0, 0.0, 0.0, 2.0, 1.0, 1.0]).unwrap();
    let bv = TensorValue::from_f32(vec![1, 2, 3], vec![1.0, 0.0, 0.0, 0.0, 1.0, 1.0]).unwrap();
    let bo = bp.run(&[a, bv]).unwrap();
    // batch 0: a^T=[[1,3,5],[2,4,6]], b^T=[[1,0],[0,1],[0,1]] -> [[1,8],[2,10]]
    // batch 1: a^T=[[2,0,1],[0,2,1]], b^T=[[1,0],[0,1],[0,1]] -> [[2,1],[0,3]]
    assert_eq!(bo[0].as_f32().unwrap(), &[1.0, 8.0, 2.0, 10.0, 2.0, 1.0, 0.0, 3.0]);
    // Gather(axis=1, batch_dims=1, idx=[[1],[0]]) -> batch0 row1 [2,10], batch1 row0 [2,1]
    assert_eq!(bo[1].as_f32().unwrap(), &[2.0, 10.0, 2.0, 1.0]);

    // 4. StridedSlice negative stride: masked end includes index 0, explicit end=-1 stops before index 4!
    let ss_sg = TestSubgraph {
        name: "ss".into(),
        tensors: vec![
            TestTensor::activation("x", &[5], TensorType::Int32),
            TestTensor::const_i32("beg", &[1], &[3]),
            TestTensor::const_i32("end_neg1", &[1], &[-1]),
            TestTensor::const_i32("stride_neg1", &[1], &[-1]),
            TestTensor::activation("masked_rev", &[4], TensorType::Int32),
            TestTensor::activation("explicit_end", &[0], TensorType::Int32),
        ],
        inputs: vec![0],
        outputs: vec![4, 5],
        ops: vec![
            TestOp {
                code: BuiltinOperator::StridedSlice,
                inputs: vec![0, 1, 2, 3],
                outputs: vec![4],
                options: BuiltinOptions::StridedSlice {
                    begin_mask: 0,
                    end_mask: 1, // masked end -> runs down to 0 inclusive!
                    ellipsis_mask: 0,
                    new_axis_mask: 0,
                    shrink_axis_mask: 0,
                    offset: false,
                },
            },
            TestOp {
                code: BuiltinOperator::StridedSlice,
                inputs: vec![0, 1, 2, 3],
                outputs: vec![5],
                options: BuiltinOptions::StridedSlice {
                    begin_mask: 0,
                    end_mask: 0, // explicit end=-1 normalizes to 5-1=4; start=3 <= stop=4 -> empty!
                    ellipsis_mask: 0,
                    new_axis_mask: 0,
                    shrink_axis_mask: 0,
                    offset: false,
                },
            },
        ],
    };
    let ssm = Arc::new(TfliteModel::parse(build_tflite_model(&[ss_sg], &[]).into()).unwrap());
    let ssp = PreparedSubgraph::prepare(ssm, None).unwrap();
    let sso = ssp.run(&[TensorValue::from_i32(vec![5], vec![10, 20, 30, 40, 50]).unwrap()]).unwrap();
    assert_eq!(sso[0].data, TensorData::I32(vec![40, 30, 20, 10]));
    assert_eq!(sso[1].data, TensorData::I32(vec![]));

    // 5. Softmax(beta=0) -> uniform, L2Norm(0-vector) -> zeros, I64 precision above 2^24!
    let edge_sg = TestSubgraph {
        name: "edges".into(),
        tensors: vec![
            TestTensor::activation("logits", &[1, 4], TensorType::Float32),
            TestTensor::activation("sm0", &[1, 4], TensorType::Float32),
            TestTensor::activation("zeros", &[1, 3], TensorType::Float32),
            TestTensor::activation("l2z", &[1, 3], TensorType::Float32),
            TestTensor::activation("big_a", &[1], TensorType::Int64),
            TestTensor::const_i64("big_b", &[1], &[1]),
            TestTensor::activation("big_sum", &[1], TensorType::Int64),
        ],
        inputs: vec![0, 2, 4],
        outputs: vec![1, 3, 6],
        ops: vec![
            TestOp {
                code: BuiltinOperator::Softmax,
                inputs: vec![0],
                outputs: vec![1],
                options: BuiltinOptions::Softmax { beta: 0.0 },
            },
            TestOp {
                code: BuiltinOperator::L2Normalization,
                inputs: vec![2],
                outputs: vec![3],
                options: BuiltinOptions::L2Norm { fused_activation: ActivationFunction::None },
            },
            TestOp {
                code: BuiltinOperator::Add,
                inputs: vec![4, 5],
                outputs: vec![6],
                options: BuiltinOptions::Add { fused_activation: ActivationFunction::None },
            },
        ],
    };
    let em = Arc::new(TfliteModel::parse(build_tflite_model(&[edge_sg], &[]).into()).unwrap());
    let ep = PreparedSubgraph::prepare(em, None).unwrap();
    let big_val: i64 = (1i64 << 40) + 7;
    let eo = ep
        .run(&[
            TensorValue::from_f32(vec![1, 4], vec![10.0, -5.0, 3.0, 99.0]).unwrap(),
            TensorValue::from_f32(vec![1, 3], vec![0.0, 0.0, 0.0]).unwrap(),
            TensorValue::from_i64(vec![1], vec![big_val]).unwrap(),
        ])
        .unwrap();
    assert_eq!(eo[0].as_f32().unwrap(), &[0.25, 0.25, 0.25, 0.25]);
    assert_eq!(eo[1].as_f32().unwrap(), &[0.0, 0.0, 0.0]);
    assert_eq!(eo[2].data, TensorData::I64(vec![big_val + 1]));
}

// ---------------------------------------------------------------------------
// SentencePiece tokenizer & malformed protobuf tests
// ---------------------------------------------------------------------------

#[test]
fn musiccoca_spm_tokenizer_and_malformed_protobuf() {
    // 1. Byte fallback vs coalesced unknown + protected USER_DEFINED + whitespace-only
    let spm_bf = SentencePieceTokenizer::from_proto_bytes(&make_test_spm(true)).unwrap();
    let spm_nobf = SentencePieceTokenizer::from_proto_bytes(&make_test_spm(false)).unwrap();

    // Whitespace-only produces zero lexical tokens.
    assert_eq!(spm_bf.encode("   \t\n  ", false, false), Vec::<i32>::new());
    assert_eq!(spm_bf.encode("   ", true, true), vec![1, 2]);

    // Protected USER_DEFINED symbol `[SYNTH]` survives case-folding normalizer (`nmt_nfkc_cf`)!
    let ud_ids = spm_bf.encode("[SYNTH] WARM", false, false);
    assert!(ud_ids.contains(&4), "USER_DEFINED id=4 must survive normalization: {ud_ids:?}");
    assert!(ud_ids.contains(&6), "case-folded 'warm' matches id=6: {ud_ids:?}");

    // Unknown multi-byte UTF-8 "αβ" (CE B1 CE B2):
    // - with byte_fallback: expands to the 4 exact UTF-8 byte piece IDs
    // - without byte_fallback: coalesces adjacent unknowns into ONE unk_id (0)
    let bf_alpha = spm_bf.encode("αβ", false, false);
    assert_eq!(bf_alpha.len(), 5, "dummy prefix '▁' + 4 UTF-8 bytes: {bf_alpha:?}");
    assert_eq!(spm_bf.piece(bf_alpha[1]), Some("<0xCE>"));
    assert_eq!(spm_bf.piece(bf_alpha[2]), Some("<0xB1>"));
    assert_eq!(spm_bf.piece(bf_alpha[3]), Some("<0xCE>"));
    assert_eq!(spm_bf.piece(bf_alpha[4]), Some("<0xB2>"));

    let nobf_alpha = spm_nobf.encode("αβ", false, false);
    assert_eq!(nobf_alpha, vec![5, 0], "adjacent unknowns coalesce to single <unk>");

    // Tied Unigram paths: "abc" can split as ("a", "bc") = -5.0 (prev=2) or ("ab", "c") = -5.0 (prev=3).
    // Forward DP with strict `>` keeps the earlier predecessor ("a", "bc"), matching SentencePiece.
    let tie_ids = spm_nobf.encode("abc", false, false);
    assert_eq!(
        tie_ids.iter().filter_map(|&id| spm_nobf.piece(id)).collect::<Vec<_>>(),
        vec!["\u{2581}", "a", "bc"]
    );

    // Canonical 10-byte -1 pad_id disables pad_id (`None`), and BPE mode merges highest score leftmost.
    let bpe_bytes = SpmSpec {
        model_type: ModelType::Bpe,
        pieces: vec![
            ("<unk>".into(), 0.0, PieceType::Unknown),
            ("\u{2581}".into(), -5.0, PieceType::Normal),
            ("a".into(), -4.0, PieceType::Normal),
            ("b".into(), -4.0, PieceType::Normal),
            ("ab".into(), -1.0, PieceType::Normal),
        ],
        byte_fallback: false,
        unk_id: 0,
        bos_id: -1,
        eos_id: -1,
        pad_id: -1,
        add_dummy_prefix: true,
        remove_extra_whitespaces: true,
        escape_whitespaces: true,
        normalizer_name: String::new(),
        precompiled_charsmap: Vec::new(),
    }
    .build();
    let bpe = SentencePieceTokenizer::from_proto_bytes(&bpe_bytes).unwrap();
    assert_eq!((bpe.bos_id(), bpe.eos_id(), bpe.pad_id()), (None, None, None));
    assert_eq!(bpe.encode("ab", true, true), vec![1, 4]);

    // 2. Malformed protobuf rejection battery
    assert!(matches!(SentencePieceTokenizer::from_proto_bytes(&[]), Err(MusicCoCaError::MalformedProtobuf(_))));
    // Truncated varint
    assert!(matches!(SentencePieceTokenizer::from_proto_bytes(&[0x80]), Err(MusicCoCaError::MalformedProtobuf(_))));
    // Overflowing 10th varint byte (> 1)
    let mut bad_varint = vec![0x80; 9];
    bad_varint.push(0x02);
    assert!(matches!(SentencePieceTokenizer::from_proto_bytes(&bad_varint), Err(MusicCoCaError::MalformedProtobuf(_))));
    // Field number 0
    assert!(matches!(SentencePieceTokenizer::from_proto_bytes(&[0x00]), Err(MusicCoCaError::MalformedProtobuf(_))));
    // Unsupported wire type 3 (start group)
    assert!(matches!(SentencePieceTokenizer::from_proto_bytes(&[(1 << 3) | 3]), Err(MusicCoCaError::MalformedProtobuf(_))));
    // Truncated fixed32 float score inside SentencePiece
    let mut trunc_f32 = Vec::new();
    let mut inner = Vec::new();
    pb_bytes(&mut inner, 1, b"<unk>");
    pb_tag(&mut inner, 2, 5);
    inner.extend_from_slice(&[0u8, 1]); // only 2 of 4 bytes!
    pb_bytes(&mut trunc_f32, 1, &inner);
    assert!(matches!(SentencePieceTokenizer::from_proto_bytes(&trunc_f32), Err(MusicCoCaError::MalformedProtobuf(_))));
    // NaN score
    let mut nan_proto = Vec::new();
    let mut inner_nan = Vec::new();
    pb_bytes(&mut inner_nan, 1, b"<unk>");
    pb_tag(&mut inner_nan, 2, 5);
    inner_nan.extend_from_slice(&f32::NAN.to_le_bytes());
    pb_i32(&mut inner_nan, 3, 2);
    pb_bytes(&mut nan_proto, 1, &inner_nan);
    assert!(matches!(SentencePieceTokenizer::from_proto_bytes(&nan_proto), Err(MusicCoCaError::MalformedProtobuf(_))));
    // Invalid UTF-8 piece
    let mut bad_utf8 = Vec::new();
    let mut inner_u = Vec::new();
    pb_bytes(&mut inner_u, 1, &[0xFF, 0xFE]);
    pb_varint(&mut inner_u, (3 << 3) | 0);
    pb_varint(&mut inner_u, 2);
    pb_bytes(&mut bad_utf8, 1, &inner_u);
    assert!(matches!(SentencePieceTokenizer::from_proto_bytes(&bad_utf8), Err(MusicCoCaError::MalformedProtobuf(_))));
    // byte_fallback=true with incomplete byte table
    let bad_bf = SpmSpec {
        model_type: ModelType::Unigram,
        pieces: vec![("<unk>".into(), 0.0, PieceType::Unknown)],
        byte_fallback: true,
        unk_id: 0,
        bos_id: -1,
        eos_id: -1,
        pad_id: -1,
        add_dummy_prefix: false,
        remove_extra_whitespaces: false,
        escape_whitespaces: false,
        normalizer_name: String::new(),
        precompiled_charsmap: Vec::new(),
    }
    .build();
    assert!(matches!(SentencePieceTokenizer::from_proto_bytes(&bad_bf), Err(MusicCoCaError::MalformedProtobuf(_))));
}

#[test]
fn musiccoca_eval_shape_misc_quantize_and_charsmap() {
    // 1. RESHAPE(-1) -> TRANSPOSE -> SLICE(size=-1) -> CONCATENATION -> PACK/UNPACK -> SPLIT_V(-1)
    let sg = TestSubgraph {
        name: "shape_misc".into(),
        tensors: vec![
            TestTensor::activation("x", &[6], TensorType::Float32),               // 0
            TestTensor::const_i32("rshape", &[2], &[2, -1]),                      // 1
            TestTensor::activation("r", &[2, 3], TensorType::Float32),            // 2
            TestTensor::const_i32("perm", &[2], &[1, 0]),                         // 3
            TestTensor::activation("tr", &[3, 2], TensorType::Float32),           // 4
            TestTensor::const_i32("beg", &[2], &[1, 0]),                          // 5
            TestTensor::const_i32("sz", &[2], &[-1, 2]),                          // 6
            TestTensor::activation("sl", &[2, 2], TensorType::Float32),           // 7
            TestTensor::const_i32("split_sz", &[2], &[1, -1]),                    // 8
            TestTensor::const_i32("axis0", &[1], &[0]),                           // 9
            TestTensor::activation("sp0", &[1, 2], TensorType::Float32),          // 10
            TestTensor::activation("sp1", &[1, 2], TensorType::Float32),          // 11
            TestTensor::activation("cat", &[2, 2], TensorType::Float32),          // 12
            TestTensor::activation("sq", &[2, 2], TensorType::Float32),           // 13
            TestTensor::const_i32("paddings", &[2, 2], &[0, 0, 1, 0]),            // 14
            TestTensor::const_f32("pad_val", &[1], &[9.0]),                       // 15
            TestTensor::activation("padded", &[2, 3], TensorType::Float32),       // 16
            TestTensor::activation("q_i8", &[2, 3], TensorType::Int8).with_quant(vec![0.5], vec![0], 0), // 17
            TestTensor::activation("dq_f32", &[2, 3], TensorType::Float32),       // 18
        ],
        inputs: vec![0],
        outputs: vec![12, 13, 18],
        ops: vec![
            TestOp { code: BuiltinOperator::Reshape, inputs: vec![0, 1], outputs: vec![2], options: BuiltinOptions::None },
            TestOp { code: BuiltinOperator::Transpose, inputs: vec![2, 3], outputs: vec![4], options: BuiltinOptions::None },
            TestOp { code: BuiltinOperator::Slice, inputs: vec![4, 5, 6], outputs: vec![7], options: BuiltinOptions::None },
            TestOp { code: BuiltinOperator::SplitV, inputs: vec![7, 8, 9], outputs: vec![10, 11], options: BuiltinOptions::SplitV { num_splits: 2 } },
            TestOp { code: BuiltinOperator::Concatenation, inputs: vec![11, 10], outputs: vec![12], options: BuiltinOptions::Concatenation { axis: 0, fused_activation: ActivationFunction::None } },
            TestOp { code: BuiltinOperator::SquaredDifference, inputs: vec![12, 7], outputs: vec![13], options: BuiltinOptions::None },
            TestOp { code: BuiltinOperator::PadV2, inputs: vec![12, 14, 15], outputs: vec![16], options: BuiltinOptions::None },
            TestOp { code: BuiltinOperator::Quantize, inputs: vec![16], outputs: vec![17], options: BuiltinOptions::None },
            TestOp { code: BuiltinOperator::Dequantize, inputs: vec![17], outputs: vec![18], options: BuiltinOptions::None },
        ],
    };
    let m = Arc::new(TfliteModel::parse(build_tflite_model(&[sg], &[]).into()).unwrap());
    let p = PreparedSubgraph::prepare(m, None).unwrap();
    // x=[1,2,3,4,5,6] -> r=[[1,2,3],[4,5,6]] -> tr=[[1,4],[2,5],[3,6]] -> sl=[[2,5],[3,6]]
    // split_v+concat swaps rows -> cat=[[3,6],[2,5]] -> sq_diff(cat, sl)=[[1,1],[1,1]]
    // padv2 left col 9.0 -> [[9,3,6],[9,2,5]] -> quant(0.5)->dequant exact!
    let o = p.run(&[TensorValue::from_f32(vec![6], vec![1.0, 2.0, 3.0, 4.0, 5.0, 6.0]).unwrap()]).unwrap();
    assert_eq!(o[0].as_f32().unwrap(), &[3.0, 6.0, 2.0, 5.0]);
    assert_eq!(o[1].as_f32().unwrap(), &[1.0, 1.0, 1.0, 1.0]);
    assert_eq!(o[2].as_f32().unwrap(), &[9.0, 3.0, 6.0, 9.0, 2.0, 5.0]);

    // 2. GELU exact erf vs tanh-approx + SELECT_V2 broadcasting + SHAPE + TILE
    let sg2 = TestSubgraph {
        name: "gelu_sel".into(),
        tensors: vec![
            TestTensor::activation("x", &[3], TensorType::Float32),               // 0
            TestTensor::activation("g_exact", &[3], TensorType::Float32),         // 1
            TestTensor::const_f32("zero", &[1], &[0.0]),                          // 2
            TestTensor::activation("cond", &[3], TensorType::Bool),               // 3
            TestTensor::activation("sel", &[3], TensorType::Float32),             // 4
            TestTensor::activation("shp", &[1], TensorType::Int32),               // 5
            TestTensor::const_i32("m2", &[1], &[2]),                              // 6
            TestTensor::activation("tiled", &[2], TensorType::Int32),             // 7
        ],
        inputs: vec![0],
        outputs: vec![1, 4, 7],
        ops: vec![
            TestOp { code: BuiltinOperator::Gelu, inputs: vec![0], outputs: vec![1], options: BuiltinOptions::Gelu { approximate: false } },
            TestOp { code: BuiltinOperator::Greater, inputs: vec![0, 2], outputs: vec![3], options: BuiltinOptions::None },
            TestOp { code: BuiltinOperator::SelectV2, inputs: vec![3, 1, 2], outputs: vec![4], options: BuiltinOptions::None },
            TestOp { code: BuiltinOperator::Shape, inputs: vec![0], outputs: vec![5], options: BuiltinOptions::Shape { out_type: Some(TensorType::Int32) } },
            TestOp { code: BuiltinOperator::Tile, inputs: vec![5, 6], outputs: vec![7], options: BuiltinOptions::None },
        ],
    };
    let m2 = Arc::new(TfliteModel::parse(build_tflite_model(&[sg2], &[]).into()).unwrap());
    let p2 = PreparedSubgraph::prepare(m2, None).unwrap();
    let o2 = p2.run(&[TensorValue::from_f32(vec![3], vec![-1.0, 0.0, 1.0]).unwrap()]).unwrap();
    let ge = o2[0].as_f32().unwrap();
    // Exact GELU(-1) ≈ -0.15865525, GELU(0) = 0, GELU(1) ≈ 0.84134475
    assert!((ge[0] - (-0.15865525)).abs() < 1e-5 && ge[1].abs() < 1e-6 && (ge[2] - 0.84134475).abs() < 1e-5, "{ge:?}");
    let sv = o2[1].as_f32().unwrap();
    assert_eq!(sv[0], 0.0);
    assert_eq!(sv[1], 0.0);
    assert!((sv[2] - ge[2]).abs() < 1e-6);
    assert_eq!(o2[2].data, TensorData::I32(vec![3, 3]));

    // 3. SentencePiece precompiled_charsmap Darts-clone trie test: maps "X" -> "warm"
    // Root unit at 0: offset=1 (node_pos ^ 1 ^ b'X' = 1 ^ 88 = 89).
    // Node at 89: label = b'X', has_leaf = 1, offset = 1 -> leaf_pos = 89 ^ 1 = 88 -> value = 0 ("warm\0").
    let mut trie = vec![0u32; 96];
    trie[0] = 1u32 << 10; // offset = 1
    trie[89] = (1u32 << 10) | (1u32 << 8) | u32::from(b'X'); // offset=1, has_leaf=1, label='X'
    trie[88] = 0; // pool offset 0 -> "warm\0"
    let mut cmap = Vec::new();
    cmap.extend_from_slice(&((trie.len() * 4) as u32).to_le_bytes());
    for u in trie {
        cmap.extend_from_slice(&u.to_le_bytes());
    }
    cmap.extend_from_slice(b"warm\0");
    let cm_bytes = SpmSpec {
        model_type: ModelType::Unigram,
        pieces: vec![
            ("<unk>".into(), 0.0, PieceType::Unknown),
            ("\u{2581}warm".into(), -1.0, PieceType::Normal),
        ],
        byte_fallback: false,
        unk_id: 0,
        bos_id: -1,
        eos_id: -1,
        pad_id: -1,
        add_dummy_prefix: true,
        remove_extra_whitespaces: true,
        escape_whitespaces: true,
        normalizer_name: String::new(),
        precompiled_charsmap: cmap,
    }
    .build();
    let cm_tok = SentencePieceTokenizer::from_proto_bytes(&cm_bytes).unwrap();
    assert_eq!(cm_tok.encode("X", false, false), vec![1], "precompiled_charsmap maps 'X' -> '▁warm'");
}
