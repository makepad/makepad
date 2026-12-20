#![forbid(unsafe_code)]
use makepad_ai_accel::*;
use makepad_ai_metal::MetalAccelBackend;

#[cfg(not(target_os = "macos"))]
#[test]
fn unavailable_without_metal() {
    assert_ne!(std::env::var("MAKEPAD_TEST_METAL").as_deref(), Ok("1"));
    assert_eq!(MetalAccelBackend::probe(), Err(AccelError::Unsupported(UnsupportedReason::Backend)));
}

const SOURCE: &str = include_str!("../../vulkan/kernels/elementwise.splash");

#[test]
fn splash_msl_reflects_scale_inputs() {
    use makepad_ai_metal::splash_library::SplashMetalLibrary;
    let mut library = SplashMetalLibrary::new(&[("elementwise.splash", SOURCE)]).unwrap();
    let kernel = library.compile_msl("scale", &[]).unwrap();
    assert_eq!(kernel.layout.workgroup, [256, 1, 1]);
    assert_eq!(kernel.layout.buffers.len(), 2);
    assert_eq!(kernel.layout.slots.len(), 4);
    assert!(library.compile_msl("missing", &[]).is_err());
}

#[cfg(target_os = "macos")]
#[test]
fn metal_scale_shared_memory_and_retirement() {
    use std::sync::Arc;
    if std::env::var("MAKEPAD_TEST_METAL").as_deref() != Ok("1") &&
        !makepad_ai_metal::MetalRuntime::is_available() {
        return;
    }
    let mut backend = MetalAccelBackend::new().unwrap();
    let stream: &mut dyn ComputeBackend = &mut backend;
    let caps = stream.caps();
    assert_eq!(caps.device.backend, BackendId::Metal);
    if !caps.unified_memory {
        assert_ne!(std::env::var("MAKEPAD_TEST_METAL").as_deref(), Ok("1"));
        return;
    }
    assert_eq!(caps.coherency, CoherencyMode::HardwareCoherent);
    assert_eq!(caps.subgroup_size, 32);
    for input in [Precision::F16, Precision::Bf16] {
        assert!(caps.matrix_precisions.contains(&input));
        assert!(caps.cooperative_tiles.contains(&MatrixTile { input, accumulator: Precision::F32, mnk: [8; 3] }));
    }

    let kernel = stream.compile_splash_ir(SplashKernelSpec {
        file: "elementwise.splash", source: SOURCE, entry: "scale", constants: &[],
    }).unwrap();
    let src = stream.alloc(20, MemDomain::DeviceLocal).unwrap();
    let tmp = stream.alloc(16, MemDomain::DeviceLocal).unwrap();
    let dst = stream.alloc(20, MemDomain::UnifiedShared).unwrap();
    let input = [-4.0f32, 1.5, 0.0, 3.0].map(f32::to_ne_bytes);
    let expected = [-8.0f32, 3.0, 0.0, 6.0].map(f32::to_ne_bytes);
    stream.h2d(&src, 4, input.as_flattened()).unwrap();
    assert!(stream.d2d(&dst, 5, &src, 4, 16).is_err());
    let launch = Launch { grid: [1; 3], block: [256, 1, 1], shared_mem: 0 };
    let args: [(Arc<str>, KernelArg); 4] = [
        ("scale".into(), KernelArg::F32(2.0)),
        ("n".into(), KernelArg::U32(4)),
        ("src".into(), KernelArg::Buffer(src.clone(), 4)),
        ("dst".into(), KernelArg::Buffer(tmp.clone(), 0)),
    ];
    let wrong = Launch { block: [1; 3], ..launch };
    assert!(stream.launch_kernel(kernel.clone(), wrong, args.clone().into()).is_err());
    assert!(stream.launch_kernel(kernel.clone(), launch, Arc::from(&args[..3])).is_err());
    for bad in [args[1].clone(), ("scale".into(), KernelArg::U32(2))] {
        let mut invalid = args.clone();
        invalid[0] = bad;
        assert_eq!(stream.launch_kernel(kernel.clone(), launch, invalid.into()), Err(AccelError::InvalidLayout));
    }
    stream.launch_kernel(kernel, launch, args.into()).unwrap();
    stream.record(ComputeCommand::Barrier).unwrap();
    stream.d2d(&dst, 4, &tmp, 0, 16).unwrap();
    stream.free(tmp.clone()).unwrap();
    assert!(stream.buffer_len(&tmp).is_err());
    let class = WorkloadClass::InteractiveAi;
    let SubmitOutcome::Accepted(fence) = stream.submit_batch(class, CancelToken::default()) else { panic!() };
    assert_eq!(stream.fence_state(fence), Ok(FenceState::Completed));
    stream.release_fence(fence).unwrap();
    assert_eq!(stream.fence_state(fence), Err(AccelError::InvalidResource));

    let blits = backend.counters().blit_copy_calls;
    backend.with_shared_bytes(&dst, 4, 16, |bytes| assert_eq!(bytes, expected.as_flattened())).unwrap();
    assert_eq!(backend.counters().blit_copy_calls, blits);
    assert!(backend.with_shared_bytes(&src, 0, 4, |_| ()).is_err());
    let stream: &mut dyn ComputeBackend = &mut backend;
    stream.memset_zero(&dst, 4, 16).unwrap();
    let cancel = CancelToken::default();
    cancel.cancel();
    assert_eq!(stream.submit_batch(class, cancel), SubmitOutcome::Cancelled);
    let mut bytes = [0; 16];
    stream.d2h(&dst, 4, &mut bytes).unwrap();
    assert_eq!(&bytes, expected.as_flattened());

    stream.begin_graph_capture().unwrap();
    stream.memset(&dst, 0, 42, 4).unwrap();
    stream.d2d(&dst, 4, &src, 4, 16).unwrap();
    let graph = stream.end_graph_capture().unwrap();
    stream.free(src).unwrap();
    let SubmitOutcome::Accepted(fence) = stream.launch_graph(&graph, WorkloadClass::BackgroundAi,
        CancelToken::default()) else { panic!() };
    stream.destroy_graph(graph).unwrap();
    assert_eq!(stream.fence_state(fence), Ok(FenceState::Completed));
    stream.release_fence(fence).unwrap();
    let mut bytes = [0; 20];
    stream.d2h(&dst, 0, &mut bytes).unwrap();
    assert_eq!(bytes[..4], [42; 4]);
    assert_eq!(&bytes[4..], input.as_flattened());
    stream.free(dst.clone()).unwrap();
    assert!(stream.buffer_len(&dst).is_err());
}
