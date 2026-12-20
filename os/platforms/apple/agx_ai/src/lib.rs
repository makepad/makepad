// SPDX-License-Identifier: MIT OR Apache-2.0
//! Worker-local Apple9 compute. The renderer lends its one device for a turn.
//! Rebind the same booted device on every turn, and drain before teardown.
//! The caller tiles kernels to the CL limit and establishes dynamic index bounds.
#![forbid(unsafe_code)]

mod batch;
mod device;
mod kernel;
// Same driver-independent Splash frontend as the Apple9 compiler tests.
#[path = "../../../x86_64/nv_sass/llm/src/splash.rs"]
mod splash;

pub use device::{AgxComputeDevice, Dispatch, PageIo, UnifiedMapping, COMPUTE_ASID};
use apple_agx::uat::UAT_PAGE_SIZE;
use batch::Pending;
use device::firmware;
use kernel::Kernels;
use makepad_ai_accel::*;
use makepad_os_gpu_exec::qos::GpuQosArbiter;
use makepad_shader::{shader_ir::{FuncId, IrModule}, shader_ir_compute::build_compute_entry};
use std::{collections::BTreeMap, sync::Arc};

type Estimate = dyn Fn(&KernelHandle, Launch) -> u64;

struct Pacing {
    qos: Arc<GpuQosArbiter>,
    sample: Box<dyn Fn() -> (u64, u64)>,
    estimate: Box<Estimate>,
}

enum ByteSource {
    Buffer(BufferHandle, usize),
    Fill(u8),
}

/// Keep this on the resident worker. Each boot gets a fresh stream generation.
pub struct AgxStream<D: AgxComputeDevice> {
    caps: BackendCapabilities,
    pool: ResourcePool<D::Pages, ()>,
    next_slot: u64,
    deferred: BTreeMap<u64, BufferHandle>,
    kernels: Kernels<D::Kernel>,
    byte_kernels: [Option<KernelHandle>; 2],
    commands: Vec<ComputeCommand>,
    capturing: bool,
    pacing: Pacing,
    pending: Option<Pending<D>>,
    diagnostic: Option<String>,
}

impl<D: AgxComputeDevice> AgxStream<D> {
    /// Sample monotonic time and remaining nanoseconds after the compositor
    /// guard and outstanding work. Estimate each launch in ns, zero if unknown.
    pub fn new(ordinal: u32, qos: Arc<GpuQosArbiter>, sample: impl Fn() -> (u64, u64) + 'static,
        estimate: impl Fn(&KernelHandle, Launch) -> u64 + 'static) -> AccelResult<Self> {
        let device = DeviceId { backend: BackendId::BareMetalAgx, ordinal };
        let mut caps = BackendCapabilities::new(device);
        caps.name = "Apple9 AGX".into();
        caps.unified_memory = true;
        caps.max_threads_per_group = 1024;
        caps.subgroup_size = 32;
        caps.prefers_splash_gemm = true;
        caps.preemption = Preemption::Dispatch;
        caps.graph_capture = true;
        let pacing = Pacing { qos, sample: Box::new(sample), estimate: Box::new(estimate) };
        Ok(Self {
            caps, pool: ResourcePool::new(device, COMPUTE_ASID, 3)?, next_slot: 0,
            deferred: BTreeMap::new(), kernels: Kernels::new(), byte_kernels: [None, None],
            commands: Vec::new(), capturing: false, pacing, pending: None, diagnostic: None,
        })
    }

    pub fn bind<'a>(&'a mut self, device: &'a mut D, io: &'a mut dyn PageIo) -> AgxBackend<'a, D> {
        AgxBackend { state: self, device, io }
    }

    fn reclaim(&mut self) {
        if self.commands.is_empty() {
            self.deferred.retain(|_, handle| self.pool.free(handle).is_err());
        }
    }
}

pub struct AgxBackend<'a, D: AgxComputeDevice> {
    state: &'a mut AgxStream<D>,
    device: &'a mut D,
    io: &'a mut dyn PageIo,
}

impl<D: AgxComputeDevice> AgxBackend<'_, D> {
    /// The common error enum carries only a category. Preserve the compiler's
    /// exact unsupported op / UnverifiedEncoding or the HAL allocation error.
    pub fn diagnostic(&self) -> Option<&str> { self.state.diagnostic.as_deref() }

    pub fn compile_compute(&mut self, ir: &IrModule, entry: FuncId) -> AccelResult<KernelHandle> {
        self.state.diagnostic = None;
        self.state.kernels.compile::<D>(ir, entry, &mut self.state.pool).map_err(|e| {
            self.state.diagnostic = Some(e);
            AccelError::Unsupported(UnsupportedReason::Operation)
        })
    }

    /// Synchronous, zero-copy export. The HAL cleans the frames, calls the
    /// mapper with the actual page list, then cleans and orders access again.
    pub fn with_unified_pages<V>(&mut self, buffer: &BufferHandle,
        access: impl FnOnce(UnifiedMapping<'_>) -> V) -> AccelResult<V> {
        if buffer.info().domain != MemDomain::UnifiedShared { return Err(AccelError::InvalidResource) }
        self.handoff(buffer, |mapping, _| Ok(access(mapping)))
    }

    /// Retain the same allocation across a worker handoff. This pins identity
    /// only. The receiver must still use the owning device's scoped handoff
    /// after the producer fence retires.
    pub fn unified_lease(&mut self, buffer: &BufferHandle) -> AccelResult<D::Pages> {
        self.buffer_len(buffer)?;
        if buffer.info().domain != MemDomain::UnifiedShared { return Err(AccelError::InvalidResource) }
        Ok(self.state.pool.idle_backing(buffer)?.clone())
    }

    fn handoff<V>(&mut self, buffer: &BufferHandle,
        access: impl FnOnce(UnifiedMapping<'_>, &mut dyn PageIo) -> AccelResult<V>) -> AccelResult<V> {
        self.buffer_len(buffer)?;
        if self.state.pending.is_some() || self.state.capturing || !self.state.commands.is_empty() {
            return Err(AccelError::WouldBlock)
        }
        let pages = self.state.pool.idle_backing(buffer)?;
        self.device.with_unified_pages(pages, |m| access(m, self.io)).map_err(firmware)?
    }

    pub fn discard_batch(&mut self) {
        self.state.commands.clear();
        self.state.capturing = false;
        self.state.reclaim();
    }

    // Copies and fills use ordinary validated Splash dispatches, so captures,
    // offsets, barriers and rejected batches all follow the same path.
    fn byte_command(&mut self, dst: BufferHandle, offset: usize, bytes: usize,
        source: ByteSource) -> AccelResult<()> {
        self.buffer_len(&dst)?;
        if let ByteSource::Buffer(src, _) = &source { self.buffer_len(src)?; }
        if bytes == 0 { return Ok(()) }
        let position = |at: usize| {
            u32::try_from(at + bytes - 1).map_err(|_| AccelError::Overflow)?;
            Ok(KernelArg::U32(at as u32))
        };
        let n = u32::try_from(bytes).map_err(|_| AccelError::Overflow)?;
        let mut args = vec![("dst".into(), KernelArg::Buffer(dst, 0)),
            ("to_byte".into(), position(offset)?), ("n".into(), KernelArg::U32(n))];
        let (index, entry) = match source {
            ByteSource::Buffer(src, from) => {
                args.push(("src".into(), KernelArg::Buffer(src, 0)));
                args.push(("from_byte".into(), position(from)?));
                (0, "copy_bytes")
            }
            ByteSource::Fill(value) => {
                args.push(("value".into(), KernelArg::U32(value.into())));
                (1, "fill_bytes")
            }
        };
        let kernel = if let Some(k) = &self.state.byte_kernels[index] { k.clone() } else {
            let k = self.compile_splash_ir(SplashKernelSpec { file: "bytes.splash",
                source: include_str!("bytes.splash"), entry, constants: &[] })?;
            self.state.byte_kernels[index] = Some(k.clone());
            k
        };
        let launch = Launch { grid: [n.div_ceil(256), 1, 1], block: [256, 1, 1], shared_mem: 0 };
        self.launch_kernel(kernel, launch, args.into())
    }
}

impl<D: AgxComputeDevice> FenceBackend for AgxBackend<'_, D> {
    fn caps(&self) -> &BackendCapabilities { &self.state.caps }
    fn stream(&self) -> StreamId { self.state.pool.stream() }
    fn fence_state(&mut self, fence: FenceHandle) -> AccelResult<FenceState> {
        match self.state.pool.state(fence)? {
            FenceState::Pending => self.progress(),
            state => Ok(state),
        }
    }
    fn release_fence(&mut self, fence: FenceHandle) -> AccelResult<()> {
        self.state.pool.release_fence(fence)
    }
}

impl<D: AgxComputeDevice> ComputeBackend for AgxBackend<'_, D> {
    fn alloc(&mut self, bytes: usize, domain: MemDomain) -> AccelResult<BufferHandle> {
        if !matches!(domain, MemDomain::UnifiedShared | MemDomain::DeviceLocal) {
            return Err(AccelError::Unsupported(UnsupportedReason::Backend))
        }
        if bytes == 0 { return Err(AccelError::InvalidResource) }
        self.state.reclaim();
        let pages = self.device.alloc_unified_pages(bytes as u64).map_err(|e| {
            self.state.diagnostic = Some(e);
            AccelError::InvalidResource
        })?;
        let info = AllocationInfo { bytes, alignment: UAT_PAGE_SIZE as usize, domain };
        self.state.next_slot = self.state.next_slot.checked_add(1).ok_or(AccelError::Overflow)?;
        self.state.pool.register(self.state.next_slot, info, pages)
    }

    fn free(&mut self, buffer: BufferHandle) -> AccelResult<()> {
        self.buffer_len(&buffer)?;
        // Captures pin the allocation. Accepted launches independently own
        // their HAL lease through every suffix, even if a graph is destroyed.
        if self.state.commands.is_empty() {
            match self.state.pool.free(&buffer) {
                Ok(_) => return Ok(()),
                Err(AccelError::WouldBlock) => {}
                Err(e) => return Err(e),
            }
        }
        self.state.deferred.insert(buffer.slot(), buffer);
        Ok(())
    }

    fn buffer_len(&self, buffer: &BufferHandle) -> AccelResult<usize> {
        if self.state.deferred.contains_key(&buffer.slot()) { return Err(AccelError::InvalidResource) }
        self.state.pool.buffer_len(buffer)
    }

    fn upload(&mut self, dst: &BufferHandle, offset: usize, src: &[u8]) -> AccelResult<()> {
        dst.check_range(offset, src.len())?;
        self.handoff(dst, |m, io| m.transfer(offset, src.len(), |pa, range| io.write(pa, &src[range])))
    }

    fn download(&mut self, src: &BufferHandle, offset: usize, dst: &mut [u8]) -> AccelResult<()> {
        src.check_range(offset, dst.len())?;
        self.handoff(src, |m, io| m.transfer(offset, dst.len(), |pa, range| io.read(pa, &mut dst[range])))
    }

    fn compile_splash_ir(&mut self, spec: SplashKernelSpec<'_>) -> AccelResult<KernelHandle> {
        let mut kernels = splash::lower_document(spec.file, spec.source, &[spec.entry], spec.constants)
            .map_err(|e| {
                self.state.diagnostic = Some(e);
                AccelError::Unsupported(UnsupportedReason::Operation)
            })?;
        let mut kernel = kernels.pop().ok_or(AccelError::InvalidResource)?;
        if kernel.name != spec.entry { return Err(AccelError::InvalidResource) }
        let entry = build_compute_entry(&mut kernel.ir, kernel.main);
        self.compile_compute(&kernel.ir, entry)
    }

    fn record(&mut self, command: ComputeCommand) -> AccelResult<()> {
        self.state.pool.validate_command(&command, self.caps())?;
        match &command {
            ComputeCommand::Dispatch { kernel, launch, args } => {
                let bindings = self.state.kernels.get(kernel)?.bind(*launch, args)?;
                for (b, _) in bindings.buffers { self.buffer_len(b)?; }
            }
            ComputeCommand::Copy { dst, dst_offset, src, src_offset, bytes } =>
                return self.byte_command(dst.clone(), *dst_offset, *bytes, ByteSource::Buffer(src.clone(), *src_offset)),
            ComputeCommand::Memset { dst, offset, value, bytes } =>
                return self.byte_command(dst.clone(), *offset, *bytes, ByteSource::Fill(*value)),
            ComputeCommand::Barrier => {}
        }
        self.state.commands.push(command);
        Ok(())
    }

    fn sync(&mut self) -> AccelResult<()> {
        match self.progress()? {
            FenceState::Completed if !self.state.capturing && self.state.commands.is_empty() => Ok(()),
            FenceState::Cancelled => Err(AccelError::Cancelled),
            FenceState::Failed(e) => Err(e),
            _ => Err(AccelError::WouldBlock),
        }
    }

    fn submit_batch(&mut self, class: WorkloadClass, cancel: CancelToken) -> SubmitOutcome<FenceHandle> {
        let mut commands = std::mem::take(&mut self.state.commands);
        let result = self.submit(&commands, class, cancel);
        if matches!(result, SubmitOutcome::Accepted(_) | SubmitOutcome::Cancelled) && !self.state.capturing {
            commands.clear();
        }
        self.state.commands = commands;
        self.state.reclaim();
        result
    }

    fn begin_graph_capture(&mut self) -> AccelResult<()> {
        self.sync()?;
        self.state.capturing = true;
        Ok(())
    }

    fn end_graph_capture(&mut self) -> AccelResult<CapturedGraphHandle> {
        if !self.state.capturing { return Err(AccelError::InvalidResource) }
        self.state.capturing = false;
        self.state.pool.capture(std::mem::take(&mut self.state.commands), &self.state.caps)
    }

    fn launch_graph(&mut self, graph: &CapturedGraphHandle, class: WorkloadClass, cancel: CancelToken)
        -> SubmitOutcome<FenceHandle> {
        let Ok(commands) = graph.commands(self.stream()) else { return SubmitOutcome::InvalidResource };
        if !self.state.commands.is_empty() { return SubmitOutcome::WouldBlock }
        self.submit(commands, class, cancel)
    }

    fn destroy_graph(&mut self, graph: CapturedGraphHandle) -> AccelResult<()> {
        self.stream().check(graph.stream())?;
        drop(graph);
        self.state.reclaim();
        Ok(())
    }
}
