#![forbid(unsafe_code)]

use makepad_ai_accel::*;
use makepad_ai_vulkan::VulkanAccelBackend;
use std::sync::Arc;

#[test]
fn splash_scale_on_vulkan() {
    let caps = match VulkanAccelBackend::probe() {
        Ok(caps) => caps,
        Err(AccelError::Unsupported(UnsupportedReason::Backend))
            if std::env::var("MAKEPAD_TEST_VULKAN").as_deref() != Ok("1") => {
                assert!(matches!(VulkanAccelBackend::new(), Err(AccelError::Unsupported(UnsupportedReason::Backend))));
                eprintln!("Vulkan unavailable. Set MAKEPAD_TEST_VULKAN=1 to require a device.");
                return;
            }
        Err(e) => panic!("Vulkan probe failed: {e:?}"),
    };
    let mut backend = VulkanAccelBackend::new().unwrap();
    assert_eq!(caps.device.backend, BackendId::Vulkan);
    assert!(caps.matrix_precisions.contains(&Precision::F32));
    assert_eq!(backend.caps(), &caps);
    assert!(caps.device_memory_bytes > 0 && caps.max_threads_per_group >= 32);
    eprintln!("Vulkan accelerator on {}", caps.name);
    let gpu: &mut dyn ComputeBackend = &mut backend;
    let src = gpu.alloc(20, MemDomain::DeviceLocal).unwrap();
    let dst = gpu.alloc(16, MemDomain::DeviceLocal).unwrap();
    let copy = gpu.alloc(24, MemDomain::HostPinned).unwrap();
    let data = [-3.0f32, 0.0, 2.5, 0.125].map(f32::to_le_bytes);
    gpu.h2d(&src, 4, data.as_flattened()).unwrap();
    assert!(gpu.h2d(&src, 5, data.as_flattened()).is_err());
    assert!(gpu.d2d(&src, 2, &src, 4, 8).is_err());

    let class = WorkloadClass::InteractiveAi;
    gpu.memset_zero(&src, 0, 20).unwrap();
    let cancel = CancelToken::default();
    cancel.cancel();
    assert_eq!(gpu.submit_batch(class, cancel), SubmitOutcome::Cancelled);
    let spec = SplashKernelSpec {
        file: "elementwise.splash", source: include_str!("../kernels/elementwise.splash"),
        entry: "scale", constants: &[("workgroup_size", 32)],
    };
    let kernel = gpu.compile_splash_ir(spec).unwrap();
    let launch = Launch { grid: [1; 3], block: [32, 1, 1], shared_mem: 0 };
    let args: Arc<[(Arc<str>, KernelArg)]> = Arc::new([
        ("scale".into(), KernelArg::F32(2.0)), ("n".into(), KernelArg::U32(4)),
        ("src".into(), KernelArg::Buffer(src.clone(), 4)), ("dst".into(), KernelArg::Buffer(dst.clone(), 0)),
    ]);
    gpu.memset(&copy, 0, 0xaa, 24).unwrap();
    let SubmitOutcome::Accepted(fence) = gpu.submit_batch(class, CancelToken::default()) else { panic!() };
    assert_eq!(gpu.fence_state(fence), Ok(FenceState::Completed));
    gpu.release_fence(fence).unwrap();
    assert_eq!(gpu.fence_state(fence), Err(AccelError::InvalidResource));

    gpu.begin_graph_capture().unwrap();
    gpu.memset(&copy, 1, 0x55, 22).unwrap();
    gpu.launch_kernel(kernel, launch, args).unwrap();
    gpu.record(ComputeCommand::Barrier).unwrap();
    gpu.d2d(&copy, 4, &dst, 0, 16).unwrap();
    let graph = gpu.end_graph_capture().unwrap();
    gpu.free(src.clone()).unwrap();
    assert!(gpu.buffer_len(&src).is_err());
    let mut output = [0; 24];
    gpu.d2h(&copy, 0, &mut output).unwrap();
    assert_eq!(output, [0xaa; 24]);
    let expected = [-6.0f32, 0.0, 5.0, 0.25].map(f32::to_le_bytes);
    for _ in 0..2 {
        let SubmitOutcome::Accepted(fence) = gpu.launch_graph(&graph, class, CancelToken::default()) else { panic!() };
        assert_eq!(gpu.fence_state(fence), Ok(FenceState::Completed));
        gpu.release_fence(fence).unwrap();
        gpu.d2h(&copy, 0, &mut output).unwrap();
        assert_eq!(&output[4..20], expected.as_flattened());
        assert_eq!(&output[..4], &[0xaa, 0x55, 0x55, 0x55]);
        assert_eq!(&output[20..], &[0x55, 0x55, 0x55, 0xaa]);
    }
    gpu.destroy_graph(graph).unwrap();
    gpu.free(dst).unwrap();
    gpu.free(copy).unwrap();
    gpu.sync().unwrap();
    drop(backend);
    assert_ne!(VulkanAccelBackend::new().unwrap().stream(), src.stream());
}
