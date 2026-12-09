#![forbid(unsafe_code)]

//! Comprehensive tests for MusicCoCa Slice 3:
//! - Required gate: `tflite_flatbuffer_parser_rejects_malformed_and_runs_tiny_graph`
//! - Required gate: `musiccoca_style_conditioner_e2e_synthetic`
//! - Exhaustive kernel semantics & SentencePiece tokenizer edge-case tests.

use super::eval::{PreparedSubgraph, TensorValue};
use super::flatbuf::{
    ActivationFunction, BuiltinOperator, BuiltinOptions, Padding, TensorType, TfliteModel,
};
use super::spm::SentencePieceTokenizer;
use super::tests_builder::{
    build_tflite_model, make_test_spm, TestOp, TestSignature, TestSubgraph, TestTensor,
};
use super::{MusicCoCaConditioner, MusicCoCaConfig, MusicCoCaError};
use crate::mrt3::ops::gelu_approx;
use crate::mrt3::pipeline::{Mrt3Pipeline, MusicCoCaAttachStatus};
use crate::mrt3::style::{style_input_from_prompt, StyleConditioner};
use crate::mrt3::{
    Mrt3Config, Mrt3Control, Mrt3ExecMode, Mrt3WeightPrecision, StyleBlendSource, StyleInput,
    WeightedStyle, MRT3_FRAME_SAMPLES,
};
use std::sync::Arc;

// ---------------------------------------------------------------------------
// Independent hand-encoded raw TFL3 FlatBuffer fixture (NOT via FbBuilder!)
// Exercises:
// - SignatureDef on subgraph 1 (slot 4 = subgraph_index, slot 3 skipped!)
// - Permuted TensorMap indices (signature input points to tensor 2, output to tensor 3)
// - Shared vtable with NEGATIVE soffset (vtable placed AFTER the table!)
// - Extended BuiltinOperator GELU = 150 (deprecated_builtin_code = 127, builtin_code = 150)
// - Hand-computed non-constant output: y = GELU_approx(x)
// ---------------------------------------------------------------------------

fn hand_encoded_tfl3_subgraph1_gelu_neg_soffset() -> Vec<u8> {
    let mut b = vec![0u8; 4096];
    let w16 = |b: &mut [u8], at: usize, v: u16| b[at..at + 2].copy_from_slice(&v.to_le_bytes());
    let w32 = |b: &mut [u8], at: usize, v: u32| b[at..at + 4].copy_from_slice(&v.to_le_bytes());
    let wi32 = |b: &mut [u8], at: usize, v: i32| b[at..at + 4].copy_from_slice(&v.to_le_bytes());
    let wref = |b: &mut [u8], at: usize, target: usize| w32(b, at, (target - at) as u32);
    let wstr = |b: &mut [u8], at: usize, s: &str| {
        w32(b, at, s.len() as u32);
        b[at + 4..at + 4 + s.len()].copy_from_slice(s.as_bytes());
        b[at + 4 + s.len()] = 0;
    };

    // Header: root at 32, file identifier "TFL3"
    w32(&mut b, 0, 32);
    b[4..8].copy_from_slice(b"TFL3");

    // Root Model table at 32, its vtable placed AFTER at 80 (negative soffset = -48!).
    // Slots: 0 version:u32, 1 opcodes, 2 subgraphs, 4 buffers, 7 signature_defs
    wi32(&mut b, 32, 32i32 - 80i32); // soffset = -48 -> vtable = 32 - (-48) = 80
    w32(&mut b, 36, 3); // version = 3
    wref(&mut b, 40, 112); // operator_codes vec
    wref(&mut b, 44, 160); // subgraphs vec
    wref(&mut b, 48, 224); // buffers vec
    wref(&mut b, 52, 272); // signature_defs vec
    // Vtable at 80: len=20 (8 slots), table_len=24
    w16(&mut b, 80, 20);
    w16(&mut b, 82, 24);
    w16(&mut b, 84, 4);  // slot 0: version
    w16(&mut b, 86, 8);  // slot 1: operator_codes
    w16(&mut b, 88, 12); // slot 2: subgraphs
    w16(&mut b, 90, 0);  // slot 3: description absent
    w16(&mut b, 92, 16); // slot 4: buffers
    w16(&mut b, 94, 0);  // slot 5 absent
    w16(&mut b, 96, 0);  // slot 6 absent
    w16(&mut b, 98, 20); // slot 7: signature_defs

    // operator_codes vec at 112: 1 entry -> table at 128
    w32(&mut b, 112, 1);
    wref(&mut b, 116, 128);
    // OperatorCode table at 128, vtable at 144 (negative soffset = -16)
    wi32(&mut b, 128, 128 - 144);
    b[132] = 127; // deprecated_builtin_code = PLACEHOLDER_FOR_GREATER_OP_CODES
    wi32(&mut b, 136, 150); // builtin_code = GELU (150)
    w16(&mut b, 144, 12); // 4 slots
    w16(&mut b, 146, 12);
    w16(&mut b, 148, 4);  // slot 0: dep
    w16(&mut b, 150, 0);  // slot 1: custom absent
    w16(&mut b, 152, 0);  // slot 2: version default 1
    w16(&mut b, 154, 8);  // slot 3: builtin_code

    // subgraphs vec at 160: 2 entries -> sg0 at 176, sg1 at 512
    w32(&mut b, 160, 2);
    wref(&mut b, 164, 176);
    wref(&mut b, 168, 512);
    // Empty dummy sg0 at 176, vtable at 184 (negative soffset = -8)
    wi32(&mut b, 176, 176 - 184);
    w16(&mut b, 184, 4);
    w16(&mut b, 186, 4);

    // buffers vec at 224: 1 empty sentinel buffer at 240
    w32(&mut b, 224, 1);
    wref(&mut b, 228, 240);
    wi32(&mut b, 240, 240 - 248);
    w16(&mut b, 248, 4);
    w16(&mut b, 250, 4);

    // signature_defs vec at 272: 1 signature at 288
    w32(&mut b, 272, 1);
    wref(&mut b, 276, 288);
    // SignatureDef at 288, vtable at 320 (slot 0 inputs, slot 1 outputs, slot 2 key, slot 4 subgraph_index=1)
    wi32(&mut b, 288, 288 - 320);
    wref(&mut b, 292, 352); // inputs TensorMap vec
    wref(&mut b, 296, 400); // outputs TensorMap vec
    wref(&mut b, 300, 448); // signature_key string "gelu_sig"
    w32(&mut b, 304, 1);    // subgraph_index = 1!
    w16(&mut b, 320, 14);   // 5 slots
    w16(&mut b, 322, 20);
    w16(&mut b, 324, 4);    // slot 0: inputs
    w16(&mut b, 326, 8);    // slot 1: outputs
    w16(&mut b, 328, 12);   // slot 2: signature_key
    w16(&mut b, 330, 0);    // slot 3: deprecated_tag skipped
    w16(&mut b, 332, 16);   // slot 4: subgraph_index

    // Shared TensorMap vtable at 384 (both TensorMap tables at 368 and 416 share it: one +soff, one -soff!)
    w16(&mut b, 384, 8);
    w16(&mut b, 386, 12);
    w16(&mut b, 388, 4); // slot 0: name
    w16(&mut b, 390, 8); // slot 1: tensor_index

    // inputs TensorMap vec at 352 -> map at 368 (points to tensor_index = 2)
    w32(&mut b, 352, 1);
    wref(&mut b, 356, 368);
    wi32(&mut b, 368, 368 - 384); // negative soffset (-16)
    wref(&mut b, 372, 464);       // name "x"
    w32(&mut b, 376, 2);          // tensor_index = 2 (permuted!)

    // outputs TensorMap vec at 400 -> map at 416 (points to tensor_index = 3)
    w32(&mut b, 400, 1);
    wref(&mut b, 404, 416);
    wi32(&mut b, 416, 416 - 384); // positive soffset (+32) sharing SAME vtable!
    wref(&mut b, 420, 480);       // name "y"
    w32(&mut b, 424, 3);          // tensor_index = 3

    wstr(&mut b, 448, "gelu_sig");
    wstr(&mut b, 464, "x");
    wstr(&mut b, 480, "y");

    // Subgraph 1 at 512, vtable at 544
    wi32(&mut b, 512, 512 - 544);
    wref(&mut b, 516, 576); // tensors vec (4 tensors: 0,1 unused dummies; 2=input x; 3=output y)
    wref(&mut b, 520, 768); // sg.inputs = [2]
    wref(&mut b, 524, 784); // sg.outputs = [3]
    wref(&mut b, 528, 800); // sg.operators = [GELU(2 -> 3)]
    w16(&mut b, 544, 12);
    w16(&mut b, 546, 20);
    w16(&mut b, 548, 4);
    w16(&mut b, 550, 8);
    w16(&mut b, 552, 12);
    w16(&mut b, 554, 16);

    // 4 tensors in sg1 sharing one vtable at 720
    w16(&mut b, 720, 10); // 3 slots: 0 shape, 1 type, 2 buffer
    w16(&mut b, 722, 16);
    w16(&mut b, 724, 4);  // slot 0: shape
    w16(&mut b, 726, 8);  // slot 1: type (Float32 = 0)
    w16(&mut b, 728, 12); // slot 2: buffer = 0

    w32(&mut b, 576, 4);
    for i in 0..4 {
        let tpos = 608 + i * 24;
        wref(&mut b, 580 + i * 4, tpos);
        wi32(&mut b, tpos, (tpos as i32) - 720); // negative soffsets sharing vtable 720!
        wref(&mut b, tpos + 4, 736); // shared shape vec [1, 3]
        b[tpos + 8] = 0;             // Float32
        w32(&mut b, tpos + 12, 0);   // buffer 0
    }
    // shape vec [1, 3] at 736
    w32(&mut b, 736, 2);
    wi32(&mut b, 740, 1);
    wi32(&mut b, 744, 3);

    // sg.inputs = [2] at 768, sg.outputs = [3] at 784
    w32(&mut b, 768, 1);
    wi32(&mut b, 772, 2);
    w32(&mut b, 784, 1);
    wi32(&mut b, 788, 3);

    // sg.operators at 800 -> op0 at 816
    w32(&mut b, 800, 1);
    wref(&mut b, 804, 816);
    // Operator at 816: opcode_index=0, inputs=[2], outputs=[3], builtin_options_type=116 (GeluOptions), table at 912
    wi32(&mut b, 816, 816 - 848);
    w32(&mut b, 820, 0);    // opcode_index = 0
    wref(&mut b, 824, 880); // inputs = [2]
    wref(&mut b, 828, 896); // outputs = [3]
    b[832] = 116;           // GeluOptions tag
    wref(&mut b, 836, 912); // GeluOptions table
    w16(&mut b, 848, 14);   // 5 slots
    w16(&mut b, 850, 24);
    w16(&mut b, 852, 4);
    w16(&mut b, 854, 8);
    w16(&mut b, 856, 12);
    w16(&mut b, 858, 16);
    w16(&mut b, 860, 20);

    w32(&mut b, 880, 1);
    wi32(&mut b, 884, 2);
    w32(&mut b, 896, 1);
    wi32(&mut b, 900, 3);

    // GeluOptions table at 912: approximate = true (slot 0 = bool 1), vtable at 928
    wi32(&mut b, 912, 912 - 928);
    b[916] = 1; // approximate = true
    w16(&mut b, 928, 6);
    w16(&mut b, 930, 8);
    w16(&mut b, 932, 4);

    b.truncate(960);
    b
}

// ---------------------------------------------------------------------------
// Required Slice 3 Gate Test 1
// ---------------------------------------------------------------------------

#[test]
fn tflite_flatbuffer_parser_rejects_malformed_and_runs_tiny_graph() {
    // 1. Independent hand-encoded TFL3 fixture (subgraph 1, negative soffset, shared vtable, GELU=150).
    let raw_fixture = hand_encoded_tfl3_subgraph1_gelu_neg_soffset();
    let model = Arc::new(TfliteModel::parse(raw_fixture.clone().into()).expect("hand-encoded TFL3 parses"));
    assert_eq!(model.subgraphs.len(), 2);
    let sig = model.find_signature("gelu_sig").expect("signature_def parsed");
    assert_eq!(sig.subgraph_index, 1, "SignatureDef slot 4 selects subgraph 1");
    assert_eq!(sig.inputs[0].tensor_index, 2, "permuted input tensor index");
    assert_eq!(sig.outputs[0].tensor_index, 3, "permuted output tensor index");
    let prep = PreparedSubgraph::prepare(Arc::clone(&model), Some("gelu_sig")).unwrap();
    let inp = TensorValue::from_f32(vec![1, 3], vec![-1.5, 0.25, 2.0]).unwrap();
    let out = prep.run(&[inp]).unwrap();
    let got = out[0].as_f32().unwrap();
    for (&x, &y) in [-1.5f32, 0.25, 2.0].iter().zip(got) {
        assert!((y - gelu_approx(x)).abs() < 1e-6, "GELU({x})={y} vs {}", gelu_approx(x));
    }

    // 2. Malformed & adversarial FlatBuffer rejection battery (NEVER panics!).
    assert!(matches!(TfliteModel::parse(vec![].into()), Err(MusicCoCaError::MalformedFlatBuffer(_))));
    assert!(matches!(TfliteModel::parse(vec![0u8; 7].into()), Err(MusicCoCaError::MalformedFlatBuffer(_))));

    // Bad identifier "TFL2"
    let mut bad_ident = raw_fixture.clone();
    bad_ident[7] = b'2';
    assert!(matches!(TfliteModel::parse(bad_ident.into()), Err(MusicCoCaError::MalformedFlatBuffer(_))));

    // Wrong schema version
    let mut bad_ver = raw_fixture.clone();
    bad_ver[36..40].copy_from_slice(&2u32.to_le_bytes());
    assert!(matches!(TfliteModel::parse(bad_ver.into()), Err(MusicCoCaError::MalformedFlatBuffer(_))));

    // Truncated mid-file (every prefix length < full table extent rejected cleanly)
    for trunc in [8, 16, 40, 82, 300, 600, 900] {
        let res = TfliteModel::parse(raw_fixture[..trunc].to_vec().into());
        assert!(res.is_err(), "truncated {trunc}-byte TFL3 must fail cleanly");
    }

    // Zero vtable soffset (self-aliasing)
    let mut zero_soff = raw_fixture.clone();
    zero_soff[32..36].copy_from_slice(&0i32.to_le_bytes());
    assert!(matches!(TfliteModel::parse(zero_soff.into()), Err(MusicCoCaError::MalformedFlatBuffer(_))));

    // Overlapping vtable & table body (soffset = -4 -> vtable inside table!)
    let mut overlap = raw_fixture.clone();
    overlap[32..36].copy_from_slice(&(-4i32).to_le_bytes());
    assert!(matches!(TfliteModel::parse(overlap.into()), Err(MusicCoCaError::MalformedFlatBuffer(_))));

    // Field offset aliasing table soffset (slot 0 offset = 2 < 4)
    let mut alias_field = raw_fixture.clone();
    alias_field[84..86].copy_from_slice(&2u16.to_le_bytes());
    assert!(matches!(TfliteModel::parse(alias_field.into()), Err(MusicCoCaError::MalformedFlatBuffer(_))));

    // Self-pointing uoffset (rel = 0 < 4)
    let mut self_uoff = raw_fixture.clone();
    self_uoff[40..44].copy_from_slice(&0u32.to_le_bytes());
    assert!(matches!(TfliteModel::parse(self_uoff.into()), Err(MusicCoCaError::MalformedFlatBuffer(_))));

    // Missing NUL terminator on string "gelu_sig"
    let mut bad_str = raw_fixture.clone();
    bad_str[448 + 4 + 8] = b'X';
    assert!(matches!(TfliteModel::parse(bad_str.into()), Err(MusicCoCaError::MalformedFlatBuffer(_))));

    // Overflowing tensor shape [65536, 65536, 65536]
    let overflow_sg = TestSubgraph {
        name: "ov".into(),
        tensors: vec![TestTensor::activation("x", &[65536, 65536, 65536], TensorType::Float32)],
        inputs: vec![0],
        outputs: vec![0],
        ops: vec![],
    };
    let overflow_bytes = build_tflite_model(&[overflow_sg], &[]);
    assert!(matches!(
        TfliteModel::parse(overflow_bytes.into()),
        Err(MusicCoCaError::MalformedFlatBuffer(_))
    ));

    // Negative tensor dim
    let neg_sg = TestSubgraph {
        name: "neg".into(),
        tensors: vec![TestTensor::activation("x", &[1, -4], TensorType::Float32)],
        inputs: vec![0],
        outputs: vec![0],
        ops: vec![],
    };
    assert!(matches!(
        TfliteModel::parse(build_tflite_model(&[neg_sg], &[]).into()),
        Err(MusicCoCaError::MalformedFlatBuffer(_))
    ));

    // Unsupported opcode returns typed UnsupportedOp
    let unk_sg = TestSubgraph {
        name: "unk".into(),
        tensors: vec![
            TestTensor::activation("x", &[1, 2], TensorType::Float32),
            TestTensor::activation("y", &[1, 2], TensorType::Float32),
        ],
        inputs: vec![0],
        outputs: vec![1],
        ops: vec![TestOp {
            code: BuiltinOperator::Unknown(999),
            inputs: vec![0],
            outputs: vec![1],
            options: BuiltinOptions::None,
        }],
    };
    let unk_model = Arc::new(TfliteModel::parse(build_tflite_model(&[unk_sg], &[]).into()).unwrap());
    assert!(matches!(
        PreparedSubgraph::prepare(unk_model, None),
        Err(MusicCoCaError::UnsupportedOp { code: 999, .. })
    ));

    // Mismatched BuiltinOptions union tag (Conv2DOptions on ADD)
    let mismatch_sg = TestSubgraph {
        name: "mm".into(),
        tensors: vec![
            TestTensor::activation("a", &[1, 2], TensorType::Float32),
            TestTensor::activation("b", &[1, 2], TensorType::Float32),
            TestTensor::activation("c", &[1, 2], TensorType::Float32),
        ],
        inputs: vec![0, 1],
        outputs: vec![2],
        ops: vec![TestOp {
            code: BuiltinOperator::Add,
            inputs: vec![0, 1],
            outputs: vec![2],
            options: BuiltinOptions::Conv2D {
                padding: Padding::Same,
                stride_w: 1,
                stride_h: 1,
                fused_activation: ActivationFunction::None,
                dilation_w_factor: 1,
                dilation_h_factor: 1,
            },
        }],
    };
    let mm_model = Arc::new(TfliteModel::parse(build_tflite_model(&[mismatch_sg], &[]).into()).unwrap());
    assert!(matches!(
        PreparedSubgraph::prepare(mm_model, None),
        Err(MusicCoCaError::MalformedFlatBuffer(_))
    ));

    // Illegal optional -1 on ADD and unavailable operand (cyclic / out-of-order)
    let opt_sg = TestSubgraph {
        name: "bad_opt".into(),
        tensors: vec![
            TestTensor::activation("a", &[1, 2], TensorType::Float32),
            TestTensor::activation("c", &[1, 2], TensorType::Float32),
        ],
        inputs: vec![0],
        outputs: vec![1],
        ops: vec![TestOp {
            code: BuiltinOperator::Add,
            inputs: vec![0, -1],
            outputs: vec![1],
            options: BuiltinOptions::Add { fused_activation: ActivationFunction::None },
        }],
    };
    let opt_m = Arc::new(TfliteModel::parse(build_tflite_model(&[opt_sg], &[]).into()).unwrap());
    assert!(matches!(
        PreparedSubgraph::prepare(opt_m, None),
        Err(MusicCoCaError::MalformedFlatBuffer(_))
    ));

    let unavail_sg = TestSubgraph {
        name: "unavail".into(),
        tensors: vec![
            TestTensor::activation("a", &[1, 2], TensorType::Float32),
            TestTensor::activation("b", &[1, 2], TensorType::Float32),
            TestTensor::activation("c", &[1, 2], TensorType::Float32),
        ],
        inputs: vec![0],
        outputs: vec![2],
        ops: vec![TestOp {
            code: BuiltinOperator::Add,
            inputs: vec![0, 1],
            outputs: vec![2],
            options: BuiltinOptions::Add { fused_activation: ActivationFunction::None },
        }],
    };
    let unavail_m = Arc::new(TfliteModel::parse(build_tflite_model(&[unavail_sg], &[]).into()).unwrap());
    assert!(matches!(
        PreparedSubgraph::prepare(unavail_m, None),
        Err(MusicCoCaError::MalformedFlatBuffer(_))
    ));

    // 3. End-to-end multi-op FlatBuffer graph: GATHER -> MEAN -> FULLY_CONNECTED(no bias, -1!) -> GELU -> L2_NORM
    let embed_table: Vec<f32> = vec![
        1.0, 0.0, 0.5, -0.5, // tok 0
        0.0, 2.0, -1.0, 0.5, // tok 1
        -1.0, 1.0, 2.0, 1.0, // tok 2
    ];
    let fc_w: Vec<f32> = vec![
        1.0, 0.5, 0.0, -0.5,
        -0.5, 1.0, 0.5, 0.0,
        0.0, -0.5, 1.0, 0.5,
    ];
    let sg = TestSubgraph {
        name: "tiny_enc".into(),
        tensors: vec![
            TestTensor::activation("ids", &[1, 2], TensorType::Int32),       // 0
            TestTensor::const_f32("emb", &[3, 4], &embed_table),             // 1
            TestTensor::activation("gathered", &[1, 2, 4], TensorType::Float32), // 2
            TestTensor::const_i32("axis", &[1], &[1]),                       // 3
            TestTensor::activation("pooled", &[1, 4], TensorType::Float32),  // 4
            TestTensor::const_f32("fc_w", &[3, 4], &fc_w),                   // 5
            TestTensor::activation("proj", &[1, 3], TensorType::Float32),    // 6
            TestTensor::activation("act", &[1, 3], TensorType::Float32),     // 7
            TestTensor::activation("out", &[1, 3], TensorType::Float32),     // 8
        ],
        inputs: vec![0],
        outputs: vec![8],
        ops: vec![
            TestOp {
                code: BuiltinOperator::Gather,
                inputs: vec![1, 0],
                outputs: vec![2],
                options: BuiltinOptions::Gather { axis: 0, batch_dims: 0 },
            },
            TestOp {
                code: BuiltinOperator::Mean,
                inputs: vec![2, 3],
                outputs: vec![4],
                options: BuiltinOptions::Reducer { keep_dims: false },
            },
            TestOp {
                code: BuiltinOperator::FullyConnected,
                inputs: vec![4, 5, -1], // optional omitted bias (-1)
                outputs: vec![6],
                options: BuiltinOptions::FullyConnected {
                    fused_activation: ActivationFunction::None,
                    weights_format: 0,
                    keep_num_dims: true,
                    asymmetric_quantize_inputs: false,
                },
            },
            TestOp {
                code: BuiltinOperator::Gelu,
                inputs: vec![6],
                outputs: vec![7],
                options: BuiltinOptions::Gelu { approximate: true },
            },
            TestOp {
                code: BuiltinOperator::L2Normalization,
                inputs: vec![7],
                outputs: vec![8],
                options: BuiltinOptions::L2Norm { fused_activation: ActivationFunction::None },
            },
        ],
    };
    let bytes = build_tflite_model(&[sg], &[]);
    let m = Arc::new(TfliteModel::parse(bytes.into()).unwrap());
    let prep = PreparedSubgraph::prepare(m, None).unwrap();
    let res = prep.run(&[TensorValue::from_i32(vec![1, 2], vec![1, 2]).unwrap()]).unwrap();
    let got = res[0].as_f32().unwrap();

    // Independent hand computation:
    let mean = [-0.5f32, 1.5, 0.5, 0.75];
    let mut proj = [0.0f32; 3];
    for o in 0..3 {
        proj[o] = (0..4).map(|k| mean[k] * fc_w[o * 4 + k]).sum();
    }
    let act: Vec<f32> = proj.iter().map(|&z| gelu_approx(z)).collect();
    let norm = act.iter().map(|v| v * v).sum::<f32>().sqrt();
    let want: Vec<f32> = act.iter().map(|v| v / norm).collect();
    for (g, w) in got.iter().zip(&want) {
        assert!((g - w).abs() < 1e-5, "got {got:?} vs want {want:?}");
    }
}

// ---------------------------------------------------------------------------
// Required Slice 3 Gate Test 2
// ---------------------------------------------------------------------------

fn build_synthetic_musiccoca_text_tflite(vocab_size: usize, seq_len: usize, embed_dim: usize) -> Vec<u8> {
    let mut emb = vec![0.0f32; vocab_size * embed_dim];
    for t in 0..vocab_size {
        for d in 0..embed_dim {
            let phase = ((t + 1) * (d + 3)) as f32 * 0.37;
            emb[t * embed_dim + d] = phase.sin() * 0.5 + (phase * 0.5).cos() * 0.25;
        }
    }
    let mut fc_w = vec![0.0f32; embed_dim * embed_dim];
    for o in 0..embed_dim {
        for i in 0..embed_dim {
            fc_w[o * embed_dim + i] = if o == i { 0.8 } else { ((o * 7 + i * 13) as f32 * 0.19).sin() * 0.1 };
        }
    }
    let fc_b: Vec<f32> = (0..embed_dim).map(|d| (d as f32 * 0.11).cos() * 0.05).collect();
    let sg = TestSubgraph {
        name: "musiccoca_text".into(),
        tensors: vec![
            TestTensor::activation("token_ids", &[1, seq_len as i32], TensorType::Int32), // 0
            TestTensor::const_f32("vocab_emb", &[vocab_size as i32, embed_dim as i32], &emb), // 1
            TestTensor::activation("seq_emb", &[1, seq_len as i32, embed_dim as i32], TensorType::Float32), // 2
            TestTensor::const_i32("mean_axis", &[1], &[1]), // 3
            TestTensor::activation("pooled", &[1, embed_dim as i32], TensorType::Float32), // 4
            TestTensor::const_f32("proj_w", &[embed_dim as i32, embed_dim as i32], &fc_w), // 5
            TestTensor::const_f32("proj_b", &[embed_dim as i32], &fc_b), // 6
            TestTensor::activation("proj", &[1, embed_dim as i32], TensorType::Float32), // 7
            TestTensor::activation("embedding", &[1, embed_dim as i32], TensorType::Float32), // 8
        ],
        inputs: vec![0],
        outputs: vec![8],
        ops: vec![
            TestOp {
                code: BuiltinOperator::Gather,
                inputs: vec![1, 0],
                outputs: vec![2],
                options: BuiltinOptions::Gather { axis: 0, batch_dims: 0 },
            },
            TestOp {
                code: BuiltinOperator::Mean,
                inputs: vec![2, 3],
                outputs: vec![4],
                options: BuiltinOptions::Reducer { keep_dims: false },
            },
            TestOp {
                code: BuiltinOperator::FullyConnected,
                inputs: vec![4, 5, 6],
                outputs: vec![7],
                options: BuiltinOptions::FullyConnected {
                    fused_activation: ActivationFunction::Tanh,
                    weights_format: 0,
                    keep_num_dims: true,
                    asymmetric_quantize_inputs: false,
                },
            },
            TestOp {
                code: BuiltinOperator::L2Normalization,
                inputs: vec![7],
                outputs: vec![8],
                options: BuiltinOptions::L2Norm { fused_activation: ActivationFunction::None },
            },
        ],
    };
    let sig = TestSignature {
        key: "encode_text".into(),
        subgraph_index: 0,
        inputs: vec![("token_ids".into(), 0)],
        outputs: vec![("embedding".into(), 8)],
    };
    build_tflite_model(&[sg], &[sig])
}

fn build_synthetic_musiccoca_audio_tflite(frames: usize, mels: usize, embed_dim: usize) -> Vec<u8> {
    let conv_c = 4usize;
    let mut conv_w = vec![0.0f32; conv_c * 3 * 3];
    for oc in 0..conv_c {
        for k in 0..9 {
            conv_w[oc * 9 + k] = ((oc * 11 + k * 5) as f32 * 0.43).cos() * 0.2;
        }
    }
    let conv_b = vec![0.05f32; conv_c];
    let mut fc_w = vec![0.0f32; embed_dim * conv_c];
    for o in 0..embed_dim {
        for c in 0..conv_c {
            fc_w[o * conv_c + c] = ((o * 5 + c * 17 + 1) as f32 * 0.31).sin() * 0.4;
        }
    }
    let fc_b: Vec<f32> = (0..embed_dim).map(|d| ((d + 1) as f32 * 0.13).sin() * 0.02).collect();
    let sg = TestSubgraph {
        name: "musiccoca_audio".into(),
        tensors: vec![
            TestTensor::activation("log_mel", &[1, frames as i32, mels as i32, 1], TensorType::Float32), // 0
            TestTensor::const_f32("conv_w", &[conv_c as i32, 3, 3, 1], &conv_w), // 1
            TestTensor::const_f32("conv_b", &[conv_c as i32], &conv_b), // 2
            TestTensor::activation("conv_out", &[1, frames as i32, mels as i32, conv_c as i32], TensorType::Float32), // 3
            TestTensor::activation("pool_out", &[1, (frames / 2) as i32, (mels / 2) as i32, conv_c as i32], TensorType::Float32), // 4
            TestTensor::const_i32("axes", &[2], &[1, 2]), // 5
            TestTensor::activation("gap", &[1, conv_c as i32], TensorType::Float32), // 6
            TestTensor::const_f32("fc_w", &[embed_dim as i32, conv_c as i32], &fc_w), // 7
            TestTensor::const_f32("fc_b", &[embed_dim as i32], &fc_b), // 8
            TestTensor::activation("proj", &[1, embed_dim as i32], TensorType::Float32), // 9
            TestTensor::activation("embedding", &[1, embed_dim as i32], TensorType::Float32), // 10
        ],
        inputs: vec![0],
        outputs: vec![10],
        ops: vec![
            TestOp {
                code: BuiltinOperator::Conv2D,
                inputs: vec![0, 1, 2],
                outputs: vec![3],
                options: BuiltinOptions::Conv2D {
                    padding: Padding::Same,
                    stride_w: 1,
                    stride_h: 1,
                    fused_activation: ActivationFunction::Relu,
                    dilation_w_factor: 1,
                    dilation_h_factor: 1,
                },
            },
            TestOp {
                code: BuiltinOperator::AveragePool2D,
                inputs: vec![3],
                outputs: vec![4],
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
                code: BuiltinOperator::Mean,
                inputs: vec![4, 5],
                outputs: vec![6],
                options: BuiltinOptions::Reducer { keep_dims: false },
            },
            TestOp {
                code: BuiltinOperator::FullyConnected,
                inputs: vec![6, 7, 8],
                outputs: vec![9],
                options: BuiltinOptions::FullyConnected {
                    fused_activation: ActivationFunction::None,
                    weights_format: 0,
                    keep_num_dims: true,
                    asymmetric_quantize_inputs: false,
                },
            },
            TestOp {
                code: BuiltinOperator::L2Normalization,
                inputs: vec![9],
                outputs: vec![10],
                options: BuiltinOptions::L2Norm { fused_activation: ActivationFunction::None },
            },
        ],
    };
    let sig = TestSignature {
        key: "encode_audio".into(),
        subgraph_index: 0,
        inputs: vec![("log_mel".into(), 0)],
        outputs: vec![("embedding".into(), 10)],
    };
    build_tflite_model(&[sg], &[sig])
}

#[test]
fn musiccoca_style_conditioner_e2e_synthetic() {
    let mut pipeline = Mrt3Pipeline::from_synthetic_test(
        Mrt3Config::tiny_test(),
        Mrt3WeightPrecision::F32,
        19,
    )
    .unwrap();
    pipeline.exec = Mrt3ExecMode::CpuOnly;
    let dim = pipeline.mulan_rvq.dim();
    assert_eq!(dim, 32);

    let spm_bytes = make_test_spm(true);
    let spm_tmp = SentencePieceTokenizer::from_proto_bytes(&spm_bytes).unwrap();
    let text_bytes: Arc<[u8]> = build_synthetic_musiccoca_text_tflite(spm_tmp.vocab_size(), 8, dim).into();
    let audio_bytes: Arc<[u8]> = build_synthetic_musiccoca_audio_tflite(8, 16, dim).into();

    let cfg = MusicCoCaConfig {
        prompt_cache_capacity: 2,
        ..MusicCoCaConfig::default()
    };
    let cond = MusicCoCaConditioner::from_bytes(
        Arc::clone(&text_bytes),
        Some(Arc::clone(&audio_bytes)),
        &spm_bytes,
        Some(Arc::clone(&pipeline.mulan_rvq)),
        cfg.clone(),
    )
    .unwrap();
    assert!(cond.has_audio_encoder());

    // 1. Two distinct free-form text prompts produce distinct embeddings & 12 RVQ tokens.
    let e_jazz = cond.encode_text("warm analog jazz").unwrap();
    let e_dnb = cond.encode_text("fast breakbeat drums").unwrap();
    assert_eq!((e_jazz.len(), e_dnb.len()), (dim, dim));
    assert!((e_jazz.iter().map(|v| v * v).sum::<f32>().sqrt() - 1.0).abs() < 1e-5);
    assert_ne!(e_jazz, e_dnb, "distinct prompts must produce distinct embeddings");

    let r_jazz = cond.resolve(&style_input_from_prompt("warm analog jazz")).unwrap();
    let r_dnb = cond.resolve(&StyleInput::Text("fast breakbeat drums".into())).unwrap();
    assert!(r_jazz.warning.is_none() && r_dnb.warning.is_none());
    assert!(r_jazz.tokens.iter().all(|&t| (0..32).contains(&t)));
    assert_ne!(r_jazz.tokens, r_dnb.tokens, "distinct prompts must yield distinct RVQ tokens");

    // 2. Bounded LRU prompt cache: repeat hits, 3rd prompt evicts oldest.
    let stats_before = cond.prompt_cache_stats();
    assert_eq!(stats_before.entries, 2);
    assert_eq!(stats_before.hits, 2, "resolve calls hit cache populated by encode_text");
    let _ = cond.encode_text("warm analog jazz").unwrap();
    assert_eq!(cond.prompt_cache_stats().hits, 3);
    let _ = cond.encode_text("analog drums").unwrap(); // evicts "fast breakbeat drums" (LRU)
    assert_eq!(cond.prompt_cache_stats().entries, 2);
    let misses_before = cond.prompt_cache_stats().misses;
    let _ = cond.encode_text("fast breakbeat drums").unwrap(); // was evicted -> miss
    assert_eq!(cond.prompt_cache_stats().misses, misses_before + 1);

    // 3. Two distinct 48 kHz stereo reference clips produce distinct embeddings & RVQ tokens.
    let make_stereo = |freq_hz: f32| -> Arc<[f32]> {
        let frames = 48_000 / 4; // 250 ms @ 48 kHz
        let mut pcm = Vec::with_capacity(frames * 2);
        for i in 0..frames {
            let t = i as f32 / 48_000.0;
            let s = 0.5 * (2.0 * std::f32::consts::PI * freq_hz * t).sin();
            pcm.push(s);
            pcm.push(0.8 * s);
        }
        pcm.into()
    };
    let clip_low = make_stereo(180.0);
    let clip_high = make_stereo(3_600.0);
    let e_low = cond.encode_audio(&clip_low, 2, 48_000).unwrap();
    let e_high = cond.encode_audio(&clip_high, 2, 48_000).unwrap();
    assert_ne!(e_low, e_high, "low vs high frequency audio clips must produce distinct embeddings");
    let r_low = cond
        .resolve(&StyleInput::AudioRef {
            pcm: Arc::clone(&clip_low),
            channels: 2,
            sample_rate_hz: 48_000,
        })
        .unwrap();
    let r_high = cond
        .resolve(&StyleInput::AudioRef {
            pcm: Arc::clone(&clip_high),
            channels: 2,
            sample_rate_hz: 48_000,
        })
        .unwrap();
    assert!(r_low.warning.is_none() && r_high.warning.is_none());
    assert_ne!(r_low.tokens, r_high.tokens);

    // 4. Weighted text + audio blend matches independent calculation & RVQ quantization.
    let blend_input = StyleInput::WeightedBlend(vec![
        WeightedStyle {
            source: StyleBlendSource::Text("warm analog jazz".into()),
            weight: 0.7,
        },
        WeightedStyle {
            source: StyleBlendSource::AudioRef {
                pcm: Arc::clone(&clip_high),
                channels: 2,
                sample_rate_hz: 48_000,
            },
            weight: 0.3,
        },
    ]);
    let r_blend = cond.resolve(&blend_input).unwrap();
    assert!(r_blend.warning.is_none());
    let mut expected_emb: Vec<f32> = e_jazz.iter().zip(&e_high).map(|(a, b)| 0.7 * a + 0.3 * b).collect();
    let norm = expected_emb.iter().map(|v| v * v).sum::<f32>().sqrt();
    expected_emb.iter_mut().for_each(|v| *v /= norm);
    let expected_tokens = pipeline.mulan_rvq.quantize(&expected_emb).unwrap();
    assert_eq!(r_blend.tokens, expected_tokens, "weighted blend matches independent calculation");

    // 5. Legacy modes (Masked, Tokens, Embedding768) preserved cleanly.
    assert_eq!(cond.resolve(&StyleInput::Masked).unwrap().tokens, [-1; 12]);
    let direct = [1, 2, 3, -1, 4, 5, 6, 7, 8, 9, 10, 11];
    assert_eq!(cond.resolve(&StyleInput::Tokens(direct)).unwrap().tokens, direct);
    assert_eq!(
        cond.resolve(&StyleInput::Embedding768(expected_emb.clone())).unwrap().tokens,
        expected_tokens
    );

    // 6. On-disk directory loading matches in-memory loading bit-for-bit, and absent/corrupt falls back cleanly.
    let tmp = std::env::temp_dir().join(format!(
        "makepad_musiccoca_e2e_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let absent = tmp.join("does_not_exist");
    assert_eq!(pipeline.try_attach_musiccoca_dir(&absent), MusicCoCaAttachStatus::NotPresent);

    let corrupt_dir = tmp.join("corrupt");
    std::fs::create_dir_all(&corrupt_dir).unwrap();
    std::fs::write(corrupt_dir.join("text_encoder.tflite"), b"broken").unwrap();
    std::fs::write(corrupt_dir.join("spm.model"), b"broken").unwrap();
    assert!(matches!(
        pipeline.try_attach_musiccoca_dir(&corrupt_dir),
        MusicCoCaAttachStatus::FallbackWarning(_)
    ));

    let valid_dir = tmp.join("valid");
    std::fs::create_dir_all(&valid_dir).unwrap();
    std::fs::write(valid_dir.join("text_encoder.tflite"), &*text_bytes).unwrap();
    std::fs::write(valid_dir.join("audio_encoder.tflite"), &*audio_bytes).unwrap();
    std::fs::write(valid_dir.join("spm.model"), &spm_bytes).unwrap();
    assert_eq!(
        pipeline.try_attach_musiccoca_dir(&valid_dir),
        MusicCoCaAttachStatus::Attached { has_audio_encoder: true }
    );

    // Drive a real Mrt3StreamSession frame with text + audio blend and NaN safety.
    let mut sess = pipeline.new_session(42).unwrap();
    let frame = vec![0.1f32; MRT3_FRAME_SAMPLES * 2];
    let ctrl_text = Mrt3Control {
        temperature: 0.0,
        style: StyleInput::Preset("warm analog jazz".into()),
        ..Mrt3Control::default()
    };
    let o1 = sess.step_frame(Some(&frame), &ctrl_text).unwrap();
    assert_eq!(o1.style_tokens, r_jazz.tokens, "disk-loaded pipeline matches in-memory tokens");
    assert!(o1.style_warning.is_none());

    // Invalid audio ref (NaN sample) falls back to masked with warning without breaking the session!
    let bad_audio = Mrt3Control {
        temperature: 0.0,
        style: StyleInput::AudioRef {
            pcm: Arc::from([f32::NAN, 0.0]),
            channels: 2,
            sample_rate_hz: 48_000,
        },
        ..Mrt3Control::default()
    };
    let o2 = sess.step_frame(Some(&frame), &bad_audio).unwrap();
    assert_eq!(o2.style_tokens, [-1; 12]);
    assert!(o2.style_warning.is_some());
    assert!(o2.pcm_stereo.iter().all(|v| v.is_finite()));

    // Stable Arc<[f32]> AudioRef matches cache key in O(1) ptr_eq and NaN cache key hits cleanly.
    assert!(bad_audio.style.same_cache_key(&bad_audio.style));
    let _ = std::fs::remove_dir_all(&tmp);
}

