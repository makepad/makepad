#![forbid(unsafe_code)]
use super::{cache, mil, ComputeUnits, CoreMlBackend, PixelBufferIo};
use makepad_ai_accel::*;

fn spec(shape: &[usize]) -> TensorSpec { TensorSpec::dense(shape, StorageEncoding::F32).unwrap() }

fn node(op: Op, ids: &[usize]) -> Node {
    Node { op, inputs: ids.iter().copied().map(ValueId).collect() }
}

fn weights(parts: &[&[f32]]) -> Weights {
    Weights::new([1; 32], parts.iter().map(|w| w.iter().flat_map(|x| x.to_le_bytes()).collect()).collect())
}

fn conv2d() -> (NeuralGraph, Weights) {
    let g = NeuralGraph {
        inputs: vec![spec(&[1, 3, 3, 2])],
        weights: vec![spec(&[2, 2, 2, 2]), spec(&[2])],
        nodes: vec![node(Op::Conv2d { axes: [ConvAxis::default(); 2], groups: 1 }, &[0, 1, 2])],
        outputs: vec![ValueId(3)], ..NeuralGraph::default()
    };
    (g, weights(&[&[1., -1., 0., 0.5, 0.25, 0., 0., 1., -0.5, 1., 0., 0., 1., 0., 0., -1.], &[0.25, -0.5]]))
}

#[test]
fn package_records() {
    let (graph, w) = conv2d();
    let package = mil::emit(&graph, &w).unwrap();
    assert_eq!(&package.model[..2], &[8, 7]);
    assert_eq!(&package.weights[..8], &[2, 0, 0, 0, 2, 0, 0, 0]);
    assert_eq!(&package.weights[64..68], &0xdead_beefu32.to_le_bytes());
    assert_eq!(&package.weights[128..192], &*w.blobs()[0]);
    assert_eq!(&package.weights[256..], &*w.blobs()[1]);
}

fn data(n: usize, seed: usize) -> Vec<f32> {
    (0..n).map(|i| (((i * 13 + seed * 17) % 31) as f32 - 15.) / 16.).collect()
}

fn generated_weights(g: &NeuralGraph) -> Weights {
    let parts: Vec<_> = g.weights.iter().enumerate().map(|(i, s)| data(s.shape.iter().product(), i)).collect();
    weights(&parts.iter().map(Vec::as_slice).collect::<Vec<_>>())
}

fn check(g: NeuralGraph, w: Weights) {
    let inputs: Vec<_> = g.inputs.iter().enumerate().map(|(i, spec)| {
        Tensor::new(&spec.shape[..], data(spec.shape.iter().product(), i + 3)).unwrap()
    }).collect();
    let expected = ReferenceExecutor::new(g.clone(), w.clone()).unwrap()
        .run(&inputs, &CancelToken::default()).unwrap();
    assert_eq!(expected.len(), g.outputs.len());
    mil::emit(&g, &w).unwrap();
    #[cfg(target_os = "macos")]
    {
        let root = cache::Scratch::new(&std::env::temp_dir()).unwrap();
        let mut backend = CoreMlBackend::new(&root.0, ComputeUnits::default()).unwrap();
        let plan = backend.compile(&g, w).unwrap();
        let bindings = bind(&mut backend, &plan);
        for (view, input) in bindings.inputs.iter().zip(inputs) {
            backend.write_f32(view, &input.data).unwrap();
        }
        run(&mut backend, &bindings);
        for (view, reference) in bindings.outputs.iter().zip(expected) {
            let actual = Tensor::new(view.spec().shape.clone(), backend.read_f32(view).unwrap()).unwrap();
            let max = actual.data.iter().zip(reference.data.iter()).map(|(&x, &y)| (x - y).abs()).fold(0., f32::max);
            eprintln!("output {:?}, max abs error {max}", actual.shape);
            assert!(actual.close_to(&reference, 0.02, 0.), "{actual:?} vs {reference:?}");
        }
        for view in bindings.inputs.into_iter().chain(bindings.outputs) { backend.free(view).unwrap() }
        backend.destroy(plan).unwrap();
    }
}

#[cfg(target_os = "macos")]
fn bind(b: &mut CoreMlBackend, plan: &CompiledGraphHandle) -> OwnedBindings {
    OwnedBindings {
        compiled: plan.clone(),
        inputs: plan.signature().inputs.iter().map(|s| b.allocate(s, AccessMode::ReadOnly).unwrap()).collect(),
        outputs: plan.signature().outputs.iter().map(|s| b.allocate(s, AccessMode::ReadWrite).unwrap()).collect(),
        states: vec![], reset_state: false, wait_for: vec![], class: WorkloadClass::InteractiveAi,
    }
}

#[cfg(target_os = "macos")]
fn run(b: &mut CoreMlBackend, bindings: &OwnedBindings) {
    let result = b.enqueue(bindings.clone(), CancelToken::default());
    let SubmitOutcome::Accepted(fence) = result else { panic!("{result:?}") };
    assert_eq!(b.fence_state(fence), Ok(FenceState::Completed));
    b.release_fence(fence).unwrap();
}

#[test]
fn minimal_conv2d() {
    let (graph, w) = conv2d();
    check(graph, w)
}

#[test]
fn grouped_and_pointwise_convolutions() {
    let g = NeuralGraph {
        inputs: vec![spec(&[1, 5, 6, 4])],
        weights: vec![spec(&[4, 2, 2, 2]), spec(&[3, 1, 1, 4])],
        nodes: vec![
            node(Op::Conv2d { axes: [
                ConvAxis { stride: 2, dilation: 1, pad_before: 1, pad_after: 0 },
                ConvAxis { stride: 1, dilation: 2, pad_before: 0, pad_after: 2 },
            ], groups: 2 }, &[0, 1]),
            node(Op::Conv2d { axes: [ConvAxis::default(); 2], groups: 1 }, &[3, 2]),
        ],
        outputs: vec![ValueId(3), ValueId(4)], ..NeuralGraph::default()
    };
    let w = generated_weights(&g);
    check(g, w)
}

#[test]
fn whisper_encoder_block() {
    let g = NeuralGraph {
        inputs: vec![spec(&[1, 9, 3])],
        weights: vec![spec(&[4, 3, 3]), spec(&[4]), spec(&[4]), spec(&[4]),
            spec(&[8, 4]), spec(&[8]), spec(&[4, 8])],
        nodes: vec![
            node(Op::Conv1d {
                axis: ConvAxis { stride: 2, dilation: 1, pad_before: 1, pad_after: 1 }, groups: 1,
            }, &[0, 1, 2]),
            node(Op::Gelu, &[8]),
            node(Op::LayerNorm { epsilon: 1e-5 }, &[9, 3, 4]),
            node(Op::Attention(Attention { heads: 2, causal: false, padding_mask: false, valid_lengths: false }), &[10, 10, 10]),
            node(Op::Add, &[9, 11]),
            node(Op::LayerNorm { epsilon: 1e-5 }, &[12]),
            node(Op::Conv1x1, &[13, 5, 6]),
            node(Op::Gelu, &[14]),
            node(Op::Conv1x1, &[15, 7]),
            node(Op::Add, &[12, 16]),
            node(Op::Softmax, &[17]),
        ],
        outputs: [8, 9, 10, 11, 14, 17, 18].map(ValueId).into(), ..NeuralGraph::default()
    };
    let w = generated_weights(&g);
    check(g, w)
}

#[test]
fn causal_attention_with_distinct_keys() {
    let g = NeuralGraph {
        inputs: vec![spec(&[2, 3, 4]), spec(&[2, 5, 4]), spec(&[2, 5, 4])],
        nodes: vec![node(Op::Attention(Attention {
            heads: 2, causal: true, padding_mask: false, valid_lengths: false,
        }), &[0, 1, 2])],
        outputs: vec![ValueId(3)], ..NeuralGraph::default()
    };
    check(g, weights(&[]))
}

#[test]
fn activations_and_views() {
    let g = NeuralGraph {
        inputs: vec![spec(&[2, 3])], weights: vec![spec(&[3, 4]), spec(&[4])],
        nodes: vec![
            node(Op::MatMul, &[0, 1]), node(Op::BiasAdd, &[3, 2]),
            node(Op::RmsNorm { epsilon: 0.01 }, &[4, 2]), node(Op::Silu, &[5]),
            node(Op::Relu, &[5]), node(Op::Sigmoid, &[6]), node(Op::Tanh, &[7]),
            node(Op::Sub, &[8, 9]), node(Op::Mul, &[10, 5]),
            node(Op::Reshape(vec![1, 2, 4]), &[11]), node(Op::Transpose(vec![2, 0, 1]), &[12]),
            node(Op::Slice { axis: 0, start: 1, end: 3 }, &[13]), node(Op::Concat { axis: 2 }, &[14, 14]),
        ],
        outputs: [3, 5, 6, 11, 15].map(ValueId).into(), ..NeuralGraph::default()
    };
    let w = generated_weights(&g);
    check(g, w)
}

#[test]
fn pixel_eligibility() {
    let f16 = |shape: &[usize]| TensorSpec::dense(shape, StorageEncoding::F16).unwrap();
    assert!(PixelBufferIo::layout(&spec(&[2, 64])).is_none());
    assert!(PixelBufferIo::layout(&f16(&[64])).is_none());
    assert!(PixelBufferIo::layout(&f16(&[2, 63])).is_none());
    let layout = PixelBufferIo::layout(&f16(&[2, 3, 64])).unwrap();
    assert_eq!(layout, PixelBufferIo { width: 64, height: 6, row_bytes: 128 });
    assert!(layout.accepts(PixelBufferIo::FORMAT, 128, 16384, 16384));
    assert!(!layout.accepts(PixelBufferIo::FORMAT, 128, 16386, 16384));
    assert!(!layout.accepts(PixelBufferIo::FORMAT, 192, 16384, 16384));
    assert!(!layout.accepts(u32::from_be_bytes(*b"L00f"), 128, 16384, 16384));
}

#[cfg(target_os = "macos")]
#[test]
fn pixel_backed_prediction_and_heap_fallback() {
    let root = cache::Scratch::new(&std::env::temp_dir()).unwrap();
    let mut b = CoreMlBackend::new(&root.0, ComputeUnits::default()).unwrap();
    for (width, domain) in [(64, MemDomain::UnifiedShared), (7, MemDomain::HostCpu)] {
        let half = Precision::F16;
        let g = NeuralGraph {
            inputs: vec![TensorSpec::dense([2, width], StorageEncoding::F16).unwrap()],
            precision: PrecisionPolicy { compute: half, accumulate: half, reduce: half },
            nodes: vec![node(Op::Relu, &[0])], outputs: vec![ValueId(1)], ..NeuralGraph::default()
        };
        let plan = b.compile(&g, weights(&[])).unwrap();
        let bindings = bind(&mut b, &plan);
        for v in bindings.inputs.iter().chain(&bindings.outputs) { assert_eq!(v.buffer().info().domain, domain) }
        b.write_f16(&bindings.inputs[0], &[0xbc00, 0x3c00].repeat(width)).unwrap();
        run(&mut b, &bindings);
        assert_eq!(b.read_f16(&bindings.outputs[0]).unwrap(), [0, 0x3c00].repeat(width));
        b.destroy(plan).unwrap();
    }
}

#[test]
fn export_projection_before_bias() {
    for (op, shape) in [(Op::Conv1x1, [4, 3]), (Op::MatMul, [3, 4])] {
        let g = NeuralGraph {
            inputs: vec![spec(&[2, 3])], weights: vec![spec(&shape), spec(&[4])],
            nodes: vec![node(op, &[0, 1]), node(Op::BiasAdd, &[3, 2])],
            outputs: vec![ValueId(3), ValueId(4)], ..NeuralGraph::default()
        };
        let w = generated_weights(&g);
        check(g, w)
    }
}

#[test]
fn unsupported_and_malformed_graphs() {
    let (mut g, w) = conv2d();
    g.nodes[0].inputs[1] = ValueId(4);
    assert_eq!(mil::emit(&g, &w).err(), Some(AccelError::InvalidResource));
    let g = NeuralGraph {
        inputs: vec![spec(&[2])], states: vec![spec(&[2])],
        nodes: vec![node(Op::StateRead(0), &[])], outputs: vec![ValueId(1)], ..NeuralGraph::default()
    };
    assert_eq!(mil::emit(&g, &weights(&[])).err(), Some(AccelError::Unsupported(UnsupportedReason::Operation)));
    let (mut g, w) = conv2d();
    g.inputs[0].layout.strides[1] += 4;
    assert_eq!(mil::emit(&g, &w).err(), Some(AccelError::Unsupported(UnsupportedReason::Layout)));
    let (mut g, w) = conv2d();
    g.precision.reduce = Precision::F16;
    assert_eq!(mil::emit(&g, &w).err(), Some(AccelError::Unsupported(UnsupportedReason::Precision)));
}

#[cfg(not(target_os = "macos"))]
#[test]
fn non_mac_backend_unavailable() {
    assert_eq!(CoreMlBackend::new(".", ComputeUnits::default()).err(),
        Some(AccelError::Unsupported(UnsupportedReason::Backend)));
}

#[test]
fn cache_identity_and_corruption() {
    use std::fs;
    let (graph, w) = conv2d();
    let key = cache::key(&graph, &w, b"one").unwrap();
    assert_ne!(key, cache::key(&graph, &w, b"two").unwrap());
    assert_ne!(key, cache::key(&graph, &generated_weights(&graph), b"one").unwrap());
    let root = cache::Scratch::new(&std::env::temp_dir()).unwrap();
    let first = root.0.join("first");
    let moved = root.0.join("moved");
    let cold = cache::load_or_build(&first, &key, |dst| {
        fs::create_dir(dst).unwrap();
        fs::write(dst.join("model"), vec![7; 17001]).unwrap();
        Ok(())
    }).unwrap();
    assert!(!cold.hit);
    fs::rename(first, &moved).unwrap();
    let reopen = || cache::load_or_build(&moved, &key, |_| panic!("unexpected rebuild"));
    let warm = reopen().unwrap();
    assert!(warm.hit);
    let path = warm.path.parent().unwrap().join("identity");
    let bytes = fs::read(&path).unwrap();
    for at in [0, 8, 12, bytes.len() - 1] {
        let mut bad = bytes.clone();
        bad[at] ^= 1;
        fs::write(&path, bad).unwrap();
        assert_eq!(reopen().unwrap_err(), AccelError::InvalidResource);
    }
    fs::write(path, bytes).unwrap();
    fs::write(warm.path.join("model"), vec![8; 17001]).unwrap();
    assert_eq!(reopen().unwrap_err(), AccelError::InvalidResource);
}

#[cfg(target_os = "macos")]
#[test]
fn relocated_model_policies_cancellation_and_destroy() {
    let (graph, w) = conv2d();
    let root = cache::Scratch::new(&std::env::temp_dir()).unwrap();
    let original = root.0.join("original");
    let moved = root.0.join("moved");
    let mut expected = None;
    for (i, units) in [ComputeUnits::CpuAndNeuralEngine, ComputeUnits::CpuOnly, ComputeUnits::All].into_iter().enumerate() {
        if i == 1 { std::fs::rename(&original, &moved).unwrap() }
        let path = if i == 0 { &original } else { &moved };
        let mut b = CoreMlBackend::new(path, units).unwrap();
        let plan = b.compile(&graph, w.clone()).unwrap();
        let artifact = b.artifact(&plan).unwrap();
        assert_eq!(artifact.hit, i != 0);
        let model = artifact.path.clone();
        let bindings = bind(&mut b, &plan);
        b.write_f32(&bindings.inputs[0], &data(18, 3)).unwrap();
        let token = CancelToken::default();
        token.cancel();
        assert_eq!(b.enqueue(bindings.clone(), token), SubmitOutcome::Cancelled);
        assert_eq!(b.read_f32(&bindings.outputs[0]).unwrap(), vec![0.; 8]);
        run(&mut b, &bindings);
        let result = Tensor::new([1, 2, 2, 2], b.read_f32(&bindings.outputs[0]).unwrap()).unwrap();
        if let Some(ref previous) = expected { assert!(result.close_to(previous, 0.02, 0.)) }
        expected = Some(result);
        b.destroy(plan).unwrap();
        assert_eq!(b.enqueue(bindings, CancelToken::default()), SubmitOutcome::InvalidResource);
        if i == 2 {
            std::fs::write(model.join("model.mil"), b"corrupt").unwrap();
            assert_eq!(b.compile(&graph, w.clone()).unwrap_err(), AccelError::InvalidResource);
        }
    }
}

#[test]
fn explicit_output_operations() {
    use mil::OutputOp::*;
    let graph = NeuralGraph {
        inputs: vec![spec(&[1, 5])], outputs: vec![ValueId(0); 4], ..NeuralGraph::default()
    };
    let ops = [Scale(2.), LeakyRelu(0.25), Clamp { min: -0.5, max: 1.5 }, ExactGelu];
    let w = weights(&[]);
    let package = mil::emit_with_outputs(&graph, &w, &ops).unwrap();
    assert_ne!(package.model, mil::emit(&graph, &w).unwrap().model);
    assert_eq!(mil::emit_with_outputs(&graph, &w, &ops[..2]).err(), Some(AccelError::InvalidShape));
    #[cfg(target_os = "macos")]
    {
        let root = cache::Scratch::new(&std::env::temp_dir()).unwrap();
        let mut b = CoreMlBackend::new(&root.0, ComputeUnits::default()).unwrap();
        let plan = b.compile_with_outputs(&graph, w, &ops).unwrap();
        let io = bind(&mut b, &plan);
        b.write_f32(&io.inputs[0], &[-2., -1., 0., 1., 2.]).unwrap();
        run(&mut b, &io);
        for (view, expected) in io.outputs.iter().zip([
            [-4., -2., 0., 2., 4.],
            [-0.5, -0.25, 0., 1., 2.],
            [-0.5, -0.5, 0., 1., 1.5],
            [-0.04550026, -0.15865526, 0., 0.8413447, 1.9544997],
        ]) {
            for (x, y) in b.read_f32(view).unwrap().into_iter().zip(expected) {
                assert!(close(x, y, 1e-5, 0.), "{x} vs {y}");
            }
        }
    }
}

#[cfg(target_os = "macos")]
#[test]
fn half_precision_projection_norm_and_attention() {
    let root = cache::Scratch::new(&std::env::temp_dir()).unwrap();
    let mut b = CoreMlBackend::new(&root.0, ComputeUnits::default()).unwrap();
    let p = Precision::F16;
    let mut g = NeuralGraph {
        inputs: vec![spec(&[1, 3, 2])], weights: vec![spec(&[2, 2])],
        nodes: vec![
            node(Op::Conv1x1, &[0, 1]), node(Op::LayerNorm { epsilon: 0.001 }, &[2]),
            node(Op::Gelu, &[3]),
            node(Op::Attention(Attention { heads: 1, causal: true, padding_mask: false, valid_lengths: false }), &[4, 4, 4]),
        ],
        outputs: vec![ValueId(5)], ..NeuralGraph::default()
    };
    let inputs = [Tensor::new([1, 3, 2], vec![-1., 1., 0., -1., 1., 0.]).unwrap()];
    let reference = ReferenceExecutor::new(g.clone(), weights(&[&[1., -1., 0., 1.]])).unwrap()
        .run(&inputs, &CancelToken::default()).unwrap();
    for spec in g.inputs.iter_mut().chain(&mut g.weights) {
        *spec = TensorSpec::dense(&spec.shape[..], StorageEncoding::F16).unwrap();
    }
    g.precision = PrecisionPolicy { compute: p, accumulate: p, reduce: p };
    let w = Weights::new([2; 32], vec![[0x3c00u16, 0xbc00, 0, 0x3c00].into_iter().flat_map(u16::to_le_bytes).collect()]);
    let plan = b.compile(&g, w).unwrap();
    let io = bind(&mut b, &plan);
    b.write_f16(&io.inputs[0], &[0xbc00, 0x3c00, 0, 0xbc00, 0x3c00, 0]).unwrap();
    run(&mut b, &io);
    for (bits, &y) in b.read_f16(&io.outputs[0]).unwrap().into_iter().zip(reference[0].data.iter()) {
        let exp = (bits >> 10) & 31;
        assert_ne!(exp, 31);
        let sig = (bits & 1023) + if exp == 0 { 0 } else { 1024 };
        let sign = if bits & 0x8000 != 0 { -1. } else { 1. };
        let x = sign * sig as f32 * 2f32.powi(i32::from(exp.max(1)) - 25);
        assert!(close(x, y, 0.02, 0.), "{x} vs {y}");
    }
}

#[test]
fn vector_and_batched_linear() {
    for shape in [vec![3], vec![1, 2, 2, 3]] {
        let g = NeuralGraph {
            inputs: vec![spec(&shape)], weights: vec![spec(&[4, 3]), spec(&[4])],
            nodes: vec![node(Op::Conv1x1, &[0, 1, 2])],
            outputs: vec![ValueId(3)], ..NeuralGraph::default()
        };
        let w = generated_weights(&g);
        check(g, w)
    }
}

#[test]
fn unsupported_attention_masks() {
    for (padding_mask, valid_lengths, shape) in [(true, false, [1, 3]), (false, true, [1, 2])] {
        let graph = NeuralGraph {
            inputs: vec![spec(&[1, 3, 4]), spec(&shape)],
            nodes: vec![node(Op::Attention(Attention {
                heads: 2, causal: true, padding_mask, valid_lengths,
            }), &[0, 0, 0, 1])],
            outputs: vec![ValueId(2)], ..NeuralGraph::default()
        };
        assert_eq!(mil::emit(&graph, &weights(&[])).err(), Some(AccelError::Unsupported(UnsupportedReason::Operation)));
    }
}
