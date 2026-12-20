#![forbid(unsafe_code)]
use makepad_ai_accel::*;
use makepad_ai_cuda::CudaAccelBackend;

#[cfg(not(makepad_ai_cuda_kernels))]
#[test]
fn no_driver_probe_in_stub_build() {
    assert_ne!(std::env::var("MAKEPAD_TEST_CUDA").as_deref(), Ok("1"));
    assert_eq!(CudaAccelBackend::probe(), Err(AccelError::Unsupported(UnsupportedReason::Backend)));
    assert!(matches!(CudaAccelBackend::new(), Err(AccelError::Unsupported(UnsupportedReason::Backend))));
}

#[cfg(makepad_ai_cuda_kernels)]
#[test]
fn splash_scale_and_graph_retirement() {
    use std::sync::Arc;
    if std::env::var("MAKEPAD_TEST_CUDA").as_deref() != Ok("1") && !makepad_ai_cuda::is_available() {
        return;
    }
    let mut backend = CudaAccelBackend::new().unwrap();
    let gpu: &mut dyn ComputeBackend = &mut backend;
    let caps = gpu.caps();
    assert_eq!(caps.device.backend, BackendId::Cuda);
    assert!(caps.device_memory_bytes > 0);
    assert_eq!(caps.subgroup_size, 32);
    assert!(caps.matrix_precisions.contains(&Precision::F32));
    assert!(caps.matrix_precisions.contains(&Precision::F16));
    let sm = caps.architecture.unwrap();
    assert_eq!(caps.matrix_precisions.contains(&Precision::F8E4M3), sm >= (8, 9));
    eprintln!("CUDA accelerator {} SM {}.{}", caps.name, sm.0, sm.1);

    let input = [-8.0f32, 4.0, 0.125, 3.5].map(f32::to_le_bytes);
    let expected = [-4.0f32, 2.0, 0.0625, 1.75].map(f32::to_le_bytes);
    let mut pinned = gpu.alloc_host_pinned(16).unwrap();
    let bytes = pinned.as_mut().as_mut();
    bytes.copy_from_slice(input.as_flattened());
    let src = gpu.alloc(20, MemDomain::DeviceLocal).unwrap();
    let dst = gpu.alloc(16, MemDomain::DeviceLocal).unwrap();
    let host = gpu.alloc(20, MemDomain::HostPinned).unwrap();
    assert!(gpu.h2d(&src, 5, bytes).is_err());
    gpu.h2d(&src, 4, bytes).unwrap();
    gpu.h2d(&host, 0, &[0xaa; 20]).unwrap();
    assert!(gpu.d2d(&src, 1, &src, 4, 8).is_err());

    let spec = SplashKernelSpec {
        file: "elementwise.splash", source: include_str!("../../vulkan/kernels/elementwise.splash"),
        entry: "scale", constants: &[("workgroup_size", 32)],
    };
    assert!(gpu.compile_splash_ir(SplashKernelSpec { entry: "missing", ..spec }).is_err());
    let kernel = gpu.compile_splash_ir(spec).unwrap();
    let launch = Launch { grid: [1; 3], block: [32, 1, 1], shared_mem: 0 };
    let args: [(Arc<str>, KernelArg); 4] = [
        ("scale".into(), KernelArg::F32(0.5)), ("n".into(), KernelArg::U32(4)),
        ("dst".into(), KernelArg::Buffer(dst.clone(), 0)), ("src".into(), KernelArg::Buffer(src.clone(), 4)),
    ];
    let wrong = Launch { block: [1; 3], ..launch };
    assert!(gpu.launch_kernel(kernel.clone(), wrong, args.clone().into()).is_err());
    for bad in [args[1].clone(), ("scale".into(), KernelArg::U32(2))] {
        let mut invalid = args.clone();
        invalid[0] = bad;
        assert!(gpu.launch_kernel(kernel.clone(), launch, invalid.into()).is_err());
    }
    let mut invalid = args.clone();
    invalid[3].1 = KernelArg::Buffer(src.clone(), 1);
    assert!(gpu.launch_kernel(kernel.clone(), launch, invalid.into()).is_err());
    gpu.memset_zero(&src, 0, 20).unwrap();
    let cancel = CancelToken::default();
    cancel.cancel();
    let class = WorkloadClass::InteractiveAi;
    assert_eq!(gpu.submit_batch(class, cancel), SubmitOutcome::Cancelled);
    gpu.launch_kernel(kernel.clone(), launch, args.clone().into()).unwrap();
    gpu.record(ComputeCommand::Barrier).unwrap();
    gpu.d2d(&src, 0, &dst, 0, 16).unwrap();
    let SubmitOutcome::Accepted(fence) = gpu.submit_batch(class, CancelToken::default()) else { panic!() };
    assert_eq!(gpu.fence_state(fence), Ok(FenceState::Completed));
    gpu.release_fence(fence).unwrap();
    assert_eq!(gpu.fence_state(fence), Err(AccelError::InvalidResource));
    gpu.d2h(&src, 0, bytes).unwrap();
    assert_eq!(bytes, expected.as_flattened());

    gpu.h2d(&src, 4, input.as_flattened()).unwrap();
    gpu.begin_graph_capture().unwrap();
    gpu.memset(&host, 0, 0x55, 4).unwrap();
    gpu.launch_kernel(kernel, launch, args.into()).unwrap();
    gpu.d2d(&host, 4, &dst, 0, 16).unwrap();
    let graph = gpu.end_graph_capture().unwrap();
    gpu.free(dst.clone()).unwrap();
    assert!(gpu.buffer_len(&dst).is_err());
    let mut output = [0; 20];
    gpu.d2h(&host, 0, &mut output).unwrap();
    assert_eq!(output, [0xaa; 20]);
    for class in [WorkloadClass::RealtimeAi, WorkloadClass::BackgroundAi] {
        let SubmitOutcome::Accepted(fence) = gpu.launch_graph(&graph, class, CancelToken::default()) else { panic!() };
        assert_eq!(gpu.fence_state(fence), Ok(FenceState::Completed));
        gpu.release_fence(fence).unwrap();
        gpu.d2h(&host, 0, &mut output).unwrap();
        assert_eq!(output[..4], [0x55; 4]);
        assert_eq!(&output[4..], expected.as_flattened());
    }
    gpu.destroy_graph(graph).unwrap();
    gpu.free(host).unwrap();
    gpu.sync().unwrap();
    drop(backend);
    let mut next = CudaAccelBackend::new().unwrap();
    assert_ne!(next.stream(), src.stream());
    assert_eq!(next.free(src), Err(AccelError::InvalidResource));
}
