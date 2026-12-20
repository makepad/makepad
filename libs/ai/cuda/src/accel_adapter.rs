//! Splash PTX on a worker's CUDA primary context. A batch uses one priority
//! stream and drains it before the worker hands back its completion fence.
#![forbid(unsafe_code)]

use crate::{driver, ptx_driver::{PtxDevice, PtxModule, CUstream}, ptx_library::Library,
    ptx_memory::{self, Pinned}, splash_aux::DeviceCache};
use makepad_ai_accel::*;
use makepad_script::{shader_ir::IrScalar, shader_ir_compute::{ComputeLayout, ComputeSlotKind}, LiveId};
use std::{cell::RefCell, collections::HashMap, rc::Rc, sync::Arc};

const NO_DEVICE: AccelError = AccelError::Unsupported(UnsupportedReason::Backend);
const BAD_LAUNCH: AccelError = AccelError::Unsupported(UnsupportedReason::Launch);

#[cfg(any(makepad_ai_cuda_kernels, test))]
fn capabilities(ordinal: u32, name: String, sm: (u32, u32), memory: u64, shared: u32) -> BackendCapabilities {
    use makepad_script::shader_ir_compute::PtxArch;
    let mut caps = BackendCapabilities::new(DeviceId { backend: BackendId::Cuda, ordinal });
    caps.name = name;
    caps.architecture = Some(sm);
    caps.device_memory_bytes = memory;
    caps.max_threadgroup_bytes = shared;
    caps.max_threads_per_group = 1024;
    caps.subgroup_size = 32;
    caps.graph_capture = true;
    // PtxDevice admits Ampere and later. Use the compiler's target selection
    // for the instruction forms it can actually issue on those devices.
    let arch = PtxArch::from_sm(sm.0, sm.1);
    caps.matrix_precisions.extend([Precision::F32, Precision::Int8]);
    let mut mma = |input, k| {
        caps.matrix_precisions.push(input);
        caps.cooperative_tiles.push(MatrixTile { input, accumulator: Precision::F32, mnk: [16, 8, k] });
    };
    mma(Precision::F16, 16);
    mma(Precision::Bf16, 16);
    if arch.supports_fp8_mma() {
        mma(Precision::F8E4M3, 32);
        mma(Precision::F8E5M2, 32);
    }
    if arch.supports_fp4_mma() { mma(Precision::NvFp4E2M1Ue4M3, 64) }
    caps
}

fn priority(class: WorkloadClass) -> driver::CudaStreamPriority {
    match class {
        WorkloadClass::RealtimeAi => driver::CudaStreamPriority::Realtime,
        WorkloadClass::InteractiveAi => driver::CudaStreamPriority::Interactive,
        WorkloadClass::BackgroundAi => driver::CudaStreamPriority::Background,
    }
}

struct Allocation {
    device: Arc<PtxDevice>,
    address: u64,
    host: Option<RefCell<Pinned>>,
}

// Resolve each address once per batch. Retaining a graph for replay is O(1).
#[derive(Default)]
struct Batch {
    graph: Option<driver::CudaGraphExec>,
    allocations: HashMap<u64, Rc<Allocation>>,
    modules: HashMap<u64, Arc<PtxModule>>,
}

impl Batch {
    fn address(&self, buffer: &BufferHandle, offset: usize) -> u64 {
        self.allocations[&buffer.slot()].address + offset as u64
    }
}

impl Drop for Allocation {
    fn drop(&mut self) {
        if self.host.is_none() {
            let _ = self.device.free(self.address);
        }
    }
}

fn validate_dispatch(layout: &ComputeLayout, launch: Launch, args: &[(Arc<str>, KernelArg)]) -> AccelResult<()> {
    if launch.block != layout.workgroup || launch.shared_mem != layout.dynamic_shared_bytes ||
        launch.grid[0] > i32::MAX as u32 || launch.grid[1] > 65535 || launch.grid[2] > 65535 {
        return Err(BAD_LAUNCH);
    }
    if args.len() != layout.slots.len() { return Err(AccelError::InvalidLayout) }
    for slot in &layout.slots {
        let (_, arg) = args.iter().find(|(name, _)| LiveId::from_str(name) == slot.name)
            .ok_or(AccelError::InvalidLayout)?;
        let scalar = match arg {
            KernelArg::Buffer(buffer, offset) => {
                let binding = layout.buffers.iter().find(|b| b.global == slot.global)
                    .ok_or(AccelError::InvalidLayout)?;
                let align = binding.alignment as usize;
                if buffer.info().alignment < align || !offset.is_multiple_of(align) ||
                    !buffer.info().bytes.is_multiple_of(align) {
                    return Err(AccelError::InvalidLayout);
                }
                buffer.check_range(*offset, binding.stride as usize)?;
                continue;
            }
            KernelArg::F32(_) => IrScalar::F32,
            KernelArg::I32(_) => IrScalar::I32,
            KernelArg::U32(_) => IrScalar::U32,
            KernelArg::I64(_) => IrScalar::I64,
            KernelArg::U64(_) => IrScalar::U64,
        };
        if slot.kind != (ComputeSlotKind::Param { scalar, lanes: 1 }) || slot.size != scalar.width() {
            return Err(AccelError::InvalidLayout);
        }
    }
    Ok(())
}

pub struct CudaAccelBackend {
    cache: Arc<DeviceCache>,
    caps: BackendCapabilities,
    streams: Vec<(driver::CudaStreamPriority, CUstream)>,
    pool: ResourcePool<Rc<Allocation>, ()>,
    libraries: HashMap<String, Library>,
    kernels: HashMap<u64, Arc<PtxModule>>,
    graphs: HashMap<u64, Rc<Batch>>,
    commands: Vec<ComputeCommand>,
    pending: Option<(FenceHandle, CUstream)>,
    capturing: bool,
    deferred: HashMap<u64, BufferHandle>,
    slot: u64,
}

impl CudaAccelBackend {
    pub fn new() -> AccelResult<Self> { Self::on_device(0) }

    pub fn probe() -> AccelResult<BackendCapabilities> {
        Self::new().map(|backend| backend.caps.clone())
    }

    /// The build script also gates the feature on platform and driver policy.
    #[cfg(not(makepad_ai_cuda_kernels))]
    pub fn on_device(_ordinal: u32) -> AccelResult<Self> { Err(NO_DEVICE) }

    #[cfg(makepad_ai_cuda_kernels)]
    pub fn on_device(ordinal: u32) -> AccelResult<Self> {
        let index = i32::try_from(ordinal).map_err(|_| NO_DEVICE)?;
        let cache = crate::splash_aux::AUX.device(index).map_err(|_| NO_DEVICE)?;
        let (name, sm, memory) = ptx_memory::properties(index).map_err(|_| NO_DEVICE)?;
        let caps = capabilities(ordinal, name, sm, memory, cache.device.max_shared_optin);
        Ok(Self {
            cache, pool: ResourcePool::new(caps.device, 0, 0)?, caps, streams: Vec::new(),
            libraries: HashMap::new(), kernels: HashMap::new(), graphs: HashMap::new(),
            commands: Vec::new(), pending: None,
            capturing: false, deferred: HashMap::new(), slot: 0,
        })
    }

    fn queue(&mut self, class: WorkloadClass) -> AccelResult<CUstream> {
        self.drain()?;
        self.cache.device.make_current().map_err(|_| AccelError::DeviceLost)?;
        let tier = priority(class);
        if let Some((_, stream)) = self.streams.iter().find(|(p, _)| *p == tier) {
            return Ok(*stream);
        }
        let stream = driver::create_priority_stream(tier).map_err(|_| AccelError::DeviceLost)?;
        self.streams.push((tier, stream));
        Ok(stream)
    }

    // Keep ownership after a failed wait. A later successful wait proves
    // quiescence but the original failure still belongs to this fence.
    fn drain(&mut self) -> AccelResult<()> {
        if let Some((fence, stream)) = self.pending {
            self.cache.device.sync_stream(stream).map_err(|_| AccelError::DeviceLost)?;
            self.pool.retire(fence, FenceState::Failed(AccelError::DeviceLost), |_, _| Ok(()))?;
            self.pending = None;
        }
        Ok(())
    }

    fn reap(&mut self) {
        if self.commands.is_empty() {
            self.deferred.retain(|_, buffer| self.pool.free(buffer).is_err());
        }
    }

    fn encode(&self, batch: &Batch, stream: CUstream) -> AccelResult<()> {
        for command in &self.commands {
            match command {
                ComputeCommand::Dispatch { kernel, launch, args } => {
                    let module = &batch.modules[&kernel.id()];
                    self.cache.launch(module, launch.grid, stream, |mut packed| {
                        for (name, arg) in args.iter() {
                            packed = match arg {
                                KernelArg::Buffer(b, offset) => packed.buffer(name, batch.address(b, *offset)),
                                KernelArg::U32(v) => packed.u32(name, *v),
                                KernelArg::I32(v) => packed.i32(name, *v),
                                KernelArg::U64(v) => packed.u64(name, *v),
                                KernelArg::I64(v) => packed.i64(name, *v),
                                KernelArg::F32(v) => packed.f32(name, *v),
                            };
                        }
                        packed
                    }).map_err(|_| AccelError::DeviceLost)?;
                }
                ComputeCommand::Copy { dst, dst_offset, src, src_offset, bytes } => {
                    ptx_memory::copy(batch.address(dst, *dst_offset), batch.address(src, *src_offset), *bytes, stream)
                        .map_err(|_| AccelError::DeviceLost)?;
                }
                ComputeCommand::Memset { dst, offset, value, bytes } => {
                    if *bytes != 0 {
                        self.cache.device.memset_u8(batch.address(dst, *offset), *value, *bytes, stream)
                            .map_err(|_| AccelError::DeviceLost)?;
                    }
                }
                // A CUDA stream orders all previous kernels and memory operations.
                ComputeCommand::Barrier => {}
            }
        }
        Ok(())
    }

    fn bind(&mut self) -> AccelResult<Batch> {
        let mut batch = Batch::default();
        let mut retain = |b: &BufferHandle| -> AccelResult<()> {
            if let std::collections::hash_map::Entry::Vacant(slot) = batch.allocations.entry(b.slot()) {
                slot.insert(self.pool.idle_backing(b)?.clone());
            }
            Ok(())
        };
        for command in &self.commands {
            match command {
                ComputeCommand::Dispatch { kernel, args, .. } => {
                    batch.modules.entry(kernel.id()).or_insert_with(|| self.kernels[&kernel.id()].clone());
                    for (_, arg) in args.iter() {
                        if let KernelArg::Buffer(b, _) = arg { retain(b)? }
                    }
                }
                ComputeCommand::Copy { src, dst, .. } => { retain(src)?; retain(dst)?; }
                ComputeCommand::Memset { dst, .. } => retain(dst)?,
                ComputeCommand::Barrier => {}
            }
        }
        Ok(batch)
    }

    fn submit(&mut self, graph: Option<Rc<Batch>>, class: WorkloadClass, cancel: CancelToken)
        -> SubmitOutcome<FenceHandle> {
        if cancel.check().is_err() { return SubmitOutcome::Cancelled }
        let stream = match self.queue(class) {
            Ok(stream) => stream,
            Err(e) => return e.into(),
        };
        // The worker has exclusive ownership until the stream drains. Once
        // admitted, errors belong to the fence, never to a retryable batch.
        let batch = match graph {
            Some(graph) => graph,
            None => match self.bind() {
                Ok(batch) => Rc::new(batch),
                Err(e) => return e.into(),
            }
        };
        let result = self.pool.submit(SubmissionGuard::new(vec![], batch.clone()), &cancel,
            |_, _| Ok(()), |_| Ok(()));
        if let SubmitOutcome::Accepted(fence) = result {
            let run = match &batch.graph {
                Some(exec) => exec.launch(stream).map_err(|_| AccelError::DeviceLost),
                None => self.encode(&batch, stream),
            };
            if let Err(error) = self.cache.device.sync_stream(stream) {
                eprintln!("CUDA stream wait failed: {error}");
                self.pending = Some((fence, stream));
                return result;
            }
            let state = match run {
                Ok(()) => FenceState::Completed,
                Err(e) => FenceState::Failed(e),
            };
            self.pool.retire(fence, state, |_, _| Ok(())).expect("live CUDA submission");
        }
        result
    }
}

impl Drop for CudaAccelBackend {
    fn drop(&mut self) {
        if self.streams.is_empty() { return }
        if self.cache.device.make_current().is_ok() {
            let _ = self.drain();
            for (_, stream) in self.streams.drain(..) {
                let _ = driver::destroy_stream(stream);
            }
            self.graphs.clear();
        }
    }
}

impl FenceBackend for CudaAccelBackend {
    fn caps(&self) -> &BackendCapabilities { &self.caps }
    fn stream(&self) -> StreamId { self.pool.stream() }
    fn fence_state(&mut self, f: FenceHandle) -> AccelResult<FenceState> {
        if self.pending.is_some_and(|(pending, _)| pending == f) { self.drain()? }
        self.pool.state(f)
    }
    fn release_fence(&mut self, f: FenceHandle) -> AccelResult<()> { self.pool.release_fence(f) }
}

impl ComputeBackend for CudaAccelBackend {
    fn alloc(&mut self, bytes: usize, domain: MemDomain) -> AccelResult<BufferHandle> {
        if bytes == 0 || bytes > isize::MAX as usize { return Err(AccelError::InvalidResource) }
        self.reap();
        let device = self.cache.device.clone();
        let (address, host) = match domain {
            MemDomain::DeviceLocal => (device.alloc(bytes).map_err(|_| AccelError::DeviceLost)?, None),
            MemDomain::HostPinned => {
                let storage = Pinned::new(device.clone(), bytes).map_err(|_| AccelError::DeviceLost)?;
                (storage.address().map_err(|_| AccelError::DeviceLost)?, Some(RefCell::new(storage)))
            }
            _ => return Err(AccelError::Unsupported(UnsupportedReason::Layout)),
        };
        let backing = Allocation { device, address, host };
        address.checked_add(bytes as u64).ok_or(AccelError::Overflow)?;
        let alignment = 1usize << address.trailing_zeros().min(usize::BITS - 1);
        self.slot = self.slot.checked_add(1).ok_or(AccelError::Overflow)?;
        self.pool.register(self.slot, AllocationInfo { bytes, alignment, domain }, Rc::new(backing))
    }

    fn alloc_host_pinned(&mut self, bytes: usize) -> AccelResult<Box<dyn AsMut<[u8]>>> {
        if bytes == 0 || bytes > isize::MAX as usize { return Err(AccelError::InvalidResource) }
        let pinned = Pinned::new(self.cache.device.clone(), bytes).map_err(|_| AccelError::DeviceLost)?;
        Ok(Box::new(pinned))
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
        let stream = self.queue(WorkloadClass::InteractiveAi)?;
        let alloc = self.pool.idle_backing(dst)?;
        if let Some(host) = &alloc.host {
            host.borrow_mut().as_mut()[offset..offset + src.len()].copy_from_slice(src);
            return Ok(());
        }
        alloc.device.upload(alloc.address + offset as u64, src, stream).map_err(|_| AccelError::DeviceLost)
    }

    fn download(&mut self, src: &BufferHandle, offset: usize, dst: &mut [u8]) -> AccelResult<()> {
        self.buffer_len(src)?;
        src.check_range(offset, dst.len())?;
        self.sync()?;
        let stream = self.queue(WorkloadClass::InteractiveAi)?;
        let alloc = self.pool.idle_backing(src)?;
        if let Some(host) = &alloc.host {
            dst.copy_from_slice(&host.borrow_mut().as_mut()[offset..offset + dst.len()]);
            return Ok(());
        }
        alloc.device.download(dst, alloc.address + offset as u64, stream).map_err(|_| AccelError::DeviceLost)
    }

    fn compile_splash_ir(&mut self, spec: SplashKernelSpec<'_>) -> AccelResult<KernelHandle> {
        if !self.libraries.contains_key(spec.source) {
            let library = Library::new(&[(spec.file, spec.source)]).map_err(|_| AccelError::InvalidLayout)?;
            self.libraries.insert(spec.source.to_owned(), library);
        }
        let library = self.libraries.get_mut(spec.source).ok_or(AccelError::InvalidResource)?;
        let module = library.get_constants(&self.cache.device, spec.entry, spec.constants)
            .map_err(|_| AccelError::Unsupported(UnsupportedReason::Operation))?;
        let layout = &module.layout;
        if layout.length_slots().next().is_some() || !layout.textures.is_empty() ||
            !layout.storage_textures.is_empty() || !layout.samplers.is_empty() {
            return Err(AccelError::Unsupported(UnsupportedReason::Layout));
        }
        let handle = self.pool.issue_kernel()?;
        self.kernels.insert(handle.id(), module);
        Ok(handle)
    }

    fn record(&mut self, command: ComputeCommand) -> AccelResult<()> {
        self.pool.validate_command(&command, &self.caps)?;
        match &command {
            ComputeCommand::Dispatch { kernel, launch, args } => {
                let module = self.kernels.get(&kernel.id()).ok_or(AccelError::InvalidResource)?;
                validate_dispatch(&module.layout, *launch, args)?;
                for (_, arg) in args.iter() {
                    if let KernelArg::Buffer(b, _) = arg { self.buffer_len(b)?; }
                }
            }
            ComputeCommand::Copy { dst, src, .. } => { self.buffer_len(dst)?; self.buffer_len(src)?; }
            ComputeCommand::Memset { dst, .. } => { self.buffer_len(dst)?; }
            ComputeCommand::Barrier => {}
        }
        self.commands.push(command);
        Ok(())
    }

    fn sync(&mut self) -> AccelResult<()> {
        if self.capturing { return Err(AccelError::WouldBlock) }
        self.drain()?;
        self.reap();
        if self.commands.is_empty() { return Ok(()) }
        let SubmitOutcome::Accepted(fence) = self.submit_batch(WorkloadClass::InteractiveAi, CancelToken::default())
            else { return Err(AccelError::DeviceLost) };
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
        let result = self.submit(None, class, cancel);
        if !matches!(result, SubmitOutcome::WouldBlock) {
            self.commands.clear();
            self.reap();
        }
        result
    }

    fn begin_graph_capture(&mut self) -> AccelResult<()> {
        if self.capturing || !self.commands.is_empty() { return Err(AccelError::WouldBlock) }
        self.capturing = true;
        Ok(())
    }

    fn end_graph_capture(&mut self) -> AccelResult<CapturedGraphHandle> {
        if !self.capturing { return Err(AccelError::InvalidResource) }
        self.capturing = false;
        // Compile/validate first. The native stream is in capture mode only
        // during encoding, with a matching end even after a failed launch.
        let result = (|| {
            let stream = self.queue(WorkloadClass::InteractiveAi)?;
            let mut batch = self.bind()?;
            driver::begin_stream_capture(stream, driver::CUDA_STREAM_CAPTURE_MODE_RELAXED)
                .map_err(|_| AccelError::Unsupported(UnsupportedReason::Capture))?;
            let encoded = self.encode(&batch, stream);
            let graph = driver::end_stream_capture(stream);
            encoded?;
            let exec = graph.and_then(|g| g.instantiate())
                .map_err(|_| AccelError::Unsupported(UnsupportedReason::Capture))?;
            batch.graph = Some(exec);
            let handle = self.pool.capture(std::mem::take(&mut self.commands), &self.caps)?;
            self.graphs.insert(handle.id(), Rc::new(batch));
            Ok(handle)
        })();
        self.commands.clear();
        self.reap();
        result
    }

    fn launch_graph(&mut self, graph: &CapturedGraphHandle, class: WorkloadClass,
        cancel: CancelToken) -> SubmitOutcome<FenceHandle> {
        if self.capturing || !self.commands.is_empty() { return SubmitOutcome::WouldBlock }
        if graph.stream() != self.stream() { return SubmitOutcome::InvalidResource }
        let Some(exec) = self.graphs.get(&graph.id()) else { return SubmitOutcome::InvalidResource };
        self.submit(Some(exec.clone()), class, cancel)
    }

    fn destroy_graph(&mut self, graph: CapturedGraphHandle) -> AccelResult<()> {
        self.stream().check(graph.stream())?;
        self.cache.device.make_current().map_err(|_| AccelError::DeviceLost)?;
        self.graphs.remove(&graph.id()).ok_or(AccelError::InvalidResource)?;
        drop(graph);
        self.reap();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tensor_capabilities_follow_ptx_target() {
        for (sm, fp8, fp4) in [((8, 0), false, false), ((8, 9), true, false), ((12, 0), true, true)] {
            let caps = capabilities(0, String::new(), sm, 4096, 1024);
            assert_eq!(caps.architecture, Some(sm));
            assert!(caps.matrix_precisions.contains(&Precision::Bf16));
            assert_eq!(caps.matrix_precisions.contains(&Precision::F8E4M3), fp8);
            assert_eq!(caps.matrix_precisions.contains(&Precision::NvFp4E2M1Ue4M3), fp4);
        }
    }

    #[test]
    fn distinct_priorities_when_supported() {
        let classes = [WorkloadClass::RealtimeAi, WorkloadClass::InteractiveAi, WorkloadClass::BackgroundAi];
        assert_eq!(classes.map(|class| priority(class).in_range(0, -2)), [-2, -1, 0]);
    }
}
