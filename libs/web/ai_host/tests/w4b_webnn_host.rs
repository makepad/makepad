#![forbid(unsafe_code)]

use makepad_web_ai_host::HostWebNnBackend;
use makepad_web_types::ai::*;
use WebNnDeviceType::Cpu;
use WebNnDtype::*;
use WebNnError::*;
use WebNnOpKind::*;
use WebNnOpOptions as Opt;

fn desc(dtype: WebNnDtype, shape: &[u32]) -> WebNnTensorDesc {
    WebNnTensorDesc { dtype, shape: shape.to_vec(), readable: true, writable: true }
}

fn bytes(values: &[f32]) -> Vec<u8> {
    values.iter().flat_map(|v| v.to_le_bytes()).collect()
}

fn constant(shape: &[u32], values: &[f32]) -> WebNnNode {
    WebNnNode { desc: desc(Float32, shape), operand: WebNnOperand::Constant(bytes(values).into()) }
}

fn op(shape: &[u32], kind: WebNnOpKind, ids: &[u32], options: Opt) -> WebNnNode {
    WebNnNode {
        desc: desc(Float32, shape),
        operand: WebNnOperand::Op { kind, inputs: ids.to_vec(), options },
    }
}

fn compare(graph: WebNnGraphIr, input: &[f32], expected: &[f32], constants: u64, matrix_rhs: u64) {
    for host in [HostWebNnBackend::reference_only(), HostWebNnBackend::default()] {
        let ctx = host.create_context("https://a.test", Cpu, 8192).unwrap();
        let id = host.compile_graph(ctx, &graph).unwrap();
        let used = host.live_bytes();
        let second = host.compile_graph(ctx, &graph).unwrap();
        assert_ne!(id, second);
        assert_eq!(host.live_bytes(), used);
        host.destroy_graph(ctx, id);
        let x = host.create_tensor(ctx, &graph.nodes[0].desc).unwrap();
        let y = host.create_tensor(ctx, &graph.nodes.last().unwrap().desc).unwrap();
        host.write_tensor(ctx, x, &bytes(input)).unwrap();
        let stats = host.dispatch(ctx, second, &[("x".into(), x)], &[("y".into(), y)]).unwrap();
        let packed = matrix_rhs != 0 && host.capabilities(Cpu).backend_name == "CPU matrix";
        assert_eq!(stats.backend_tier, if packed { 1 } else { 2 });
        assert_eq!(stats.host_copied_bytes, constants + if packed { matrix_rhs } else { 0 });
        assert_eq!(stats.device_alloc_bytes, 0);
        assert_eq!(stats.zero_copy_tensors, 1);
        let result = host.read_tensor(ctx, y).unwrap();
        assert_eq!(result.len(), expected.len() * 4);
        for (&bits, &want) in result.as_chunks::<4>().0.iter().zip(expected) {
            let got = f32::from_le_bytes(bits);
            assert!(makepad_ai_accel::close(got, want, 1e-4, 1e-4), "{got} vs {want}");
        }
        host.destroy_context(ctx);
        assert_eq!(host.live_bytes(), 0);
    }
}

#[test]
fn channels_first_convolution_pool_and_matrix_use_correct_axes() {
    // Two output channels compute x0 - x1 and 2*x0 + x1 respectively.
    let nodes = vec![
        WebNnNode { desc: desc(Float32, &[1, 2, 2, 2]), operand: WebNnOperand::Input("x".into()) },
        constant(&[2, 2, 1, 1], &[1., -1., 2., 1.]),
        op(&[1, 2, 2, 2], Conv2d, &[0, 1], Opt::Conv {
            padding: vec![[0, 0]; 2], strides: vec![1; 2], dilations: vec![1; 2], groups: 1,
        }),
        op(&[1, 2, 1, 2], AveragePool2d, &[2], Opt::Pool {
            window: [2, 1], padding: [[0; 2]; 2], strides: [1; 2], dilations: [1; 2],
        }),
        op(&[2, 2], Reshape, &[3], Opt::None),
        constant(&[2, 2], &[1., -1., 2., 1.]),
        op(&[2, 2], MatMul, &[4, 5], Opt::None),
        constant(&[2], &[1., 2.]),
        op(&[2, 2], Add, &[6, 7], Opt::None),
        op(&[2, 2], Clamp, &[8], Opt::Clamp { min: -2., max: 10. }),
    ];
    // Pool rows are [-2, 1] and [8, 8].
    compare(WebNnGraphIr { nodes, outputs: vec![("y".into(), 9)] },
        &[1., 2., 3., 4., 4., 2., 4., 2.], &[1., 5., 10., 2.], 40, 16);
}

#[test]
fn quantized_roundtrip_negative_gather_and_reduction() {
    let mut quant = op(&[2, 3], QuantizeLinear, &[0, 1, 2], Opt::None);
    quant.desc.dtype = Int8;
    let nodes = vec![
        WebNnNode { desc: desc(Float32, &[2, 3]), operand: WebNnOperand::Input("x".into()) },
        constant(&[], &[0.5]),
        WebNnNode { desc: desc(Int8, &[]), operand: WebNnOperand::Constant(vec![1].into()) },
        quant,
        op(&[2, 3], DequantizeLinear, &[3, 1, 2], Opt::None),
        WebNnNode { desc: desc(Int32, &[2]), operand: WebNnOperand::Constant(
            [-1i32, 0].map(i32::to_le_bytes).as_flattened().into()) },
        op(&[2, 2], Gather, &[4, 5], Opt::Axis(1)),
        op(&[2], ReduceMean, &[6], Opt::Reduce { axes: vec![1], keep_dimensions: false }),
    ];
    compare(WebNnGraphIr { nodes, outputs: vec![("y".into(), 7)] },
        &[1.25, 30., 2.6, -2., 8., 1000.], &[1.75, 30.5], 4, 0);
}

#[test]
fn graph_validation_binding_isolation_and_quota_recovery() {
    let host = HostWebNnBackend::reference_only();
    let a = host.create_context("https://a.test", Cpu, 24).unwrap();
    let b = host.create_context("https://b.test", Cpu, 24).unwrap();
    let d = desc(Float32, &[2]);
    let x = host.create_tensor(a, &d).unwrap();
    let y = host.create_tensor(a, &d).unwrap();
    let z = host.create_tensor(b, &d).unwrap();
    assert_eq!(host.read_tensor(b, x), Err(InvalidHandle));
    assert_eq!(host.create_tensor(a, &desc(Float32, &[3])), Err(QuotaExceeded));
    assert_eq!(host.create_tensor(a, &desc(Float16, &[1])), Err(NotSupported));
    let mut graph = WebNnGraphIr {
        nodes: vec![
            WebNnNode { desc: d.clone(), operand: WebNnOperand::Input("x".into()) },
            op(&[3], Exp, &[0], Opt::None),
        ],
        outputs: vec![("y".into(), 1)],
    };
    assert_eq!(host.compile_graph(a, &graph), Err(InvalidGraph));
    graph.nodes[1] = op(&[2], Exp, &[1], Opt::None);
    assert_eq!(host.compile_graph(a, &graph), Err(InvalidGraph));
    graph.nodes[1] = op(&[2], Exp, &[0], Opt::None);
    let id = host.compile_graph(a, &graph).unwrap();
    let execute = |input| host.dispatch(a, id, &[("x".into(), input)], &[("y".into(), y)]);
    assert_eq!(execute(z), Err(InvalidHandle));
    assert_eq!(execute(y), Err(InvalidDescriptor));
    let extra = host.create_tensor(a, &d).unwrap();
    assert_eq!(execute(x), Err(QuotaExceeded));
    assert_eq!(host.read_tensor(a, y).unwrap(), bytes(&[0., 0.]));
    host.destroy_tensor(a, extra);
    execute(x).unwrap();
    assert_eq!(host.read_tensor(a, y).unwrap(), bytes(&[1., 1.]));
    host.destroy_context(a);
    assert_eq!(execute(x), Err(ContextLost));
    assert_eq!(host.live_bytes(), 8);
    host.destroy_context(b);
    assert_eq!(host.live_bytes(), 0);
}

#[test]
fn interleaved_branches_share_inputs_across_partitions() {
    // Pool and resample one branch while another stays in the dense graph.
    let nodes = vec![
        WebNnNode { desc: desc(Float32, &[1, 1, 2, 2]), operand: WebNnOperand::Input("x".into()) },
        op(&[1, 1, 2, 2], Relu, &[0], Opt::None),
        op(&[1, 1, 1, 2], MaxPool2d, &[1], Opt::Pool {
            window: [2, 1], padding: [[0; 2]; 2], strides: [1; 2], dilations: [1; 2],
        }),
        op(&[1, 1, 2, 2], Mul, &[1, 1], Opt::None),
        op(&[1, 1, 2, 2], Resample2d, &[2], Opt::Resample { axes: [2, 3], linear: true }),
        op(&[1, 1, 2, 2], Sub, &[3, 4], Opt::None),
        op(&[1, 1, 2, 2], Abs, &[5], Opt::None),
        op(&[2], ReduceSum, &[6], Opt::Reduce { axes: vec![0, 1, 2], keep_dimensions: false }),
    ];
    compare(WebNnGraphIr { nodes, outputs: vec![("y".into(), 7)] },
        &[-1., 2., 3., 1.], &[9., 3.], 0, 0);
}
