#![forbid(unsafe_code)]
use makepad_ai_accel::*;
use std::rc::Rc;
use std::sync::Arc;

type Pool = ResourcePool<Vec<u8>, u64>;

fn device() -> DeviceId { DeviceId { backend: BackendId::Vulkan, ordinal: 1 } }
fn pool() -> Pool { Pool::new(device(), 2, 3).unwrap() }

fn alloc(pool: &mut Pool, slot: u64) -> BufferHandle {
    pool.register(slot, AllocationInfo {
        bytes: 64, alignment: 16, domain: MemDomain::UnifiedShared,
    }, vec![0; 64]).unwrap()
}

fn map(pool: &mut Pool, b: &BufferHandle) -> MappingHandle {
    pool.map(b, 9, AccessMode::ReadWrite, CoherencyMode::default(), b.slot()).unwrap()
}

fn view(m: &MappingHandle, access: AccessMode) -> TensorView {
    TensorView::new(m.clone(), 0, 16, TensorSpec::dense([4], StorageEncoding::F32).unwrap(), access).unwrap()
}

fn submit(pool: &mut Pool, views: Vec<TensorView>) -> SubmitOutcome<FenceHandle> {
    pool.submit(SubmissionGuard::new(views, ()), &CancelToken::default(), |_, _| Ok(()), |_| Ok(()))
}

fn accepted(outcome: SubmitOutcome<FenceHandle>) -> FenceHandle {
    let SubmitOutcome::Accepted(fence) = outcome else { panic!("{outcome:?}") };
    fence
}

fn cleanup(pool: &mut Pool, m: MappingHandle) {
    pool.unmap(&m, |_| Ok(())).unwrap();
    pool.free(m.buffer()).unwrap();
}

#[test]
fn layout_uses_physical_byte_extent_with_independent_blocking() {
    let mut spec = TensorSpec {
        shape: vec![1, 17, 2, 3], encoding: StorageEncoding::F16,
        layout: TensorLayout {
            strides: vec![512, 256, 128, 32, 2],
            channel_block: Some(ChannelBlock { axis: 1, lanes: 16 }),
        },
    };
    assert_eq!(spec.required_bytes(), Ok(480));
    spec.layout.strides[2] = 64;
    assert_eq!(spec.required_bytes(), Err(AccelError::InvalidLayout));
    spec.layout.strides.pop();
    assert_eq!(spec.required_bytes(), Err(AccelError::InvalidLayout));
    let mut transpose = TensorSpec::dense([3, 5], StorageEncoding::F32).unwrap();
    transpose.layout.strides = vec![4, 12];
    assert_eq!(transpose.required_bytes(), Ok(60));
    transpose.layout.strides[1] = usize::MAX - 3;
    assert_eq!(transpose.required_bytes(), Err(AccelError::Overflow));
    let storage = StorageEncoding::Packed { format: 1, elements: 16, bytes: 9, alignment: 1 };
    assert_eq!(TensorSpec::dense([3, 32], storage).unwrap().required_bytes(), Ok(54));
    assert!(TensorSpec::dense([3, 17], storage).is_err());
    assert!(TensorSpec::dense([usize::MAX, 2], StorageEncoding::U8).is_err());
    assert!(TensorSpec::dense([0], StorageEncoding::U8).is_err());
}

#[test]
fn invalid_views_stale_generations_and_same_numbered_foreign_context() {
    let (mut owner, mut foreign) = (pool(), pool());
    let a = alloc(&mut owner, 1);
    let b = alloc(&mut foreign, 1);
    assert_ne!(a.stream(), b.stream());
    assert_eq!(owner.buffer_len(&b), Err(AccelError::InvalidResource));
    let m = owner.map(&a, 8, AccessMode::ReadOnly, CoherencyMode::default(), 1).unwrap();
    let spec = TensorSpec::dense([4], StorageEncoding::F32).unwrap();
    for (offset, extent) in [(0, 15), (1, 16), (52, 16), (0, usize::MAX), (usize::MAX, 2)] {
        assert!(TensorView::new(m.clone(), offset, extent, spec.clone(), AccessMode::ReadOnly).is_err());
    }
    assert!(TensorView::new(m.clone(), 0, 16, spec, AccessMode::ReadWrite).is_err());
    let stale = view(&m, AccessMode::ReadOnly);
    assert_eq!(submit(&mut foreign, vec![stale.clone()]), SubmitOutcome::InvalidResource);
    owner.unmap(&m, |_| Ok(())).unwrap();
    let next = map(&mut owner, &a);
    assert_ne!(m.generation(), next.generation());
    assert_eq!(submit(&mut owner, vec![stale]), SubmitOutcome::InvalidResource);
    cleanup(&mut owner, next);
    let replacement = alloc(&mut owner, 1);
    assert_ne!(a.generation(), replacement.generation());
    assert_eq!(owner.free(&a), Err(AccelError::InvalidResource));
    assert_eq!(owner.buffer_len(&replacement), Ok(64));
}

#[test]
fn no_reuse_before_trusted_completion_and_cache_handoff() {
    let mut p = pool();
    let a = alloc(&mut p, 1);
    let m = map(&mut p, &a);
    let w = view(&m, AccessMode::ReadWrite);
    let r = view(&m, AccessMode::ReadOnly);
    let cancel = CancelToken::default();
    let mut ops = Vec::new();
    let owner = Rc::new(());
    let weak = Rc::downgrade(&owner);
    let f = accepted(p.submit(SubmissionGuard::new(vec![w.clone()], owner), &cancel,
        |_, op| { ops.push(op); Ok(()) }, |_| Ok(())));
    cancel.cancel();
    assert_eq!(p.state(f), Ok(FenceState::Pending));
    assert_eq!(p.release_fence(f), Err(AccelError::WouldBlock));
    assert_eq!(pool().state(f), Err(AccelError::InvalidResource));
    assert_eq!(p.free(&a), Err(AccelError::WouldBlock));
    assert_eq!(p.unmap(&m, |_| panic!()), Err(AccelError::WouldBlock));
    assert_eq!(p.idle_backing(&a), Err(AccelError::WouldBlock));
    assert_eq!(submit(&mut p, vec![r.clone()]), SubmitOutcome::WouldBlock);
    assert_eq!(submit(&mut p, vec![w.clone()]), SubmitOutcome::WouldBlock);
    assert_eq!(p.retire(f, FenceState::Pending, |_, _| panic!()), Err(AccelError::InvalidResource));
    assert_eq!(p.retire(f, FenceState::Cancelled, |_, _| Err(AccelError::WouldBlock)),
        Err(AccelError::WouldBlock));
    assert!(weak.upgrade().is_some());
    assert_eq!(p.idle_backing(&a), Err(AccelError::WouldBlock));
    p.retire(f, FenceState::Cancelled, |_, op| { ops.push(op); Ok(()) }).unwrap();
    assert_eq!(ops, [CacheOp::CleanToDevice, CacheOp::InvalidateFromDevice]);
    assert!(weak.upgrade().is_none());
    assert_eq!(p.state(f), Ok(FenceState::Cancelled));
    assert!(p.retire(f, FenceState::Completed, |_, _| Ok(())).is_err());
    p.release_fence(f).unwrap();
    assert!(p.state(f).is_err());
    assert_eq!(submit(&mut p, vec![w, r]), SubmitOutcome::InvalidResource);
    assert_eq!(p.unmap(&m, |_| Err(AccelError::DeviceLost)), Err(AccelError::DeviceLost));
    assert_eq!(p.free(&a), Err(AccelError::WouldBlock));
    cleanup(&mut p, m);
}

#[test]
fn rejected_kicks_roll_back_and_shared_readers_hold_all_aliases() {
    let mut p = pool();
    let a = alloc(&mut p, 1);
    let m = map(&mut p, &a);
    let alias = p.map(&a, 11, AccessMode::ReadOnly, CoherencyMode::HardwareCoherent, 1).unwrap();
    let read = view(&alias, AccessMode::ReadOnly);
    let write = view(&m, AccessMode::ReadWrite);
    assert_eq!(read.before_dispatch(), CacheOp::None);
    assert_eq!(read.after_retirement(), CacheOp::None);
    let cancel = CancelToken::default();
    let mut rejected = None;
    assert_eq!(p.submit(SubmissionGuard::new(vec![write.clone()], ()), &cancel,
        |_, _| Ok(()), |f| { rejected = Some(f); Err(AccelError::WouldBlock) }), SubmitOutcome::WouldBlock);
    assert!(p.idle_backing(&a).is_ok());
    cancel.cancel();
    assert_eq!(p.submit(SubmissionGuard::new(vec![write.clone()], ()), &cancel,
        |_, _| panic!(), |_| panic!()), SubmitOutcome::Cancelled);
    let first = accepted(submit(&mut p, vec![read.clone()]));
    let second = accepted(submit(&mut p, vec![read]));
    assert!(first.sequence() < second.sequence());
    assert!(p.state(rejected.unwrap()).is_err());
    p.retire(second, FenceState::Completed, |_, _| Ok(())).unwrap();
    assert_eq!(submit(&mut p, vec![write]), SubmitOutcome::WouldBlock);
    let failed = FenceState::Failed(AccelError::DeviceLost);
    p.retire(first, failed, |_, _| Ok(())).unwrap();
    assert_eq!(p.state(first), Ok(failed));
    p.unmap(&alias, |_| Ok(())).unwrap();
    cleanup(&mut p, m);
}

#[test]
fn teardown_without_quiescence_quarantines_only_unresolved_owners() {
    let mut p = ResourcePool::new(device(), 2, 3).unwrap();
    let info = AllocationInfo { bytes: 16, alignment: 4, domain: MemDomain::HostPinned };
    let (active, idle, native_map) = (Rc::new(()), Rc::new(()), Rc::new(()));
    let (live, released, mapped) = (
        Rc::downgrade(&active), Rc::downgrade(&idle), Rc::downgrade(&native_map),
    );
    let a = p.register(1, info, active).unwrap();
    p.register(2, info, idle).unwrap();
    let mapping = p.map(&a, 1, AccessMode::ReadWrite, CoherencyMode::ExplicitFlush, native_map).unwrap();
    let guard = SubmissionGuard::new(vec![view(&mapping, AccessMode::ReadWrite)], ());
    let fence = accepted(p.submit(guard, &CancelToken::default(), |_, _| Ok(()), |_| Ok(())));
    assert_eq!(p.state(fence), Ok(FenceState::Pending));
    drop(p);
    assert!(live.upgrade().is_some() && mapped.upgrade().is_some());
    assert!(released.upgrade().is_none());
}

#[test]
fn graph_bindings_hold_immutable_weights_and_require_writable_outputs() {
    let mut p = pool();
    let (a, b) = (alloc(&mut p, 1), alloc(&mut p, 2));
    let (src, dst) = (map(&mut p, &a), map(&mut p, &b));
    let spec = TensorSpec::dense([4], StorageEncoding::F32).unwrap();
    let g = NeuralGraph {
        inputs: vec![spec.clone()], weights: vec![spec],
        nodes: vec![Node { op: Op::Add, inputs: vec![ValueId(0), ValueId(1)] }],
        outputs: vec![ValueId(2)], ..NeuralGraph::default()
    };
    let bytes: Arc<[u8]> = Arc::from([0; 16]);
    let owner = Arc::downgrade(&bytes);
    let compiled = p.issue_graph(&g, Weights::new([2; 32], vec![bytes])).unwrap();
    let mut bindings = OwnedBindings {
        compiled, inputs: vec![view(&src, AccessMode::ReadOnly)],
        outputs: vec![view(&dst, AccessMode::ReadOnly)], states: vec![], reset_state: false,
        wait_for: vec![], class: WorkloadClass::InteractiveAi,
    };
    assert!(p.bind(bindings.clone()).is_err());
    bindings.outputs[0] = view(&dst, AccessMode::ReadWrite);
    assert!(pool().bind(bindings.clone()).is_err());
    let guard = p.bind(bindings).unwrap();
    let f = accepted(p.submit(guard, &CancelToken::default(), |_, _| Ok(()), |_| Ok(())));
    assert!(owner.upgrade().is_some());
    assert!(p.idle_backing(&a).is_err() && p.idle_backing(&b).is_err());
    p.retire(f, FenceState::Completed, |_, _| Ok(())).unwrap();
    assert!(owner.upgrade().is_none());
    cleanup(&mut p, src);
    cleanup(&mut p, dst);
}

#[test]
fn capture_checks_foreign_handles_ranges_and_retains_replay_after_destroy() {
    let mut caps = BackendCapabilities::new(device());
    caps.max_threads_per_group = 256;
    caps.max_threadgroup_bytes = 1024;
    caps.graph_capture = true;
    let (mut p, mut other) = (pool(), pool());
    let src = alloc(&mut p, 1);
    let dst = alloc(&mut p, 2);
    let copy = |dst_offset, src_offset| ComputeCommand::Copy {
        src: src.clone(), dst: dst.clone(), dst_offset, src_offset, bytes: 8,
    };
    for bad in [copy(57, 0), copy(0, usize::MAX), ComputeCommand::Memset {
        dst: dst.clone(), offset: 63, bytes: 2, value: 0,
    }] {
        assert_eq!(p.validate_command(&bad, &caps), Err(AccelError::InvalidResource));
    }
    let kernel = p.issue_kernel().unwrap();
    let launch = Launch { grid: [5, 3, 2], block: [16, 4, 2], shared_mem: 1024 };
    assert!(Launch { block: [u32::MAX, 2, 2], ..launch }.validate(&caps).is_err());
    assert!(Launch { grid: [1, 0, 1], ..launch }.validate(&caps).is_err());
    assert!(Launch { shared_mem: 1025, ..launch }.validate(&caps).is_err());
    let dispatch = |kernel, offset| ComputeCommand::Dispatch {
        kernel, launch, args: Arc::from([(Arc::from("output"), KernelArg::Buffer(dst.clone(), offset))]),
    };
    assert!(p.validate_command(&dispatch(other.issue_kernel().unwrap(), 0), &caps).is_err());
    assert!(p.validate_command(&dispatch(kernel.clone(), 64), &caps).is_err());
    assert!(other.validate_command(&copy(0, 0), &caps).is_err());
    let capture = p.capture(vec![copy(56, 1), dispatch(kernel, 4)], &caps).unwrap();
    assert!(capture.commands(other.stream()).is_err());
    assert_eq!(capture.commands(p.stream()).unwrap().len(), 2);
    assert_eq!(p.free(&src), Err(AccelError::WouldBlock));
    let (a, b) = (map(&mut p, &src), map(&mut p, &dst));
    let replay = || p.replay_guard(&capture, |buf| Ok(if buf == &src { a.clone() } else { b.clone() }));
    let (first, next) = (replay().unwrap(), replay().unwrap());
    let token = CancelToken::default();
    let f = accepted(p.submit(first, &token, |_, _| Ok(()), |_| Ok(())));
    p.retire(f, FenceState::Completed, |_, _| Ok(())).unwrap();
    let f = accepted(p.submit(next, &token, |_, _| Ok(()), |_| Ok(())));
    drop(capture);
    assert_eq!(p.idle_backing(&dst), Err(AccelError::WouldBlock));
    p.retire(f, FenceState::Completed, |_, _| Ok(())).unwrap();
    cleanup(&mut p, a);
    cleanup(&mut p, b);
}
