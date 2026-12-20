#![forbid(unsafe_code)]
use makepad_ai_accel::*;
use std::sync::Arc;

fn spec(shape: &[usize]) -> TensorSpec {
    TensorSpec::dense(shape, StorageEncoding::F32).unwrap()
}

fn node(op: Op, ids: &[usize]) -> Node {
    Node { op, inputs: ids.iter().copied().map(ValueId).collect() }
}

fn tensor(shape: &[usize], data: &[f32]) -> Tensor { Tensor::new(shape, data).unwrap() }

fn weights(parts: &[&[f32]]) -> Weights {
    Weights::new([1; 32], parts.iter().map(|w| {
        w.iter().flat_map(|x| x.to_le_bytes()).collect::<Arc<[u8]>>()
    }).collect())
}

fn graph(inputs: Vec<TensorSpec>, nodes: Vec<Node>) -> NeuralGraph {
    let output = ValueId(inputs.len() + nodes.len() - 1);
    NeuralGraph { inputs, nodes, outputs: vec![output], ..NeuralGraph::default() }
}

fn attention(heads: usize) -> Attention {
    Attention { heads, causal: false, padding_mask: false, valid_lengths: false }
}

#[test]
fn mini_whisper_encoder_block() {
    // Convolution stem, pre-norm self attention, projection and residual.
    let encoder = NeuralGraph {
        inputs: vec![spec(&[1, 3, 1])],
        weights: vec![spec(&[2, 3, 1]), spec(&[2, 2])],
        nodes: vec![
            node(Op::Conv1d {
                axis: ConvAxis { pad_before: 1, pad_after: 1, ..ConvAxis::default() }, groups: 1,
            }, &[0, 1]),
            node(Op::Gelu, &[3]),
            node(Op::LayerNorm { epsilon: 1e-5 }, &[4]),
            node(Op::Attention(attention(1)), &[5, 5, 5]),
            node(Op::Conv1x1, &[6, 2]),
            node(Op::Add, &[4, 7]),
            node(Op::Softmax, &[8]),
        ],
        outputs: vec![ValueId(3), ValueId(6), ValueId(9)],
        ..NeuralGraph::default()
    };
    let w = weights(&[&[1., 0., 1., 0., 1., 0.], &[1., 2., 0.25, 1.]]);
    let mut exec = ReferenceExecutor::new(encoder, w).unwrap();
    let result = exec.run(&[tensor(&[1, 3, 1], &[1., 2., -1.])], &CancelToken::default()).unwrap();
    let shape = &[1, 3, 2];
    assert!(result[0].close_to(&tensor(shape, &[2., 1., 0., 2., 2., -1.]), 0., 0.));
    assert!(result[1].close_to(&tensor(shape, &[
        0.9425772, -0.9425772, -0.7885599, 0.7885599, 0.9425791, -0.9425791,
    ]), 1e-6, 1e-6));
    assert!(result[2].close_to(&tensor(shape, &[
        0.7063581, 0.2936419, 0.147109, 0.852891, 0.8673537, 0.1326463,
    ]), 1e-6, 1e-6));
}

#[test]
fn causal_attention_with_padding_and_per_batch_lengths() {
    let op = Op::Attention(Attention { heads: 2, causal: true, padding_mask: true, valid_lengths: true });
    let q = spec(&[2, 3, 2]);
    let kv = spec(&[2, 4, 2]);
    let g = graph(vec![q, kv.clone(), kv, spec(&[2, 4]), spec(&[2, 2])],
        vec![node(op, &[0, 1, 2, 3, 4])]);
    let mut exec = ReferenceExecutor::new(g, weights(&[])).unwrap();
    let mut inputs = [
        tensor(&[2, 3, 2], &[0.; 12]), tensor(&[2, 4, 2], &[0.; 16]),
        tensor(&[2, 4, 2], &[2., 4., 6., 8., 99., 99., 99., 99., f32::NAN, 1., 3., 5., 7., 9., 9., 9.]),
        tensor(&[2, 4], &[1., 1., 1., 1., 0., 1., 1., 1.]),
        tensor(&[2, 2], &[3., 2., 2., 3.]),
    ];
    let cancel = CancelToken::default();
    let result = exec.run(&inputs, &cancel).unwrap();
    assert_eq!(&*result[0].data, &[2., 4., 4., 6., 4., 6., 0., 0., 3., 5., 0., 0.]);
    for bad in [5., -1., 1.5, f32::NAN] {
        inputs[4] = tensor(&[2, 2], &[3., bad, 2., 3.]);
        assert_eq!(exec.run(&inputs, &cancel).unwrap_err(), AccelError::InvalidShape);
    }
}

#[test]
fn streaming_step_commits_atomically_and_resets() {
    let x = spec(&[1, 1, 1]);
    let mut g = graph(vec![x.clone(), spec(&[1, 1])], vec![
        node(Op::StateRead(0), &[]),
        node(Op::Add, &[0, 2]),
        node(Op::StateWrite(0), &[3]),
        node(Op::Attention(Attention { padding_mask: true, ..attention(1) }), &[0, 0, 4, 1]),
    ]);
    g.states.push(x);
    let mut exec = ReferenceExecutor::new(g, weights(&[])).unwrap();
    let step = |exec: &mut ReferenceExecutor, mask, token: &CancelToken| {
        exec.run(&[tensor(&[1, 1, 1], &[2.]), tensor(&[1, 1], &[mask])], token)
            .map(|r| r[0].data[0])
    };
    let live = CancelToken::default();
    let stopped = CancelToken::default();
    stopped.clone().cancel();
    assert_eq!(step(&mut exec, 1., &live), Ok(2.));
    assert_eq!(step(&mut exec, 1., &stopped), Err(AccelError::Cancelled));
    // The failed operation occurs after StateWrite.
    assert_eq!(step(&mut exec, 2., &live), Err(AccelError::InvalidShape));
    assert_eq!(step(&mut exec, 1., &live), Ok(4.));
    exec.reset();
    assert_eq!(step(&mut exec, 1., &live), Ok(2.));
}

#[test]
fn matmul_silu_mul_and_extreme_logits() {
    let mut g = graph(vec![spec(&[2, 3]), spec(&[3, 2])], vec![
        node(Op::MatMul, &[0, 1]), node(Op::Silu, &[2]), node(Op::Mul, &[2, 3]),
        node(Op::Softmax, &[2]),
    ]);
    g.outputs = vec![ValueId(2), ValueId(4), ValueId(5)];
    let mut exec = ReferenceExecutor::new(g, weights(&[])).unwrap();
    let inputs = [tensor(&[2, 3], &[1., 0., 1., 0., 1000., 0.]),
        tensor(&[3, 2], &[1., -2., 1., 1., 1., 1.])];
    let outputs = exec.run(&inputs, &CancelToken::default()).unwrap();
    assert_eq!(&*outputs[0].data, &[2., -1., 1000., 1000.]);
    assert!(close(outputs[1].data[0], 3.5231883, 1e-6, 0.));
    assert!(close(outputs[1].data[1], 0.2689414, 1e-6, 0.));
    assert_eq!(&outputs[2].data[2..], &[0.5, 0.5]);
    assert!(!close(f32::NAN, 0., 1., 1.));
    assert!(!close(f32::INFINITY, f32::INFINITY, 0., 0.));
    let wrong = [tensor(&[3, 2], &[1.; 6]), inputs[1].clone()];
    assert_eq!(exec.run(&wrong, &CancelToken::default()).unwrap_err(), AccelError::InvalidShape);
}

#[test]
fn grouped_spatial_convolution_and_axis_operations() {
    let g = graph(vec![spec(&[1, 2, 2, 2]), spec(&[2, 2, 1, 1])], vec![
        node(Op::Conv2d { axes: [ConvAxis::default(); 2], groups: 2 }, &[0, 1]),
        node(Op::Reshape(vec![2, 2]), &[2]),
        node(Op::Transpose(vec![1, 0]), &[3]),
        node(Op::Slice { axis: 1, start: 1, end: 2 }, &[4]),
        node(Op::Concat { axis: 1 }, &[5, 4]),
    ]);
    let mut exec = ReferenceExecutor::new(g, weights(&[])).unwrap();
    let outputs = exec.run(&[
        tensor(&[1, 2, 2, 2], &[1., 2., 3., 4., 5., 6., 7., 8.]),
        tensor(&[2, 2, 1, 1], &[1., 1., 2., -1.]),
    ], &CancelToken::default()).unwrap();
    assert_eq!(outputs[0].shape, [2, 3]);
    assert_eq!(&*outputs[0].data, &[10., 6., 10., 0., -2., 0.]);
}

#[test]
fn reject_bad_shapes_edges_storage_and_state() {
    let x = spec(&[1, 2, 3]);
    for bad in [
        node(Op::Attention(attention(2)), &[0, 0, 0]),
        node(Op::Attention(Attention { padding_mask: true, ..attention(1) }), &[0, 0, 0]),
        node(Op::Conv1d { axis: ConvAxis::default(), groups: 0 }, &[0, 0]),
        node(Op::Reshape(vec![usize::MAX, 2]), &[0]),
        node(Op::Reshape(vec![7]), &[0]),
        node(Op::Transpose(vec![1, 1, 0]), &[0]),
        node(Op::Slice { axis: 2, start: 1, end: 4 }, &[0]),
        node(Op::LayerNorm { epsilon: f32::NAN }, &[0]),
        node(Op::MatMul, &[0, 0]), node(Op::Add, &[0]),
        node(Op::Mul, &[0, 1]), node(Op::StateRead(0), &[]),
    ] {
        assert!(graph(vec![x.clone()], vec![bad]).validate().is_err());
    }
    let mut g = graph(vec![x.clone()], vec![node(Op::StateWrite(0), &[0]), node(Op::StateWrite(0), &[0])]);
    g.states.push(x);
    assert_eq!(g.validate(), Err(AccelError::InvalidResource));
    assert_eq!(ConvAxis { pad_before: usize::MAX, ..ConvAxis::default() }.output_len(1, 1),
        Err(AccelError::Overflow));
    assert!(weights(&[&[1.]]).validate(&[spec(&[2])]).is_err());
    let f16 = TensorSpec::dense([1], StorageEncoding::F16).unwrap();
    let g = graph(vec![f16], vec![node(Op::Relu, &[0])]);
    assert!(matches!(ReferenceExecutor::new(g, weights(&[])),
        Err(AccelError::Unsupported(UnsupportedReason::Precision))));
}

#[test]
fn persistent_identity_is_relocatable_and_complete() {
    fn hashable<T: Eq + std::hash::Hash>() {}
    hashable::<GraphSignature>();
    hashable::<TensorLayout>();
    hashable::<CacheKey>();
    let target = CacheTarget {
        backend: BackendId::CoreMlAne, compiler_abi: 1, driver_abi: 2,
        device_revision: 3, firmware_compat: 4, lowering_options: [5; 32],
    };
    let g = graph(vec![spec(&[2, 2])], vec![node(Op::Gelu, &[0])]);
    // Inspect the exact digest input independently of the host's hash provider.
    let encode = |g: &NeuralGraph| {
        let mut bytes = Vec::new();
        let key = CacheKey::new(g, &weights(&[]), target.clone(), |data| {
            bytes.extend_from_slice(data);
            [6; 32]
        }).unwrap();
        (key, bytes)
    };
    let (base, bytes) = encode(&g);
    let (copy, again) = encode(&g.clone());
    assert_eq!(bytes, again);
    assert_eq!(base.canonical_bytes(), copy.canonical_bytes());
    assert!(bytes.starts_with(b"graph-v1"));
    assert!(base.canonical_bytes().starts_with(b"plan-v1"));
    let mut changed = g.clone();
    changed.nodes[0].op = Op::Silu;
    assert_ne!(bytes, encode(&changed).1);
    let mut changed = g.clone();
    changed.inputs[0].layout.strides[0] = 32;
    assert_ne!(bytes, encode(&changed).1);
    let mut changed = g.clone();
    changed.precision.reduce = Precision::F16;
    assert_ne!(bytes, encode(&changed).1);
    for change in 0..10 {
        let mut key = base.clone();
        match change {
            0 => key.graph_hash[0] ^= 1,
            1 => key.weight_hash[0] ^= 1,
            2 => key.target.compiler_abi += 1,
            3 => key.target.driver_abi += 1,
            4 => key.target.device_revision += 1,
            5 => key.target.firmware_compat += 1,
            6 => key.target.lowering_options[0] ^= 1,
            7 => key.signature.inputs[0].shape[0] += 1,
            8 => key.signature.inputs[0].layout.strides[0] += 8,
            _ => key.signature.precision.accumulate = Precision::F16,
        }
        assert_ne!(base.canonical_bytes(), key.canonical_bytes());
    }
}
