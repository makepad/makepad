//! One ordered stream per worker. Adapters keep their driver objects local,
//! including pinned storage and any native capture or kernel tables.
use crate::{AccelError, AccelResult, AccessMode, BackendCapabilities, BufferHandle, CancelToken,
    FenceHandle, FenceState, MappingHandle, MemDomain, ResourcePool, StorageEncoding, StreamId,
    SubmissionGuard, SubmitOutcome, TensorSpec, TensorView, UnsupportedReason, WorkloadClass};
use alloc::{boxed::Box, collections::BTreeMap, sync::Arc, vec::Vec};

#[derive(Clone, Copy, Debug)]
pub struct SplashKernelSpec<'a> {
    pub file: &'a str,
    pub source: &'a str,
    pub entry: &'a str,
    pub constants: &'a [(&'a str, u32)],
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Launch {
    pub grid: [u32; 3],
    pub block: [u32; 3],
    pub shared_mem: u32,
}

impl Launch {
    pub fn validate(self, caps: &BackendCapabilities) -> AccelResult<()> {
        let threads = self.block.into_iter().try_fold(1u32, u32::checked_mul);
        if self.grid.contains(&0) || self.block.contains(&0) ||
            threads.is_none_or(|n| n > caps.max_threads_per_group) ||
            self.shared_mem > caps.max_threadgroup_bytes {
            return Err(AccelError::Unsupported(UnsupportedReason::Launch));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct KernelHandle {
    stream: StreamId,
    id: u64,
}

impl KernelHandle {
    pub fn stream(&self) -> StreamId { self.stream }
    pub fn id(&self) -> u64 { self.id }
}

#[derive(Clone, Debug)]
pub enum KernelArg {
    Buffer(BufferHandle, usize),
    U32(u32),
    I32(i32),
    U64(u64),
    I64(i64),
    F32(f32),
}

/// The named parameters can be shared across worker submissions and captures.
#[derive(Clone, Debug)]
pub enum ComputeCommand {
    Dispatch { kernel: KernelHandle, launch: Launch, args: Arc<[(Arc<str>, KernelArg)]> },
    Copy { dst: BufferHandle, dst_offset: usize, src: BufferHandle, src_offset: usize, bytes: usize },
    Memset { dst: BufferHandle, offset: usize, value: u8, bytes: usize },
    Barrier,
}

#[derive(Debug)]
pub struct CapturedGraphHandle {
    stream: StreamId,
    id: u64,
    commands: Arc<[ComputeCommand]>,
    resources: Arc<[CapturedResource]>,
}

#[derive(Debug)]
struct CapturedResource {
    buffer: BufferHandle,
    access: AccessMode,
    _pin: Arc<()>,
}

impl CapturedGraphHandle {
    pub fn id(&self) -> u64 { self.id }
    pub fn stream(&self) -> StreamId { self.stream }

    pub fn commands(&self, stream: StreamId) -> AccelResult<&[ComputeCommand]> {
        self.stream.check(stream)?;
        Ok(&self.commands)
    }
}

impl<B, M> ResourcePool<B, M> {
    pub fn issue_kernel(&mut self) -> AccelResult<KernelHandle> {
        Ok(KernelHandle { stream: self.stream(), id: self.issue()? })
    }

    /// Check all ranges and identities before recording or submitting anything.
    /// The kernel adapter additionally verifies its declared binding spans.
    pub fn validate_command(&self, command: &ComputeCommand, caps: &BackendCapabilities)
        -> AccelResult<()> {
        self.visit_buffers(command, caps, |_, _| Ok(()))
    }

    fn visit_buffers(&self, command: &ComputeCommand, caps: &BackendCapabilities,
        mut visit: impl FnMut(&BufferHandle, AccessMode) -> AccelResult<()>) -> AccelResult<()> {
        if caps.device != self.stream().device() { return Err(AccelError::InvalidResource) }
        let mut range = |b: &BufferHandle, offset, bytes, access| {
            self.buffer_len(b)?;
            b.check_range(offset, bytes)?;
            visit(b, access)
        };
        match command {
            ComputeCommand::Dispatch { kernel, launch, args } => {
                self.stream().check(kernel.stream)?;
                launch.validate(caps)?;
                for (_, arg) in args.iter() {
                    if let KernelArg::Buffer(b, offset) = arg {
                        range(b, *offset, 1, AccessMode::ReadWrite)?;
                    }
                }
            }
            ComputeCommand::Copy { dst, dst_offset, src, src_offset, bytes } => {
                range(dst, *dst_offset, *bytes, AccessMode::ReadWrite)?;
                range(src, *src_offset, *bytes, AccessMode::ReadOnly)?;
                if dst == src && dst_offset.abs_diff(*src_offset) < *bytes {
                    return Err(AccelError::InvalidResource);
                }
            }
            ComputeCommand::Memset { dst, offset, bytes, .. } => {
                range(dst, *offset, *bytes, AccessMode::ReadWrite)?;
            }
            ComputeCommand::Barrier => {}
        }
        Ok(())
    }

    pub fn capture(&mut self, commands: Vec<ComputeCommand>, caps: &BackendCapabilities)
        -> AccelResult<CapturedGraphHandle> {
        if !caps.graph_capture { return Err(AccelError::Unsupported(UnsupportedReason::Capture)) }
        let mut resources = BTreeMap::new();
        for cmd in &commands {
            self.visit_buffers(cmd, caps, |buffer, access| {
                let resource = resources.entry(buffer.slot()).or_insert(CapturedResource {
                    buffer: buffer.clone(), access, _pin: self.pin(buffer)?,
                });
                if access == AccessMode::ReadWrite { resource.access = access }
                Ok(())
            })?;
        }
        Ok(CapturedGraphHandle {
            stream: self.stream(), id: self.issue()?, commands: commands.into(),
            resources: resources.into_values().collect(),
        })
    }

    /// Resolve fresh mappings per replay, retaining even a destroyed capture's
    /// commands and pins while the device is using them. Unannotated kernel
    /// arguments conservatively require exclusive access to the whole buffer.
    pub fn replay_guard(&self, graph: &CapturedGraphHandle,
        mut mapping: impl FnMut(&BufferHandle) -> AccelResult<MappingHandle>)
        -> AccelResult<SubmissionGuard> {
        self.stream().check(graph.stream)?;
        let mut views = Vec::with_capacity(graph.resources.len());
        for resource in graph.resources.iter() {
            let m = mapping(&resource.buffer)?;
            if m.buffer() != &resource.buffer { return Err(AccelError::InvalidResource) }
            self.resolve(&m)?;
            let bytes = resource.buffer.info().bytes;
            let spec = TensorSpec::dense([bytes], StorageEncoding::U8)?;
            views.push(TensorView::new(m, 0, bytes, spec, resource.access)?);
        }
        Ok(SubmissionGuard::new(views, (graph.commands.clone(), graph.resources.clone())))
    }
}

/// A worker can bridge completion to another engine after resolving the
/// producer's fence. Cross-device hardware waits require adapter support.
pub trait FenceBackend {
    fn caps(&self) -> &BackendCapabilities;
    fn stream(&self) -> StreamId;
    fn fence_state(&mut self, fence: FenceHandle) -> AccelResult<FenceState>;
    fn release_fence(&mut self, fence: FenceHandle) -> AccelResult<()>;
}

/// Synchronous transfers finish using the borrowed host slice before return.
/// An adapter validates live generations, queues busy frees, retains kernels
/// through capture and pins all replay resources until the last replay retires.
/// No adapter may consume part of a rejected batch.
pub trait ComputeBackend: FenceBackend {
    fn alloc(&mut self, bytes: usize, domain: MemDomain) -> AccelResult<BufferHandle>;
    fn free(&mut self, buffer: BufferHandle) -> AccelResult<()>;
    fn buffer_len(&self, buffer: &BufferHandle) -> AccelResult<usize>;
    fn alloc_host_pinned(&mut self, _bytes: usize) -> AccelResult<Box<dyn AsMut<[u8]>>> {
        Err(AccelError::Unsupported(UnsupportedReason::PinnedMemory))
    }

    fn upload(&mut self, dst: &BufferHandle, offset: usize, src: &[u8]) -> AccelResult<()>;
    fn download(&mut self, src: &BufferHandle, offset: usize, dst: &mut [u8]) -> AccelResult<()>;
    fn h2d(&mut self, dst: &BufferHandle, offset: usize, src: &[u8]) -> AccelResult<()> {
        self.stream().check(dst.stream())?;
        dst.check_range(offset, src.len())?;
        self.upload(dst, offset, src)
    }
    fn d2h(&mut self, src: &BufferHandle, offset: usize, dst: &mut [u8]) -> AccelResult<()> {
        self.stream().check(src.stream())?;
        src.check_range(offset, dst.len())?;
        self.download(src, offset, dst)
    }

    fn compile_splash_ir(&mut self, spec: SplashKernelSpec<'_>) -> AccelResult<KernelHandle>;
    /// Validate through the stream's resource pool. During capture, append
    /// without executing. Otherwise enqueue in stream order.
    fn record(&mut self, command: ComputeCommand) -> AccelResult<()>;
    fn launch_kernel(&mut self, kernel: KernelHandle, launch: Launch,
        args: Arc<[(Arc<str>, KernelArg)]>) -> AccelResult<()> {
        self.record(ComputeCommand::Dispatch { kernel, launch, args })
    }
    fn d2d(&mut self, dst: &BufferHandle, dst_offset: usize, src: &BufferHandle,
        src_offset: usize, bytes: usize) -> AccelResult<()> {
        self.record(ComputeCommand::Copy {
            dst: dst.clone(), dst_offset, src: src.clone(), src_offset, bytes,
        })
    }
    fn memset(&mut self, dst: &BufferHandle, offset: usize, value: u8, bytes: usize) -> AccelResult<()> {
        self.record(ComputeCommand::Memset { dst: dst.clone(), offset, value, bytes })
    }
    fn memset_zero(&mut self, dst: &BufferHandle, offset: usize, bytes: usize) -> AccelResult<()> {
        self.memset(dst, offset, 0, bytes)
    }
    fn sync(&mut self) -> AccelResult<()>;
    fn submit_batch(&mut self, class: WorkloadClass, cancel: CancelToken) -> SubmitOutcome<FenceHandle>;
    fn begin_graph_capture(&mut self) -> AccelResult<()>;
    fn end_graph_capture(&mut self) -> AccelResult<CapturedGraphHandle>;
    fn launch_graph(&mut self, graph: &CapturedGraphHandle, class: WorkloadClass,
        cancel: CancelToken) -> SubmitOutcome<FenceHandle>;
    fn destroy_graph(&mut self, graph: CapturedGraphHandle) -> AccelResult<()>;
}
