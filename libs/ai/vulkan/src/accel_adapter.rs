//! One Vulkan command stream per inference worker. The shared compute queue
//! has a single priority. Workload admission belongs to the worker scheduler.
#![forbid(unsafe_code)]

use crate::{Buffer, BufferKind, CooperativeMatrixShape, Device, DeviceFeatures, Kernel, Library, Stream};
use makepad_ai_accel::*;
use makepad_script::makepad_live_id::LiveId;
use makepad_script::shader_ir::IrScalar;
use makepad_script::shader_ir_compute::{ComputeLayout, ComputeSlotKind};
use makepad_vulkan::vk::{ComponentTypeKHR as Component, ScopeKHR};
use std::{collections::HashMap, sync::Arc};

const BAD_LAUNCH: AccelError = AccelError::Unsupported(UnsupportedReason::Launch);
const NO_BACKEND: AccelError = AccelError::Unsupported(UnsupportedReason::Backend);

fn matrix_support(caps: &mut BackendCapabilities, shapes: &[CooperativeMatrixShape], bf16: bool) {
    // The generated bindings name this component only in their debug formatter.
    const BF16: Component = Component::from_raw(1000141000);
    for s in shapes {
        if s.scope != ScopeKHR::SUBGROUP || s.saturating || s.a != s.b || s.c != s.result {
            continue;
        }
        let float = |c| match c {
            Component::FLOAT16 => Some(Precision::F16),
            Component::FLOAT32 => Some(Precision::F32),
            BF16 if bf16 => Some(Precision::Bf16),
            _ => None,
        };
        let input = match (s.a, s.c) {
            (Component::SINT8, Component::SINT32) => Precision::Int8,
            (a, c) if float(c).is_some() => {
                let Some(p) = float(a) else { continue };
                p
            }
            _ => continue,
        };
        if !caps.matrix_precisions.contains(&input) { caps.matrix_precisions.push(input); }
        // The accelerator vocabulary has no integer accumulator yet.
        let Some(accumulator) = float(s.c) else { continue };
        let [Ok(m), Ok(n), Ok(k)] = [s.m, s.n, s.k].map(u16::try_from) else { continue };
        caps.cooperative_tiles.push(MatrixTile { input, accumulator, mnk: [m, n, k] });
    }
}

fn capabilities(f: &DeviceFeatures) -> BackendCapabilities {
    let mut caps = BackendCapabilities::new(DeviceId { backend: BackendId::Vulkan, ordinal: 0 });
    caps.name = f.name.clone();
    caps.device_memory_bytes = f.device_heap_bytes;
    caps.subgroup_size = f.subgroup_size;
    caps.max_threads_per_group = f.max_workgroup_invocations;
    caps.max_threadgroup_bytes = f.max_shared_bytes;
    caps.unified_memory = f.unified_memory;
    if f.unified_memory { caps.coherency = CoherencyMode::HardwareCoherent; }
    caps.prefers_splash_gemm = true;
    caps.graph_capture = true;
    // The router also admits ordinary arithmetic without a cooperative tile.
    caps.matrix_precisions.push(Precision::F32);
    if f.shader_f16 && f.storage_16bit { caps.matrix_precisions.push(Precision::F16); }
    if f.shader_bfloat16 && f.storage_16bit { caps.matrix_precisions.push(Precision::Bf16); }
    if f.cooperative_matrix {
        matrix_support(&mut caps, &f.cooperative_matrix_shapes, f.shader_bfloat16_coopmat);
    }
    caps
}

fn validate_dispatch(layout: &ComputeLayout, launch: Launch, args: &[(Arc<str>, KernelArg)]) -> AccelResult<()> {
    // DeviceFeatures exposes block dimensions but not grid limits. Only use
    // the workgroup counts guaranteed by Vulkan on each axis.
    if launch.block != layout.workgroup || launch.shared_mem != 0 || launch.grid.iter().any(|&n| n > 65535) {
        return Err(BAD_LAUNCH);
    }
    if layout.slots.len() != args.len() { return Err(AccelError::InvalidLayout); }
    for slot in &layout.slots {
        let (_, arg) = args.iter().find(|(name, _)| LiveId::from_str(name) == slot.name)
            .ok_or(AccelError::InvalidLayout)?;
        match (slot.kind, arg) {
            (ComputeSlotKind::Buffer { .. }, KernelArg::Buffer(b, offset)) => {
                let binding = layout.buffers.iter().find(|binding| binding.global == slot.global)
                    .ok_or(AccelError::InvalidLayout)?;
                let align = binding.alignment as usize;
                if b.info().alignment < align || !offset.is_multiple_of(align) || !b.info().bytes.is_multiple_of(align) {
                    return Err(AccelError::InvalidLayout);
                }
                b.check_range(*offset, binding.stride as usize)?;
            }
            (ComputeSlotKind::Param { scalar: IrScalar::U32, lanes: 1 }, KernelArg::U32(_)) |
            (ComputeSlotKind::Param { scalar: IrScalar::I32, lanes: 1 }, KernelArg::I32(_)) |
            (ComputeSlotKind::Param { scalar: IrScalar::U64, lanes: 1 }, KernelArg::U64(_)) |
            (ComputeSlotKind::Param { scalar: IrScalar::I64, lanes: 1 }, KernelArg::I64(_)) |
            (ComputeSlotKind::Param { scalar: IrScalar::F32, lanes: 1 }, KernelArg::F32(_)) => {}
            _ => return Err(AccelError::InvalidLayout),
        }
    }
    Ok(())
}

/// The Vulkan stream exposes a blocking fence wait. Submit on an inference
/// worker. Normally the returned fence has already retired.
pub struct VulkanAccelBackend {
    stream: Stream,
    pool: ResourcePool<Arc<Buffer>, ()>,
    caps: BackendCapabilities,
    slot: u64,
    kernels: HashMap<u64, Arc<Kernel>>,
    libraries: HashMap<String, Library>,
    commands: Vec<ComputeCommand>,
    capturing: bool,
    deferred: HashMap<u64, BufferHandle>,
    pending: Option<FenceHandle>,
    device: Arc<Device>,
}

impl VulkanAccelBackend {
    pub fn probe() -> AccelResult<BackendCapabilities> {
        Ok(capabilities(&Device::shared().map_err(|_| NO_BACKEND)?.features))
    }

    pub fn new() -> AccelResult<Self> {
        let device = Device::shared().map_err(|_| NO_BACKEND)?;
        let caps = capabilities(&device.features);
        Ok(Self {
            stream: device.stream(0).map_err(|_| AccelError::DeviceLost)?,
            pool: ResourcePool::new(caps.device, 0, 0)?, caps, slot: 0,
            kernels: HashMap::new(), libraries: HashMap::new(), commands: Vec::new(),
            capturing: false, deferred: HashMap::new(), pending: None, device,
        })
    }

    fn drain(&mut self) -> AccelResult<()> {
        if let Some(fence) = self.pending {
            self.stream.wait().map_err(|_| AccelError::DeviceLost)?;
            self.pool.retire(fence, FenceState::Completed, |_, _| Ok(()))?;
            self.pending = None;
        }
        Ok(())
    }

    fn reap(&mut self) {
        if self.commands.is_empty() && self.pending.is_none() {
            self.deferred.retain(|_, buffer| self.pool.free(buffer).is_err());
        }
    }

    // vkCmdFillBuffer requires whole words. Use coherent staging for just
    // the partial words so a byte fill never overwrites its neighbours.
    fn fill(&mut self, dst: &Buffer, offset: usize, bytes: usize, value: u8,
        retained: &mut Vec<Arc<Buffer>>) -> AccelResult<()> {
        let head = bytes.min(offset.wrapping_neg() & 3);
        let tail = (bytes - head) & 3;
        let middle = bytes - head - tail;
        if middle != 0 {
            self.stream.fill(dst, (offset + head) as u64, middle as u64, u32::from_ne_bytes([value; 4]));
        }
        if head + tail != 0 {
            let staging = self.device.buffer(4, BufferKind::Staging).map_err(|_| AccelError::DeviceLost)?;
            self.device.upload(&staging, 0, &[value; 4]).map_err(|_| AccelError::DeviceLost)?;
            if head != 0 { self.stream.copy(&staging, 0, dst, offset as u64, head as u64); }
            if tail != 0 { self.stream.copy(&staging, 0, dst, (offset + bytes - tail) as u64, tail as u64); }
            retained.push(Arc::new(staging));
        }
        Ok(())
    }

    fn submit(&mut self, commands: &[ComputeCommand], cancel: CancelToken) -> AccelResult<SubmitOutcome<FenceHandle>> {
        cancel.check()?;
        self.drain()?;
        self.stream.begin().map_err(|_| AccelError::DeviceLost)?;
        // Vulkan allows overlapping transfer and compute commands. This
        // stream promises ordered execution, including adjacent writes.
        let mut barrier_needed = true;
        // Keep native owners in the guard even if the driver fails a wait
        // and the caller destroys a graph or drops this worker.
        let mut buffers = Vec::new();
        let mut kernels = Vec::new();
        for cmd in commands {
            if barrier_needed { self.stream.barrier(); }
            barrier_needed = !matches!(cmd, ComputeCommand::Barrier);
            match cmd {
                ComputeCommand::Dispatch { kernel, launch, args } => {
                    let k = self.kernels.get(&kernel.id()).ok_or(AccelError::InvalidResource)?;
                    let mut packed = k.args();
                    for (name, arg) in args.iter() {
                        packed = match arg {
                            KernelArg::Buffer(b, offset) => {
                                let buf = self.pool.idle_backing(b)?;
                                buffers.push(buf.clone());
                                packed.buffer(name, buf.address.checked_add(*offset as u64).ok_or(AccelError::Overflow)?)
                            }
                            KernelArg::U32(v) => packed.u32(name, *v),
                            KernelArg::I32(v) => packed.i32(name, *v),
                            KernelArg::U64(v) => packed.u64(name, *v),
                            KernelArg::I64(v) => packed.i64(name, *v),
                            KernelArg::F32(v) => packed.f32(name, *v),
                        };
                    }
                    self.stream.dispatch(&packed, launch.grid);
                    kernels.push(k.clone());
                }
                ComputeCommand::Copy { src, src_offset, dst, dst_offset, bytes } => {
                    if *bytes == 0 { continue; }
                    let src = self.pool.idle_backing(src)?.clone();
                    let dst = self.pool.idle_backing(dst)?.clone();
                    self.stream.copy(&src, *src_offset as u64, &dst, *dst_offset as u64, *bytes as u64);
                    buffers.extend([src, dst]);
                }
                ComputeCommand::Memset { dst, offset, bytes, value } => {
                    let dst = self.pool.idle_backing(dst)?.clone();
                    self.fill(&dst, *offset, *bytes, *value, &mut buffers)?;
                    buffers.push(dst);
                }
                ComputeCommand::Barrier => {}
            }
        }
        if barrier_needed { self.stream.barrier(); }
        let guard = SubmissionGuard::new(vec![], (buffers, kernels));
        let result = self.pool.submit(guard, &cancel, |_, _| Ok(()), |_| {
            self.stream.submit().map_err(|_| AccelError::DeviceLost)
        });
        if let SubmitOutcome::Accepted(fence) = result {
            self.pending = Some(fence);
            // A failed wait cannot turn a successful queue submission into
            // a rejection. Leave the guard pinned for the next sync.
            if let Err(e) = self.drain() { eprintln!("Vulkan fence wait failed: {e:?}"); }
        }
        Ok(result)
    }
}

impl Drop for VulkanAccelBackend {
    fn drop(&mut self) {
        let _ = self.drain();
    }
}

impl FenceBackend for VulkanAccelBackend {
    fn caps(&self) -> &BackendCapabilities { &self.caps }
    fn stream(&self) -> StreamId { self.pool.stream() }
    fn fence_state(&mut self, fence: FenceHandle) -> AccelResult<FenceState> {
        if self.pending == Some(fence) { self.drain()?; }
        self.pool.state(fence)
    }
    fn release_fence(&mut self, fence: FenceHandle) -> AccelResult<()> {
        self.pool.release_fence(fence)
    }
}

impl ComputeBackend for VulkanAccelBackend {
    fn alloc(&mut self, bytes: usize, domain: MemDomain) -> AccelResult<BufferHandle> {
        self.reap();
        if bytes == 0 || bytes as u64 > self.device.features.max_allocation_bytes {
            return Err(AccelError::InvalidResource);
        }
        let kind = match domain {
            MemDomain::DeviceLocal => BufferKind::Device,
            MemDomain::UnifiedShared if self.caps.unified_memory => BufferKind::Device,
            MemDomain::HostPinned => BufferKind::Staging,
            _ => return Err(AccelError::Unsupported(UnsupportedReason::Layout)),
        };
        let buffer = self.device.buffer(bytes as u64, kind).map_err(|_| AccelError::DeviceLost)?;
        if buffer.address == 0 { return Err(AccelError::InvalidResource); }
        let alignment = 1usize << buffer.address.trailing_zeros().min(usize::BITS - 1);
        self.slot = self.slot.checked_add(1).ok_or(AccelError::Overflow)?;
        self.pool.register(self.slot, AllocationInfo { bytes, alignment, domain }, Arc::new(buffer))
    }

    fn free(&mut self, buffer: BufferHandle) -> AccelResult<()> {
        self.buffer_len(&buffer)?;
        if self.commands.is_empty() && self.pending.is_none() {
            match self.pool.free(&buffer) {
                Ok(_) => return Ok(()),
                Err(AccelError::WouldBlock) => {}
                Err(e) => return Err(e),
            }
        }
        self.deferred.insert(buffer.slot(), buffer);
        Ok(())
    }

    fn buffer_len(&self, buffer: &BufferHandle) -> AccelResult<usize> {
        if self.deferred.contains_key(&buffer.slot()) { return Err(AccelError::InvalidResource); }
        self.pool.buffer_len(buffer)
    }

    fn upload(&mut self, dst: &BufferHandle, offset: usize, src: &[u8]) -> AccelResult<()> {
        self.buffer_len(dst)?;
        dst.check_range(offset, src.len())?;
        self.sync()?;
        if src.is_empty() { return Ok(()); }
        self.device.upload(self.pool.idle_backing(dst)?, offset as u64, src).map_err(|_| AccelError::DeviceLost)
    }

    fn download(&mut self, src: &BufferHandle, offset: usize, dst: &mut [u8]) -> AccelResult<()> {
        self.buffer_len(src)?;
        src.check_range(offset, dst.len())?;
        self.sync()?;
        if dst.is_empty() { return Ok(()); }
        let bytes = self.device.download(self.pool.idle_backing(src)?, offset as u64, dst.len())
            .map_err(|_| AccelError::DeviceLost)?;
        dst.copy_from_slice(&bytes);
        Ok(())
    }

    fn compile_splash_ir(&mut self, spec: SplashKernelSpec<'_>) -> AccelResult<KernelHandle> {
        if !self.libraries.contains_key(spec.source) {
            let library = Library::new(&[(spec.file, spec.source)]).map_err(|_| AccelError::InvalidResource)?;
            self.libraries.insert(spec.source.to_owned(), library);
        }
        let library = self.libraries.get_mut(spec.source).ok_or(AccelError::InvalidResource)?;
        let compiled = library.compile_for_device(&self.device, spec.entry, spec.constants)
            .map_err(|_| AccelError::InvalidResource)?;
        let layout = &compiled.layout;
        if layout.param_binding.is_some() || !layout.textures.is_empty() || !layout.storage_textures.is_empty()
            || !layout.samplers.is_empty() || layout.length_slots().next().is_some() {
            return Err(AccelError::Unsupported(UnsupportedReason::Layout));
        }
        Launch { grid: [1; 3], block: layout.workgroup, shared_mem: layout.shared_bytes }.validate(&self.caps)?;
        if layout.workgroup.iter().zip(self.device.features.max_workgroup_size).any(|(&n, max)| n > max) {
            return Err(BAD_LAUNCH);
        }
        let kernel = self.device.kernel(spec.entry, &compiled, None).map_err(|_| BAD_LAUNCH)?;
        let handle = self.pool.issue_kernel()?;
        self.kernels.insert(handle.id(), Arc::new(kernel));
        Ok(handle)
    }

    fn record(&mut self, command: ComputeCommand) -> AccelResult<()> {
        self.pool.validate_command(&command, &self.caps)?;
        match &command {
            ComputeCommand::Dispatch { kernel, launch, args } => {
                let k = self.kernels.get(&kernel.id()).ok_or(AccelError::InvalidResource)?;
                validate_dispatch(&k.layout, *launch, args)?;
                for (_, arg) in args.iter() {
                    if let KernelArg::Buffer(b, _) = arg { self.buffer_len(b)?; }
                }
            }
            ComputeCommand::Copy { src, dst, .. } => { self.buffer_len(src)?; self.buffer_len(dst)?; }
            ComputeCommand::Memset { dst, .. } => { self.buffer_len(dst)?; }
            ComputeCommand::Barrier => {}
        }
        self.commands.push(command);
        Ok(())
    }

    fn sync(&mut self) -> AccelResult<()> {
        if self.capturing { return Err(AccelError::WouldBlock); }
        self.drain()?;
        if self.commands.is_empty() {
            self.reap();
            return Ok(());
        }
        let fence = match self.submit_batch(WorkloadClass::BackgroundAi, CancelToken::default()) {
            SubmitOutcome::Accepted(fence) => fence,
            SubmitOutcome::WouldBlock => return Err(AccelError::WouldBlock),
            _ => return Err(AccelError::DeviceLost),
        };
        self.drain()?;
        self.release_fence(fence)
    }

    fn submit_batch(&mut self, _class: WorkloadClass, cancel: CancelToken) -> SubmitOutcome<FenceHandle> {
        if self.capturing { return SubmitOutcome::WouldBlock; }
        let mut commands = std::mem::take(&mut self.commands);
        let outcome = self.submit(&commands, cancel).unwrap_or_else(Into::into);
        if !matches!(outcome, SubmitOutcome::WouldBlock) { commands.clear(); }
        self.commands = commands;
        self.reap();
        outcome
    }

    fn begin_graph_capture(&mut self) -> AccelResult<()> {
        if self.capturing || !self.commands.is_empty() { return Err(AccelError::WouldBlock); }
        self.drain()?;
        self.capturing = true;
        Ok(())
    }

    fn end_graph_capture(&mut self) -> AccelResult<CapturedGraphHandle> {
        if !self.capturing { return Err(AccelError::InvalidResource); }
        self.capturing = false;
        let result = self.pool.capture(std::mem::take(&mut self.commands), &self.caps);
        self.reap();
        result
    }

    fn launch_graph(&mut self, graph: &CapturedGraphHandle, _class: WorkloadClass,
        cancel: CancelToken) -> SubmitOutcome<FenceHandle> {
        let Ok(commands) = graph.commands(self.stream()) else { return SubmitOutcome::InvalidResource };
        if self.capturing || !self.commands.is_empty() { return SubmitOutcome::WouldBlock; }
        self.submit(commands, cancel).unwrap_or_else(Into::into)
    }

    fn destroy_graph(&mut self, graph: CapturedGraphHandle) -> AccelResult<()> {
        self.stream().check(graph.stream())?;
        drop(graph);
        self.drain()?;
        self.reap();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_only_usable_matrix_shapes() {
        let mut caps = BackendCapabilities::new(DeviceId { backend: BackendId::Vulkan, ordinal: 0 });
        let tile = CooperativeMatrixShape {
            m: 16, n: 8, k: 16, a: Component::FLOAT16, b: Component::FLOAT16,
            c: Component::FLOAT32, result: Component::FLOAT32, scope: ScopeKHR::SUBGROUP,
            saturating: false,
        };
        matrix_support(&mut caps, &[
            tile, CooperativeMatrixShape { saturating: true, ..tile },
            CooperativeMatrixShape { b: Component::FLOAT32, ..tile },
            CooperativeMatrixShape { result: Component::FLOAT16, ..tile },
        ], false);
        assert_eq!(caps.matrix_precisions, [Precision::F16]);
        assert_eq!(caps.cooperative_tiles, [MatrixTile {
            input: Precision::F16, accumulator: Precision::F32, mnk: [16, 8, 16],
        }]);
    }

    #[test]
    fn validate_splash_arguments_without_a_driver() {
        let mut library = Library::new(&[("elementwise.splash", include_str!("../kernels/elementwise.splash"))]).unwrap();
        assert!(library.compile("missing").is_err());
        let compiled = library.compile_constants("scale", &[("workgroup_size", 32)]).unwrap();
        assert!(compiled.code.as_spirv().is_some());
        let device = DeviceId { backend: BackendId::Vulkan, ordinal: 0 };
        let mut pool = ResourcePool::<(), ()>::new(device, 0, 0).unwrap();
        let info = AllocationInfo { bytes: 8, alignment: 4, domain: MemDomain::DeviceLocal };
        let src = pool.register(1, info, ()).unwrap();
        let dst = pool.register(2, info, ()).unwrap();
        let launch = Launch { grid: [1; 3], block: [32, 1, 1], shared_mem: 0 };
        let mut args = [
            ("scale".into(), KernelArg::F32(2.0)), ("dst".into(), KernelArg::Buffer(dst, 0)),
            ("n".into(), KernelArg::U32(1)), ("src".into(), KernelArg::Buffer(src.clone(), 0)),
        ];
        let layout = &compiled.layout;
        validate_dispatch(layout, launch, &args).unwrap();
        assert_eq!(validate_dispatch(layout, Launch { block: [1; 3], ..launch }, &args), Err(BAD_LAUNCH));
        assert!(validate_dispatch(layout, launch, &args[..3]).is_err());
        args[3].1 = KernelArg::Buffer(src.clone(), 1);
        assert_eq!(validate_dispatch(layout, launch, &args), Err(AccelError::InvalidLayout));
        args[3].1 = KernelArg::Buffer(src, 8);
        assert_eq!(validate_dispatch(layout, launch, &args), Err(AccelError::InvalidResource));
        args[3] = args[2].clone();
        assert!(validate_dispatch(layout, launch, &args).is_err());
    }
}
