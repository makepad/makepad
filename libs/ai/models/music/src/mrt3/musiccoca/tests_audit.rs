#![forbid(unsafe_code)]

//! Targeted adversarial regression tests covering every security, numeric, and spec
//! edge case verified during the two-sided audit of MusicCoCa Slice 3.

use super::eval::{PreparedSubgraph, TensorData, TensorValue};
use super::flatbuf::{
    ActivationFunction, BuiltinOperator, BuiltinOptions, Padding, TensorType, TfliteModel,
};
use super::frontend::{downmix_to_mono, resample_mono, AudioFrontendSpec};
use super::spm::{ModelType, PieceType, SentencePieceTokenizer};
use super::tests_builder::{
    build_tflite_model, SpmSpec, TestOp, TestSignature, TestSubgraph, TestTensor,
};
use super::{MusicCoCaConditioner, MusicCoCaConfig, MusicCoCaError};
use crate::mrt3::style::{style_input_from_prompt, MulanRvqQuantizer, StyleConditioner};
use crate::mrt3::{StyleBlendSource, WeightedStyle};
use std::sync::Arc;

fn run_single(sg: TestSubgraph, inputs: &[TensorValue]) -> Result<Vec<TensorValue>, MusicCoCaError> {
    let model = Arc::new(TfliteModel::parse(build_tflite_model(&[sg], &[]).into())?);
    let prep = PreparedSubgraph::prepare(model, None)?;
    prep.run(inputs)
}

#[test]
fn musiccoca_audit_range_strided_slice_and_overflow_guards() {
    // 1. RANGE: empty operand rejected cleanly (no index panic), F32 ULP non-progress bounded, I64 works!
    let empty_range = TestSubgraph {
        name: "range_empty".into(),
        tensors: vec![
            TestTensor::activation("start", &[0], TensorType::Int32),
            TestTensor::const_i32("limit", &[1], &[3]),
            TestTensor::const_i32("delta", &[1], &[1]),
            TestTensor::activation("out", &[0], TensorType::Int32),
        ],
        inputs: vec![0],
        outputs: vec![3],
        ops: vec![TestOp {
            code: BuiltinOperator::Range,
            inputs: vec![0, 1, 2],
            outputs: vec![3],
            options: BuiltinOptions::None,
        }],
    };
    assert!(matches!(
        run_single(empty_range, &[TensorValue::from_i32(vec![0], vec![]).unwrap()]),
        Err(MusicCoCaError::ShapeMismatch(_))
    ));

    // Float RANGE where 1e20 + 1.0 == 1e20 in f32 MUST NOT hang!
    let ulp_range = TestSubgraph {
        name: "range_ulp".into(),
        tensors: vec![
            TestTensor::const_f32("start", &[], &[1e20]),
            TestTensor::const_f32("limit", &[], &[1e20 + 1e14]),
            TestTensor::const_f32("delta", &[], &[1.0]),
            TestTensor::activation("out", &[1], TensorType::Float32),
        ],
        inputs: vec![],
        outputs: vec![3],
        ops: vec![TestOp {
            code: BuiltinOperator::Range,
            inputs: vec![0, 1, 2],
            outputs: vec![3],
            options: BuiltinOptions::None,
        }],
    };
    // Exceeds MAX_EVAL_ELEMENTS -> rejected immediately without hanging!
    assert!(matches!(run_single(ulp_range, &[]), Err(MusicCoCaError::ShapeMismatch(_))));

    // Valid I64 RANGE & F32 RANGE
    let ok_range = TestSubgraph {
        name: "range_ok".into(),
        tensors: vec![
            TestTensor::const_i64("s64", &[], &[10]),
            TestTensor::const_i64("l64", &[], &[2]),
            TestTensor::const_i64("d64", &[], &[-3]),
            TestTensor::activation("o64", &[3], TensorType::Int64),
            TestTensor::const_f32("sf", &[], &[0.5]),
            TestTensor::const_f32("lf", &[], &[2.0]),
            TestTensor::const_f32("df", &[], &[0.5]),
            TestTensor::activation("of", &[3], TensorType::Float32),
        ],
        inputs: vec![],
        outputs: vec![3, 7],
        ops: vec![
            TestOp { code: BuiltinOperator::Range, inputs: vec![0, 1, 2], outputs: vec![3], options: BuiltinOptions::None },
            TestOp { code: BuiltinOperator::Range, inputs: vec![4, 5, 6], outputs: vec![7], options: BuiltinOptions::None },
        ],
    };
    let ro = run_single(ok_range, &[]).unwrap();
    assert_eq!(ro[0].data, TensorData::I64(vec![10, 7, 4]));
    assert_eq!(ro[1].as_f32().unwrap(), &[0.5, 1.0, 1.5]);

    // 2. STRIDED_SLICE: out-of-domain ellipsis_mask, i64::MIN stride, and offset=true extreme end
    let bad_ellipsis = TestSubgraph {
        name: "ss_ellipsis".into(),
        tensors: vec![
            TestTensor::activation("x", &[4], TensorType::Int32),
            TestTensor::const_i32("b", &[1], &[0]),
            TestTensor::const_i32("e", &[1], &[4]),
            TestTensor::const_i32("s", &[1], &[1]),
            TestTensor::activation("y", &[4], TensorType::Int32),
        ],
        inputs: vec![0],
        outputs: vec![4],
        ops: vec![TestOp {
            code: BuiltinOperator::StridedSlice,
            inputs: vec![0, 1, 2, 3],
            outputs: vec![4],
            options: BuiltinOptions::StridedSlice {
                begin_mask: 0,
                end_mask: 0,
                ellipsis_mask: 1 << 5, // out-of-domain bit for n_specs=1!
                new_axis_mask: 0,
                shrink_axis_mask: 0,
                offset: false,
            },
        }],
    };
    assert!(matches!(
        run_single(bad_ellipsis, &[TensorValue::from_i32(vec![4], vec![1, 2, 3, 4]).unwrap()]),
        Err(MusicCoCaError::ShapeMismatch(_))
    ));

    let min_stride = TestSubgraph {
        name: "ss_min_stride".into(),
        tensors: vec![
            TestTensor::activation("x", &[4], TensorType::Int32),
            TestTensor::const_i64("b", &[1], &[3]),
            TestTensor::const_i64("e", &[1], &[0]),
            TestTensor::const_i64("s", &[1], &[i64::MIN]),
            TestTensor::activation("y", &[1], TensorType::Int32),
        ],
        inputs: vec![0],
        outputs: vec![4],
        ops: vec![TestOp {
            code: BuiltinOperator::StridedSlice,
            inputs: vec![0, 1, 2, 3],
            outputs: vec![4],
            options: BuiltinOptions::StridedSlice {
                begin_mask: 0,
                end_mask: 1,
                ellipsis_mask: 0,
                new_axis_mask: 0,
                shrink_axis_mask: 0,
                offset: false,
            },
        }],
    };
    let ms_out = run_single(min_stride, &[TensorValue::from_i32(vec![4], vec![10, 20, 30, 40]).unwrap()]).unwrap();
    assert_eq!(ms_out[0].data, TensorData::I32(vec![40]), "i64::MIN stride must not panic on negation");

    // 3. SPLIT_V i64::MAX size overflow rejected cleanly
    let bad_splitv = TestSubgraph {
        name: "splitv_ov".into(),
        tensors: vec![
            TestTensor::activation("x", &[4], TensorType::Float32),
            TestTensor::const_i64("sz", &[2], &[i64::MAX, 1]),
            TestTensor::const_i32("ax", &[], &[0]),
            TestTensor::activation("o0", &[2], TensorType::Float32),
            TestTensor::activation("o1", &[2], TensorType::Float32),
        ],
        inputs: vec![0],
        outputs: vec![3, 4],
        ops: vec![TestOp {
            code: BuiltinOperator::SplitV,
            inputs: vec![0, 1, 2],
            outputs: vec![3, 4],
            options: BuiltinOptions::SplitV { num_splits: 2 },
        }],
    };
    assert!(matches!(
        run_single(bad_splitv, &[TensorValue::from_f32(vec![4], vec![1.0; 4]).unwrap()]),
        Err(MusicCoCaError::ShapeMismatch(_))
    ));

    // 4. QUANTIZE rejects out-of-range zero_point and clamps huge x/scale cleanly
    let bad_zp = TestSubgraph {
        name: "quant_bad_zp".into(),
        tensors: vec![
            TestTensor::activation("x", &[2], TensorType::Float32),
            TestTensor::activation("q", &[2], TensorType::Int8).with_quant(vec![1.0], vec![999], 0),
        ],
        inputs: vec![0],
        outputs: vec![1],
        ops: vec![TestOp {
            code: BuiltinOperator::Quantize,
            inputs: vec![0],
            outputs: vec![1],
            options: BuiltinOptions::None,
        }],
    };
    assert!(matches!(
        run_single(bad_zp, &[TensorValue::from_f32(vec![2], vec![1.0, 2.0]).unwrap()]),
        Err(MusicCoCaError::NumericError(_))
    ));

    let extreme_q = TestSubgraph {
        name: "quant_clamp".into(),
        tensors: vec![
            TestTensor::activation("x", &[2], TensorType::Float32),
            TestTensor::activation("q", &[2], TensorType::Int8).with_quant(vec![1e-30], vec![0], 0),
        ],
        inputs: vec![0],
        outputs: vec![1],
        ops: vec![TestOp {
            code: BuiltinOperator::Quantize,
            inputs: vec![0],
            outputs: vec![1],
            options: BuiltinOptions::None,
        }],
    };
    let eq = run_single(extreme_q, &[TensorValue::from_f32(vec![2], vec![1e20, -1e20]).unwrap()]).unwrap();
    assert_eq!(eq[0].data, TensorData::I8(vec![127, -128]));
}

#[test]
fn musiccoca_audit_options_f16_pool_softmax_and_l2() {
    // 1. Real FlatBuffer empty-option tags: GREATER_EQUAL(45), LESS_EQUAL(46), ZEROS_LIKE(67),
    //    CAST with omitted out_data_type (falls back to output tensor dtype), and Float16 const concat!
    let sg = TestSubgraph {
        name: "tags_f16_cast".into(),
        tensors: vec![
            TestTensor::activation("x", &[2], TensorType::Float32),              // 0
            TestTensor::const_f16("h16", &[2], &[0x3C00, 0x4000]),               // 1: [1.0, 2.0] in f16!
            TestTensor::activation("ge", &[2], TensorType::Bool),                // 2
            TestTensor::activation("le", &[2], TensorType::Bool),                // 3
            TestTensor::activation("zl", &[2], TensorType::Float32),             // 4
            TestTensor::activation("cat", &[4], TensorType::Float32),            // 5
            TestTensor::activation("casted", &[4], TensorType::Int32),           // 6
        ],
        inputs: vec![0],
        outputs: vec![2, 3, 4, 6],
        ops: vec![
            TestOp { code: BuiltinOperator::GreaterEqual, inputs: vec![0, 1], outputs: vec![2], options: BuiltinOptions::Empty(45) },
            TestOp { code: BuiltinOperator::LessEqual, inputs: vec![0, 1], outputs: vec![3], options: BuiltinOptions::Empty(46) },
            TestOp { code: BuiltinOperator::ZerosLike, inputs: vec![0], outputs: vec![4], options: BuiltinOptions::Empty(67) },
            TestOp {
                code: BuiltinOperator::Concatenation,
                inputs: vec![0, 1],
                outputs: vec![5],
                options: BuiltinOptions::Concatenation { axis: 0, fused_activation: ActivationFunction::None },
            },
            TestOp {
                code: BuiltinOperator::Cast,
                inputs: vec![5],
                outputs: vec![6],
                // Omitted out_data_type -> must resolve from output tensor dtype (Int32)!
                options: BuiltinOptions::Cast { in_data_type: None, out_data_type: None },
            },
        ],
    };
    let out = run_single(sg, &[TensorValue::from_f32(vec![2], vec![1.0, 3.5]).unwrap()]).unwrap();
    assert_eq!(out[0].data, TensorData::Bool(vec![true, true]));
    assert_eq!(out[1].data, TensorData::Bool(vec![true, false]));
    assert_eq!(out[2].as_f32().unwrap(), &[0.0, 0.0]);
    assert_eq!(out[3].data, TensorData::I32(vec![1, 3, 1, 2]));

    // 2. POOL_2D with huge filter_width completes instantaneously (clipped to in-bounds window!)
    //    + SOFTMAX with negative beta + L2_NORMALIZATION on 1e20 vector (no overflow to NaN!)
    let sg2 = TestSubgraph {
        name: "pool_sm_l2".into(),
        tensors: vec![
            TestTensor::activation("img", &[1, 2, 2, 1], TensorType::Float32),
            TestTensor::activation("pooled", &[1, 1, 1, 1], TensorType::Float32),
            TestTensor::activation("logits", &[1, 2], TensorType::Float32),
            TestTensor::activation("sm_neg", &[1, 2], TensorType::Float32),
            TestTensor::activation("big", &[1, 2], TensorType::Float32),
            TestTensor::activation("big_l2", &[1, 2], TensorType::Float32),
        ],
        inputs: vec![0, 2, 4],
        outputs: vec![1, 3, 5],
        ops: vec![
            TestOp {
                code: BuiltinOperator::AveragePool2D,
                inputs: vec![0],
                outputs: vec![1],
                options: BuiltinOptions::Pool2D {
                    padding: Padding::Same,
                    stride_w: 2,
                    stride_h: 2,
                    filter_width: i32::MAX,
                    filter_height: i32::MAX,
                    fused_activation: ActivationFunction::None,
                },
            },
            TestOp {
                code: BuiltinOperator::Softmax,
                inputs: vec![2],
                outputs: vec![3],
                options: BuiltinOptions::Softmax { beta: -2.0 },
            },
            TestOp {
                code: BuiltinOperator::L2Normalization,
                inputs: vec![4],
                outputs: vec![5],
                options: BuiltinOptions::L2Norm { fused_activation: ActivationFunction::None },
            },
        ],
    };
    let o2 = run_single(
        sg2,
        &[
            TensorValue::from_f32(vec![1, 2, 2, 1], vec![2.0, 4.0, 6.0, 8.0]).unwrap(),
            TensorValue::from_f32(vec![1, 2], vec![100.0, 100.0]).unwrap(),
            TensorValue::from_f32(vec![1, 2], vec![3e20, 4e20]).unwrap(),
        ],
    )
    .unwrap();
    assert!((o2[0].as_f32().unwrap()[0] - 5.0).abs() < 1e-5, "huge filter clipped to 2x2 valid cells");
    assert_eq!(o2[1].as_f32().unwrap(), &[0.5, 0.5], "negative beta softmax subtracts max(beta*x)");
    let l2 = o2[2].as_f32().unwrap();
    assert!((l2[0] - 0.6).abs() < 1e-5 && (l2[1] - 0.8).abs() < 1e-5, "1e20 L2 norm={l2:?}");
}

#[test]
fn musiccoca_audit_spm_binding_blend_and_frontend() {
    // 1. PrecompiledCharsMap multi-char lookahead: "X " must map 'X' -> "warm" and NOT drop best on OOB!
    //    AND USER_DEFINED symbol containing internal spaces ("[MY TAG]") is preserved verbatim!
    let mut trie = vec![0u32; 96];
    trie[0] = 1u32 << 10;
    trie[89] = (1u32 << 10) | (1u32 << 8) | u32::from(b'X');
    trie[88] = 0;
    let mut cmap = Vec::new();
    cmap.extend_from_slice(&((trie.len() * 4) as u32).to_le_bytes());
    for u in trie {
        cmap.extend_from_slice(&u.to_le_bytes());
    }
    cmap.extend_from_slice(b"warm\0");
    let spm_bytes = SpmSpec {
        model_type: ModelType::Unigram,
        pieces: vec![
            ("<unk>".into(), 0.0, PieceType::Unknown),
            ("[MY TAG]".into(), 0.0, PieceType::UserDefined),
            ("\u{2581}warm".into(), -1.0, PieceType::Normal),
            ("\u{2581}jazz".into(), -1.0, PieceType::Normal),
        ],
        byte_fallback: false,
        unk_id: 0,
        bos_id: -1,
        eos_id: -1,
        pad_id: -1, // pad_id == None -> defaults pad token to 0, SAME as unk_id == 0!
        add_dummy_prefix: true,
        remove_extra_whitespaces: true,
        escape_whitespaces: true,
        normalizer_name: String::new(),
        precompiled_charsmap: cmap,
    }
    .build();
    let tok = SentencePieceTokenizer::from_proto_bytes(&spm_bytes).unwrap();
    assert_eq!(tok.encode("X jazz", false, false), vec![2, 3], "OOB lookahead keeps 'X' -> 'warm'");
    assert_eq!(tok.encode("[MY TAG] jazz", false, false), vec![1, 3], "spaced USER_DEFINED preserved");

    // 2. Two-input text graph with TF alphabetical order: slot 0 = "attention_mask", slot 1 = "input_ids"!
    //    Graph multiplies gathered token embedding by mask (cast to F32) so reversing slots or masking
    //    <unk> (ID 0) when pad_id == -1 would immediately yield a wrong/zero embedding!
    let dim = 4usize;
    let seq = 4usize;
    let emb_tbl = vec![
        1.0, 0.0, 0.0, 0.0, // tok 0 (<unk>): non-zero!
        0.0, 1.0, 0.0, 0.0, // tok 1 ([MY TAG])
        0.0, 0.0, 1.0, 0.0, // tok 2 (▁warm)
        0.0, 0.0, 0.0, 1.0, // tok 3 (▁jazz)
    ];
    let text_sg = TestSubgraph {
        name: "alpha_2in".into(),
        tensors: vec![
            TestTensor::activation("attention_mask", &[1, seq as i32], TensorType::Int32), // 0 (FIRST!)
            TestTensor::activation("input_ids", &[1, seq as i32], TensorType::Int32),      // 1 (SECOND!)
            TestTensor::const_f32("emb", &[4, dim as i32], &emb_tbl),                      // 2
            TestTensor::activation("g", &[1, seq as i32, dim as i32], TensorType::Float32),// 3
            TestTensor::activation("mf", &[1, seq as i32], TensorType::Float32),           // 4
            TestTensor::const_i32("exp_shape", &[3], &[1, seq as i32, 1]),                 // 5
            TestTensor::activation("m3", &[1, seq as i32, 1], TensorType::Float32),        // 6
            TestTensor::activation("masked", &[1, seq as i32, dim as i32], TensorType::Float32), // 7
            TestTensor::const_i32("ax1", &[1], &[1]),                                      // 8
            TestTensor::activation("out", &[1, dim as i32], TensorType::Float32),          // 9
        ],
        inputs: vec![0, 1],
        outputs: vec![9],
        ops: vec![
            TestOp { code: BuiltinOperator::Gather, inputs: vec![2, 1], outputs: vec![3], options: BuiltinOptions::Gather { axis: 0, batch_dims: 0 } },
            TestOp { code: BuiltinOperator::Cast, inputs: vec![0], outputs: vec![4], options: BuiltinOptions::Cast { in_data_type: Some(TensorType::Int32), out_data_type: Some(TensorType::Float32) } },
            TestOp { code: BuiltinOperator::Reshape, inputs: vec![4, 5], outputs: vec![6], options: BuiltinOptions::None },
            TestOp { code: BuiltinOperator::Mul, inputs: vec![3, 6], outputs: vec![7], options: BuiltinOptions::Mul { fused_activation: ActivationFunction::None } },
            TestOp { code: BuiltinOperator::Sum, inputs: vec![7, 8], outputs: vec![9], options: BuiltinOptions::Reducer { keep_dims: false } },
        ],
    };
    let sig = TestSignature {
        key: "encode_text".into(),
        subgraph_index: 0,
        inputs: vec![("attention_mask".into(), 0), ("input_ids".into(), 1)],
        outputs: vec![("embedding".into(), 9)],
    };
    let tflite: Arc<[u8]> = build_tflite_model(&[text_sg], &[sig]).into();
    let mut q_tbl = vec![0.0f32; 12 * (7 + 4) * dim];
    for i in 0..q_tbl.len() {
        q_tbl[i] = ((i as f32) * 0.17).sin();
    }
    let rvq = Arc::new(MulanRvqQuantizer::from_embedding_table(&q_tbl, 4, dim).unwrap());
    let cond = MusicCoCaConditioner::from_bytes(
        tflite,
        None,
        &spm_bytes,
        Some(rvq),
        MusicCoCaConfig::default(),
    )
    .unwrap();

    // Prompt "zzz" encodes to [<unk>=0], valid_len=1, padded with [0, 0, 0]!
    // Because mask uses valid_len=1 (NOT `t != 0`) AND binds attention_mask to slot 0,
    // slot 0 receives [1,0,0,0] and slot 1 receives [0,0,0,0] -> embedding [1, 0, 0, 0]!
    let emb_unk = cond.encode_text("zzz").unwrap();
    assert!((emb_unk[0] - 1.0).abs() < 1e-5 && emb_unk[1..].iter().all(|&v| v.abs() < 1e-5), "{emb_unk:?}");

    // Malformed "tokens:1,2" is rejected consistently (NOT text-encoded as prose)!
    let bad_tok = cond.resolve(&style_input_from_prompt("tokens:1,2")).unwrap();
    assert_eq!(bad_tok.tokens, [-1; 12]);
    assert!(bad_tok.warning.as_deref().unwrap_or("").contains("malformed tokens:"));

    // 3. WeightedBlend scale invariance (1e20 & 1e-20) and zero-weight skipping!
    let e_a = cond.encode_text("X").unwrap();
    let e_b = cond.encode_text("jazz").unwrap();
    let b_unit = MusicCoCaConditioner::blend_embeddings(&[(&e_a, 0.7), (&e_b, 0.3)]).unwrap();
    let b_huge = MusicCoCaConditioner::blend_embeddings(&[(&e_a, 0.7e20), (&e_b, 0.3e20)]).unwrap();
    let b_tiny = MusicCoCaConditioner::blend_embeddings(&[(&e_a, 0.7e-20), (&e_b, 0.3e-20)]).unwrap();
    for i in 0..dim {
        assert!((b_unit[i] - b_huge[i]).abs() < 1e-5 && (b_unit[i] - b_tiny[i]).abs() < 1e-5);
    }
    // Zero-weight AudioRef skipped cleanly even when audio encoder is absent!
    let skipped = cond
        .encode_weighted(&[
            WeightedStyle { source: StyleBlendSource::Text("jazz".into()), weight: 1.0 },
            WeightedStyle {
                source: StyleBlendSource::AudioRef {
                    pcm: Arc::from([0.0f32; 4]),
                    channels: 2,
                    sample_rate_hz: 48_000,
                },
                weight: 0.0,
            },
        ])
        .unwrap();
    assert_eq!(skipped, e_b);

    // 4. Frontend hardening: f64 downmix prevents f32 sum overflow, short clip resample keeps >= 1 sample,
    //    and invalid AudioFrontendSpec rejected at prepare/validate time!
    let huge_stereo = vec![f32::MAX * 0.75, f32::MAX * 0.75];
    let mono = downmix_to_mono(&huge_stereo, 2, 48_000).unwrap();
    assert!(mono[0].is_finite(), "f64 downmix must not overflow on large finite PCM");
    let short_res = resample_mono(&[0.5f32], 48_000, 16_000).unwrap();
    assert_eq!(short_res.len(), 1, "short clip resample must keep at least 1 sample");
    let bad_spec = AudioFrontendSpec::LogMel {
        sample_rate_hz: 16_000,
        n_fft: 512,
        hop_length: 160,
        n_mels: 64,
        f_min: 9_000.0, // > Nyquist 8000!
        f_max: 10_000.0,
        log_floor: 1e-6,
        expected_frames: 8,
        trailing_channel: true,
    };
    assert!(matches!(
        bad_spec.validate_against_shape(&[1, 8, 64, 1]),
        Err(MusicCoCaError::InvalidSignature(_))
    ));
}
