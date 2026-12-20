#![forbid(unsafe_code)]
use makepad_ai_accel::*;
use std::rc::Rc;

struct Worker {
    caps: BackendCapabilities,
    // A concrete backend can use a worker-local driver without Send or Sync.
    pool: ResourcePool<Vec<u8>, Rc<()>>,
    capture: Option<Vec<ComputeCommand>>,
    deferred: Vec<BufferHandle>,
    next_slot: u64,
}

impl Worker {
    fn new(backend: BackendId, precision: Precision) -> Self {
        let device = DeviceId { backend, ordinal: 0 };
        let mut caps = BackendCapabilities::new(device);
        caps.matrix_precisions.push(precision);
        caps.graph_capture = backend == BackendId::Cuda;
        Self {
            caps, pool: ResourcePool::new(device, 1, 1).unwrap(), capture: None,
            deferred: Vec::new(), next_slot: 0,
        }
    }

    fn execute(&mut self, command: &ComputeCommand) -> AccelResult<()> {
        self.pool.validate_command(command, &self.caps)?;
        match command {
            ComputeCommand::Memset { dst, offset, value, bytes } =>
                self.pool.idle_backing(dst)?[*offset..offset + bytes].fill(*value),
            ComputeCommand::Copy { dst, dst_offset, src, src_offset, bytes } => {
                let bytes = self.pool.idle_backing(src)?[*src_offset..src_offset + bytes].to_vec();
                self.upload(dst, *dst_offset, &bytes)?;
            }
            _ => return Err(AccelError::Unsupported(UnsupportedReason::Operation)),
        }
        Ok(())
    }
}

impl FenceBackend for Worker {
    fn caps(&self) -> &BackendCapabilities { &self.caps }
    fn stream(&self) -> StreamId { self.pool.stream() }
    fn fence_state(&mut self, f: FenceHandle) -> AccelResult<FenceState> { self.pool.state(f) }
    fn release_fence(&mut self, f: FenceHandle) -> AccelResult<()> { self.pool.release_fence(f) }
}

impl ComputeBackend for Worker {
    fn alloc(&mut self, bytes: usize, domain: MemDomain) -> AccelResult<BufferHandle> {
        self.next_slot += 1;
        self.pool.register(self.next_slot, AllocationInfo { bytes, alignment: 4, domain }, vec![0; bytes])
    }
    fn free(&mut self, buffer: BufferHandle) -> AccelResult<()> {
        match self.pool.free(&buffer) {
            Err(AccelError::WouldBlock) => {
                self.deferred.push(buffer);
                Ok(())
            }
            result => result.map(drop),
        }
    }
    fn buffer_len(&self, buffer: &BufferHandle) -> AccelResult<usize> { self.pool.buffer_len(buffer) }
    fn alloc_host_pinned(&mut self, bytes: usize) -> AccelResult<Box<dyn AsMut<[u8]>>> {
        Ok(Box::new(vec![0u8; bytes]))
    }
    fn upload(&mut self, dst: &BufferHandle, offset: usize, src: &[u8]) -> AccelResult<()> {
        dst.check_range(offset, src.len())?;
        self.pool.idle_backing(dst)?[offset..offset + src.len()].copy_from_slice(src);
        Ok(())
    }
    fn download(&mut self, src: &BufferHandle, offset: usize, dst: &mut [u8]) -> AccelResult<()> {
        src.check_range(offset, dst.len())?;
        dst.copy_from_slice(&self.pool.idle_backing(src)?[offset..offset + dst.len()]);
        Ok(())
    }
    fn compile_splash_ir(&mut self, _: SplashKernelSpec<'_>) -> AccelResult<KernelHandle> {
        self.pool.issue_kernel()
    }
    fn record(&mut self, command: ComputeCommand) -> AccelResult<()> {
        self.pool.validate_command(&command, &self.caps)?;
        if let Some(recording) = &mut self.capture {
            recording.push(command);
            Ok(())
        } else {
            self.execute(&command)
        }
    }
    fn sync(&mut self) -> AccelResult<()> {
        if self.capture.is_some() { Err(AccelError::WouldBlock) } else { Ok(()) }
    }
    fn submit_batch(&mut self, _: WorkloadClass, cancel: CancelToken) -> SubmitOutcome<FenceHandle> {
        let result = self.pool.submit(SubmissionGuard::new(vec![], ()), &cancel,
            |_, _| Ok(()), |_| Ok(()));
        if let SubmitOutcome::Accepted(f) = result {
            self.pool.retire(f, FenceState::Completed, |_, _| Ok(())).unwrap();
        }
        result
    }
    fn begin_graph_capture(&mut self) -> AccelResult<()> {
        self.sync()?;
        self.capture = Some(vec![]);
        Ok(())
    }
    fn end_graph_capture(&mut self) -> AccelResult<CapturedGraphHandle> {
        self.pool.capture(self.capture.take().ok_or(AccelError::InvalidResource)?, &self.caps)
    }
    fn launch_graph(&mut self, graph: &CapturedGraphHandle, class: WorkloadClass, cancel: CancelToken)
        -> SubmitOutcome<FenceHandle> {
        let Ok(cmds) = graph.commands(self.stream()) else { return SubmitOutcome::InvalidResource };
        if cancel.check().is_err() { return SubmitOutcome::Cancelled }
        for cmd in cmds { self.execute(cmd).unwrap() }
        self.submit_batch(class, CancelToken::default())
    }
    fn destroy_graph(&mut self, graph: CapturedGraphHandle) -> AccelResult<()> {
        self.stream().check(graph.stream())?;
        drop(graph);
        for buffer in std::mem::take(&mut self.deferred) { self.free(buffer)? }
        Ok(())
    }
}

impl NeuralGraphBackend for Worker {
    fn compile(&mut self, graph: &NeuralGraph, weights: Weights) -> AccelResult<CompiledGraphHandle> {
        self.pool.issue_graph(graph, weights)
    }
    fn enqueue(&mut self, _: OwnedBindings, _: CancelToken) -> SubmitOutcome<FenceHandle> {
        SubmitOutcome::TargetSpecIncomplete
    }
    fn destroy(&mut self, graph: CompiledGraphHandle) -> AccelResult<()> {
        self.stream().check(graph.stream())
    }
}

impl CpuMatrixBackend for Worker {
    fn caps(&self) -> &BackendCapabilities { &self.caps }
    fn matmul_nt(&mut self, _: &[f32], _: &[u8], _: StorageEncoding, _: [usize; 3], _: &mut [f32])
        -> AccelResult<()> {
        Err(AccelError::Unsupported(UnsupportedReason::Precision))
    }
}

#[test]
fn erased_stream_copies_memset_pinned_storage_and_replay() {
    let stream: &mut dyn ComputeBackend = &mut Worker::new(BackendId::Cuda, Precision::F32);
    let mut foreign = Worker::new(BackendId::Cuda, Precision::F32);
    let a = stream.alloc(8, MemDomain::DeviceLocal).unwrap();
    let b = stream.alloc(6, MemDomain::DeviceLocal).unwrap();
    let mut pinned = stream.alloc_host_pinned(6).unwrap();
    let data: &mut [u8] = pinned.as_mut().as_mut();
    stream.h2d(&a, 2, &[1, 2, 3]).unwrap();
    assert!(stream.d2h(&b, 1, data).is_err());
    assert!(stream.h2d(&a, usize::MAX, &[0]).is_err());
    assert!(foreign.h2d(&a, 0, &[0]).is_err());
    stream.begin_graph_capture().unwrap();
    assert!(stream.begin_graph_capture().is_err());
    stream.memset(&b, 0, 7, 6).unwrap();
    stream.d2d(&b, 1, &a, 2, 3).unwrap();
    stream.memset_zero(&b, 2, 1).unwrap();
    let graph = stream.end_graph_capture().unwrap();
    stream.d2h(&b, 0, data).unwrap();
    assert_eq!(data, [0; 6]);
    let class = WorkloadClass::BackgroundAi;
    assert_eq!(foreign.launch_graph(&graph, class, CancelToken::default()), SubmitOutcome::InvalidResource);
    for value in [4, 9] {
        stream.h2d(&a, 2, &[value]).unwrap();
        let SubmitOutcome::Accepted(f) = stream.launch_graph(&graph, class, CancelToken::default())
            else { panic!() };
        assert_eq!(stream.fence_state(f), Ok(FenceState::Completed));
        stream.release_fence(f).unwrap();
        stream.d2h(&b, 0, data).unwrap();
        assert_eq!(data, [7, value, 0, 3, 7, 7]);
    }
    let old = a.clone();
    stream.free(a).unwrap();
    let SubmitOutcome::Accepted(f) = stream.launch_graph(&graph, class, CancelToken::default())
        else { panic!() };
    stream.release_fence(f).unwrap();
    stream.d2h(&b, 0, data).unwrap();
    assert_eq!(data, [7, 9, 0, 3, 7, 7]);
    stream.destroy_graph(graph).unwrap();
    assert_eq!(stream.buffer_len(&old), Err(AccelError::InvalidResource));
    stream.free(b).unwrap();
}

#[test]
fn bounded_allowance_accounts_for_guard_and_in_flight_work_without_wrapping() {
    let budget = DispatchAllowance::new(2_000_000, 1_600_000, 1_500_000, 20_000);
    assert_eq!(budget.nanoseconds(), 80_000);
    assert!(budget.admits(80_000));
    assert!(!budget.admits(80_001));
    assert!(!budget.admits(0));
    assert_eq!(DispatchAllowance::new(13, 30, 5, 1).nanoseconds(), 13);
    for (remaining, guard, pending) in [(0, 0, 0), (10, 4, 6), (9, 10, 0), (u64::MAX, 1, u64::MAX)] {
        assert_eq!(DispatchAllowance::new(u64::MAX, remaining, guard, pending).nanoseconds(), 0);
    }
}

fn router() -> AccelRouter {
    let mut router = AccelRouter::default();
    router.register(Backend::Cpu(Box::new(Worker::new(BackendId::CpuMatrix, Precision::F32))));
    router.register(Backend::Compute(Box::new(Worker::new(BackendId::Cuda, Precision::F32))));
    router.register(Backend::Graph(Box::new(Worker::new(BackendId::CoreMlAne, Precision::F32))));
    router
}

fn work() -> Workload {
    Workload {
        class: WorkloadClass::RealtimeAi, shapes: ShapeMode::Static, precision: Precision::F32,
        tile: None, requires_capture: false, fallback: Fallback::OnUnsupported,
    }
}

#[test]
fn router_uses_actual_caps_static_shapes_and_qos() {
    let mut r = router();
    let mut route = |w| r.dispatch(w, &CancelToken::default(), |b, _| SubmitOutcome::Accepted(b.caps().device.backend));
    let dynamic = Workload { shapes: ShapeMode::Dynamic, ..work() };
    assert_eq!(route(work()), SubmitOutcome::Accepted(BackendId::CoreMlAne));
    assert_eq!(route(dynamic), SubmitOutcome::Accepted(BackendId::CpuMatrix));
    assert_eq!(route(Workload { class: WorkloadClass::InteractiveAi, ..dynamic }),
        SubmitOutcome::Accepted(BackendId::Cuda));
    assert_eq!(route(Workload { requires_capture: true, ..work() }), SubmitOutcome::Accepted(BackendId::Cuda));
    assert_eq!(route(Workload { precision: Precision::F8E5M2, ..work() }),
        SubmitOutcome::Unsupported(UnsupportedReason::Backend));
    let tile = MatrixTile { input: Precision::F32, accumulator: Precision::F32, mnk: [8; 3] };
    assert_eq!(route(Workload { tile: Some(tile), ..work() }),
        SubmitOutcome::Unsupported(UnsupportedReason::Backend));
}

#[test]
fn only_explicit_unsupported_falls_back_and_cancellation_never_restarts() {
    let mut r = router();
    let mut attempts = Vec::new();
    let result = r.dispatch(work(), &CancelToken::default(), |b, _| {
        attempts.push(b.tier());
        if matches!(b, Backend::Cpu(_)) { SubmitOutcome::Accepted(()) }
        else { SubmitOutcome::Unsupported(UnsupportedReason::Operation) }
    });
    assert_eq!(result, SubmitOutcome::Accepted(()));
    assert_eq!(attempts, [ExecutionTier::CompiledNeuralGraph, ExecutionTier::CpuMatrix]);
    for outcome in [SubmitOutcome::Cancelled, SubmitOutcome::WouldBlock, SubmitOutcome::InvalidResource,
        SubmitOutcome::TargetSpecIncomplete, SubmitOutcome::DeviceLost] {
        let result = r.dispatch::<()>(work(), &CancelToken::default(), |b, _| {
            assert!(matches!(b, Backend::Graph(_)));
            outcome.clone()
        });
        assert_eq!(result, outcome);
    }
    let no_retry = Workload { fallback: Fallback::Disabled, ..work() };
    let declined = SubmitOutcome::<()>::Unsupported(UnsupportedReason::Shape);
    assert_eq!(r.dispatch(no_retry, &CancelToken::default(), |b, _| {
        assert!(matches!(b, Backend::Graph(_)));
        declined.clone()
    }), declined);
    let token = CancelToken::default();
    assert_eq!(r.dispatch(work(), &token, |b, c| {
        assert!(matches!(b, Backend::Graph(_)));
        c.cancel();
        declined.clone()
    }), SubmitOutcome::Cancelled);
    assert_eq!(r.dispatch::<()>(work(), &token, |_, _| panic!()), SubmitOutcome::Cancelled);
    assert_eq!(r.dispatch(work(), &CancelToken::default(), |_, c| {
        c.cancel();
        SubmitOutcome::Accepted(7)
    }), SubmitOutcome::Accepted(7));
}
