#![forbid(unsafe_code)]
//! Ordered Metal compute on an inference worker. The runtime exposes a queue
//! wait, so each accepted batch returns a terminal fence.
use crate::splash_library::{dispatch_splash_metal, SplashMetalArgs, SplashMetalKernel, SplashMetalLibrary};
use crate::{BufferStorageMode, MetalBuffer, MetalRuntime, MetalRuntimeCounters, MetalSize};
use makepad_ai_accel::*;
use makepad_script::{shader_ir::IrScalar, shader_ir_compute::ComputeSlotKind, LiveId};
use std::{collections::{BTreeMap, HashMap}, sync::Arc};

pub struct MetalAccelBackend {
    runtime: MetalRuntime,
    caps: BackendCapabilities,
    pool: ResourcePool<MetalBuffer, ()>,
    libraries: HashMap<String, SplashMetalLibrary>,
    kernels: BTreeMap<u64, SplashMetalKernel>,
    next_slot: u64,
    commands: Vec<ComputeCommand>,
    capturing: bool,
    deferred: BTreeMap<u64, BufferHandle>,
    // The host may reserve a separate queue for realtime workers.
    realtime_queue: Option<bool>,
}

impl MetalAccelBackend {
    pub fn probe() -> AccelResult<BackendCapabilities> {
        Self::new().map(|backend| backend.caps)
    }

    #[cfg(not(target_os = "macos"))]
    pub fn new() -> AccelResult<Self> {
        Err(AccelError::Unsupported(UnsupportedReason::Backend))
    }

    #[cfg(target_os = "macos")]
    pub fn new() -> AccelResult<Self> {
        let runtime = MetalRuntime::new().map_err(|_| AccelError::Unsupported(UnsupportedReason::Backend))?;
        let features = runtime.features();
        let device = DeviceId { backend: BackendId::Metal, ordinal: 0 };
        let mut caps = BackendCapabilities::new(device);
        caps.name = runtime.backend_info().name.clone();
        caps.device_memory_bytes = crate::device_memory().map_or(0, |(_, recommended)| recommended);
        caps.max_threads_per_group = 1024;
        caps.max_threadgroup_bytes = 32 * 1024;
        caps.matrix_precisions = vec![Precision::F32, Precision::F16];
        if features.has_bfloat { caps.matrix_precisions.push(Precision::Bf16) }
        // On macOS the runtime's Apple-family 7 check identifies Apple silicon.
        if features.has_simdgroup_mm {
            caps.unified_memory = true;
            caps.coherency = CoherencyMode::HardwareCoherent;
            caps.subgroup_size = 32;
            for &input in &caps.matrix_precisions {
                caps.cooperative_tiles.push(MatrixTile { input, accumulator: Precision::F32, mnk: [8; 3] });
            }
        }
        caps.graph_capture = true;
        caps.preemption = Preemption::Batch;
        // wait_idle checks the last command buffer's status. Keep each batch
        // in one command buffer so an earlier failure cannot be hidden.
        runtime.set_command_buffer_limits(usize::MAX, usize::MAX);
        let realtime_queue = crate::gpu_pacing_ui_active().map(|_| crate::MetalQueue::worker() == crate::MetalQueue::Realtime);
        Ok(Self {
            runtime, caps, pool: ResourcePool::new(device, 0, 0)?, libraries: HashMap::new(), kernels: BTreeMap::new(),
            next_slot: 0, commands: Vec::new(), capturing: false, deferred: BTreeMap::new(), realtime_queue,
        })
    }

    pub fn counters(&self) -> MetalRuntimeCounters { self.runtime.counters() }

    /// Borrow the contents of a unified allocation in place, after all GPU
    /// writes have completed. The borrow cannot escape the callback.
    pub fn with_shared_bytes<R>(&mut self, buffer: &BufferHandle, offset: usize, bytes: usize,
        read: impl FnOnce(&[u8]) -> R) -> AccelResult<R> {
        if buffer.info().domain != MemDomain::UnifiedShared { return Err(AccelError::InvalidResource) }
        self.read_range(buffer, offset, bytes, read)
    }

    fn read_range<R>(&mut self, buffer: &BufferHandle, offset: usize, bytes: usize,
        read: impl FnOnce(&[u8]) -> R) -> AccelResult<R> {
        self.buffer_len(buffer)?;
        buffer.check_range(offset, bytes)?;
        self.sync()?;
        if bytes == 0 { return Ok(read(&[])) }
        self.runtime.with_readable_buffer_range(self.pool.idle_backing(buffer)?, offset, bytes,
            |data| Ok(read(data))).map_err(|_| AccelError::DeviceLost)
    }

    fn collect_deferred(&mut self) {
        if self.commands.is_empty() {
            self.deferred.retain(|_, buffer| self.pool.free(buffer).is_err());
        }
    }

    fn validate(&self, command: &ComputeCommand) -> AccelResult<()> {
        self.pool.validate_command(command, &self.caps)?;
        let ComputeCommand::Dispatch { kernel, launch, args } = command else {
            match command {
                ComputeCommand::Copy { src, dst, .. } => { self.buffer_len(src)?; self.buffer_len(dst)?; }
                ComputeCommand::Memset { dst, .. } => { self.buffer_len(dst)?; }
                _ => {}
            }
            return Ok(());
        };
        let kernel = self.kernels.get(&kernel.id()).ok_or(AccelError::InvalidResource)?;
        let layout = &kernel.layout;
        if launch.block != layout.workgroup || launch.shared_mem != 0 ||
            launch.block.into_iter().product::<u32>() as u64 > kernel.pipeline.max_threads_per_threadgroup {
            return Err(AccelError::Unsupported(UnsupportedReason::Launch));
        }
        // Require exactly one argument for every reflected slot before using
        // the typed Splash setters, which assume a correct name and type.
        if args.len() != layout.slots.len() { return Err(AccelError::InvalidLayout) }
        for slot in &layout.slots {
            let (_, arg) = args.iter().find(|(name, _)| LiveId::from_str(name) == slot.name)
                .ok_or(AccelError::InvalidLayout)?;
            let scalar = match arg {
                KernelArg::Buffer(handle, offset) => {
                    let binding = layout.buffers.iter().find(|b| b.name == slot.name)
                        .ok_or(AccelError::InvalidLayout)?;
                    let bytes = self.buffer_len(handle)?;
                    let alignment = binding.alignment as usize;
                    if handle.info().alignment < alignment || !offset.is_multiple_of(alignment) || !bytes.is_multiple_of(alignment) ||
                        bytes - offset < binding.stride as usize {
                        return Err(AccelError::InvalidLayout);
                    }
                    continue;
                }
                KernelArg::U32(_) => IrScalar::U32,
                KernelArg::I32(_) => IrScalar::I32,
                KernelArg::U64(_) => IrScalar::U64,
                KernelArg::I64(_) => IrScalar::I64,
                KernelArg::F32(_) => IrScalar::F32,
            };
            if slot.kind != (ComputeSlotKind::Param { scalar, lanes: 1 }) {
                return Err(AccelError::InvalidLayout);
            }
        }
        Ok(())
    }

    fn dispatch(&mut self, handle: &KernelHandle, launch: Launch,
        args: &[(Arc<str>, KernelArg)]) -> AccelResult<()> {
        let kernel = &self.kernels[&handle.id()];
        let mut uniforms = SplashMetalArgs::new(kernel);
        let mut buffers = Vec::with_capacity(kernel.layout.buffers.len());
        for (name, arg) in args {
            uniforms = match arg {
                KernelArg::Buffer(handle, offset) => {
                    buffers.push((name.as_ref(), self.pool.idle_backing(handle)?.clone(), *offset));
                    continue;
                }
                KernelArg::U32(v) => uniforms.u32(name, *v),
                KernelArg::I32(v) => uniforms.i32(name, *v),
                KernelArg::U64(v) => uniforms.u64(name, *v),
                KernelArg::I64(v) => uniforms.i64(name, *v),
                KernelArg::F32(v) => uniforms.f32(name, *v),
            };
        }
        let bindings: Vec<_> = buffers.iter().map(|(name, b, offset)| (*name, b, *offset)).collect();
        let [width, height, depth] = launch.grid.map(u64::from);
        dispatch_splash_metal(&self.runtime, kernel, &uniforms, &bindings, MetalSize { width, height, depth }, false)
            .map_err(|_| AccelError::DeviceLost)
    }

    fn encode(&mut self, commands: &[ComputeCommand]) -> AccelResult<()> {
        // MetalRuntime uses a concurrent compute encoder. Separate consecutive
        // dispatches, including write-after-read dependencies. A blit ends it.
        let mut dispatched = false;
        for cmd in commands {
            match cmd {
                ComputeCommand::Dispatch { kernel, launch, args } => {
                    if dispatched { self.runtime.memory_barrier_buffers().map_err(|_| AccelError::DeviceLost)? }
                    self.dispatch(kernel, *launch, args)?;
                    dispatched = true;
                    continue;
                }
                ComputeCommand::Barrier => self.runtime.memory_barrier_buffers().map_err(|_| AccelError::DeviceLost)?,
                ComputeCommand::Copy { src, src_offset, dst, dst_offset, bytes } => {
                    if *bytes == 0 { continue }
                    let src = self.pool.idle_backing(src)?.clone();
                    let dst = self.pool.idle_backing(dst)?;
                    self.runtime.copy_buffer_range(&src, *src_offset, dst, *dst_offset, *bytes)
                        .map_err(|_| AccelError::DeviceLost)?;
                }
                ComputeCommand::Memset { dst, offset, value, bytes } => {
                    if *bytes == 0 { continue }
                    // Reuse a single staging buffer across large fills.
                    let chunk = (*bytes).min(1 << 20);
                    let staging = self.runtime.create_buffer_with_bytes(&vec![*value; chunk], BufferStorageMode::Shared)
                        .map_err(|_| AccelError::DeviceLost)?;
                    let dst = self.pool.idle_backing(dst)?;
                    for start in (0..*bytes).step_by(chunk) {
                        self.runtime.copy_buffer_range(&staging, 0, dst, offset + start, chunk.min(bytes - start))
                            .map_err(|_| AccelError::DeviceLost)?;
                    }
                }
            }
            dispatched = false;
        }
        Ok(())
    }

    fn submit(&mut self, commands: &[ComputeCommand], class: WorkloadClass, cancel: CancelToken)
        -> SubmitOutcome<FenceHandle> {
        if cancel.check().is_err() { return SubmitOutcome::Cancelled }
        if self.realtime_queue.is_some_and(|rt| rt != (class == WorkloadClass::RealtimeAi)) {
            return SubmitOutcome::Unsupported(UnsupportedReason::Operation);
        }
        // The exclusive worker borrow owns all buffers and pipelines through
        // wait_idle. Captures additionally pin their allocations across calls.
        let outcome = self.pool.submit(SubmissionGuard::new(vec![], ()), &cancel,
            |_, _| Ok(()), |_| self.runtime.begin_command_batch().map_err(|_| AccelError::DeviceLost));
        if let SubmitOutcome::Accepted(fence) = outcome {
            let result = self.encode(commands)
                .and_then(|_| self.runtime.end_command_batch().map_err(|_| AccelError::DeviceLost))
                .and_then(|_| self.runtime.wait_idle().map_err(|_| AccelError::DeviceLost));
            if self.runtime.command_batch_is_active() {
                let _ = self.runtime.discard_command_batch();
            }
            let state = match result.and_then(|_| cancel.check()) {
                Ok(()) => FenceState::Completed,
                Err(AccelError::Cancelled) => FenceState::Cancelled,
                Err(e) => FenceState::Failed(e),
            };
            self.pool.retire(fence, state, |_, _| Ok(())).expect("live Metal submission");
        }
        outcome
    }
}

impl FenceBackend for MetalAccelBackend {
    fn caps(&self) -> &BackendCapabilities { &self.caps }
    fn stream(&self) -> StreamId { self.pool.stream() }
    fn fence_state(&mut self, fence: FenceHandle) -> AccelResult<FenceState> { self.pool.state(fence) }
    fn release_fence(&mut self, fence: FenceHandle) -> AccelResult<()> { self.pool.release_fence(fence) }
}

impl ComputeBackend for MetalAccelBackend {
    fn alloc(&mut self, bytes: usize, domain: MemDomain) -> AccelResult<BufferHandle> {
        self.collect_deferred();
        let storage = match domain {
            MemDomain::DeviceLocal => BufferStorageMode::Private,
            MemDomain::UnifiedShared if self.caps.unified_memory => BufferStorageMode::Shared,
            _ => return Err(AccelError::Unsupported(UnsupportedReason::Operation)),
        };
        if bytes == 0 || self.runtime.backend_info().capabilities.max_buffer_size.is_some_and(|max| bytes > max) {
            return Err(AccelError::InvalidResource);
        }
        let buffer = self.runtime.create_buffer(bytes, storage).map_err(|_| AccelError::DeviceLost)?;
        self.next_slot = self.next_slot.checked_add(1).ok_or(AccelError::Overflow)?;
        self.pool.register(self.next_slot, AllocationInfo { bytes, alignment: 16, domain }, buffer)
    }

    fn free(&mut self, buffer: BufferHandle) -> AccelResult<()> {
        self.buffer_len(&buffer)?;
        if self.commands.is_empty() {
            match self.pool.free(&buffer) {
                Err(AccelError::WouldBlock) => {}
                result => return result.map(drop),
            }
        }
        self.deferred.insert(buffer.slot(), buffer);
        Ok(())
    }

    fn buffer_len(&self, buffer: &BufferHandle) -> AccelResult<usize> {
        if self.deferred.contains_key(&buffer.slot()) { return Err(AccelError::InvalidResource) }
        self.pool.buffer_len(buffer)
    }

    fn upload(&mut self, dst: &BufferHandle, offset: usize, src: &[u8]) -> AccelResult<()> {
        self.buffer_len(dst)?;
        dst.check_range(offset, src.len())?;
        self.sync()?;
        if src.is_empty() { return Ok(()) }
        self.runtime.write_buffer(self.pool.idle_backing(dst)?, offset, src).map_err(|_| AccelError::DeviceLost)
    }

    fn download(&mut self, src: &BufferHandle, offset: usize, dst: &mut [u8]) -> AccelResult<()> {
        self.read_range(src, offset, dst.len(), |bytes| dst.copy_from_slice(bytes))
    }

    fn compile_splash_ir(&mut self, spec: SplashKernelSpec<'_>) -> AccelResult<KernelHandle> {
        if !self.libraries.contains_key(spec.source) {
            let library = SplashMetalLibrary::new(&[(spec.file, spec.source)]).map_err(|_| AccelError::InvalidLayout)?;
            self.libraries.insert(spec.source.to_owned(), library);
        }
        let library = self.libraries.get_mut(spec.source).ok_or(AccelError::InvalidResource)?;
        let kernel = library.get_constants(&self.runtime, spec.entry, spec.constants)
            .map_err(|_| AccelError::Unsupported(UnsupportedReason::Operation))?;
        let layout = &kernel.layout;
        if !layout.textures.is_empty() || !layout.storage_textures.is_empty() ||
            !layout.samplers.is_empty() || layout.length_slots().next().is_some() {
            return Err(AccelError::Unsupported(UnsupportedReason::Layout));
        }
        Launch { grid: [1; 3], block: layout.workgroup, shared_mem: layout.shared_bytes }.validate(&self.caps)?;
        let handle = self.pool.issue_kernel()?;
        self.kernels.insert(handle.id(), kernel);
        Ok(handle)
    }

    fn record(&mut self, command: ComputeCommand) -> AccelResult<()> {
        self.validate(&command)?;
        self.commands.push(command);
        Ok(())
    }

    fn sync(&mut self) -> AccelResult<()> {
        if self.capturing { return Err(AccelError::WouldBlock) }
        if self.commands.is_empty() {
            self.collect_deferred();
            return Ok(());
        }
        let class = if self.realtime_queue == Some(true) { WorkloadClass::RealtimeAi } else { WorkloadClass::BackgroundAi };
        let fence = match self.submit_batch(class, CancelToken::default()) {
            SubmitOutcome::Accepted(fence) => fence,
            SubmitOutcome::WouldBlock => return Err(AccelError::WouldBlock),
            _ => return Err(AccelError::DeviceLost),
        };
        let state = self.fence_state(fence)?;
        self.release_fence(fence)?;
        match state {
            FenceState::Completed => Ok(()),
            FenceState::Failed(e) => Err(e),
            FenceState::Cancelled => Err(AccelError::Cancelled),
            FenceState::Pending => Err(AccelError::WouldBlock),
        }
    }

    fn submit_batch(&mut self, class: WorkloadClass, cancel: CancelToken) -> SubmitOutcome<FenceHandle> {
        if self.capturing { return SubmitOutcome::WouldBlock }
        let mut commands = std::mem::take(&mut self.commands);
        let outcome = self.submit(&commands, class, cancel);
        if !matches!(outcome, SubmitOutcome::WouldBlock) { commands.clear() }
        self.commands = commands;
        self.collect_deferred();
        outcome
    }

    fn begin_graph_capture(&mut self) -> AccelResult<()> {
        self.sync()?;
        self.capturing = true;
        Ok(())
    }

    fn end_graph_capture(&mut self) -> AccelResult<CapturedGraphHandle> {
        if !self.capturing { return Err(AccelError::InvalidResource) }
        self.capturing = false;
        let result = self.pool.capture(std::mem::take(&mut self.commands), &self.caps);
        self.collect_deferred();
        result
    }

    fn launch_graph(&mut self, graph: &CapturedGraphHandle, class: WorkloadClass,
        cancel: CancelToken) -> SubmitOutcome<FenceHandle> {
        if self.capturing || !self.commands.is_empty() { return SubmitOutcome::WouldBlock }
        let Ok(commands) = graph.commands(self.stream()) else { return SubmitOutcome::InvalidResource };
        self.submit(commands, class, cancel)
    }

    fn destroy_graph(&mut self, graph: CapturedGraphHandle) -> AccelResult<()> {
        self.stream().check(graph.stream())?;
        drop(graph);
        self.collect_deferred();
        Ok(())
    }
}
