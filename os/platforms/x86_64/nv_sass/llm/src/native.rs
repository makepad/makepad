//! An ordered compute stream on the driver's kernel channel.
use crate::kernel_layout;
use makepad_ai_llm::gpu_exec::{DeviceCaps, GpuResult, GpuStream, KernelArg, Launch, SplashKernel};
use makepad_ai_llm::gpu_exec::{makepados_nv::MakepadOsNvBridge, sass_cubin::KernelLayout};
use makepad_os_core::gpu_types::GpuCmdEncoder;
use makepad_os_nv::cmd::{NvCmd, NvCmdBuffer, NvGraph};
use makepad_os_nv::mmu::GpuPageSize;
use makepad_os_nv::{DomainChannelId, GpuPtr, NvDevice, NvError, NvTransport, PipelineId, VirtualVramAlloc};
use makepad_os_nv_sass::CompiledSass;
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::{Rc, Weak};

type Device<'d, 't, T> = Rc<Context<'d, 't, T>>;

fn error(e: NvError) -> String { e.to_string() }

const BYTE_THREADS: u32 = 128;

fn byte_kernel(entry: &'static str) -> SplashKernel<'static> {
    SplashKernel { file: "graph_bytes.splash", source: include_str!("graph_bytes.splash"), entry,
        constants: &[("workgroup_size", BYTE_THREADS)] }
}

// Each lane touches exactly one byte, including at either unaligned edge.
// Rebase the pointers between grids so the shader's u32 index cannot wrap.
fn byte_grids(bytes: usize) -> impl Iterator<Item = (usize, u32, Launch)> {
    (0..bytes).step_by(u32::MAX as usize).map(move |offset| {
        let n = (bytes - offset).min(u32::MAX as usize) as u32;
        (offset, n, Launch { grid: [n.div_ceil(BYTE_THREADS), 1, 1], block: [BYTE_THREADS, 1, 1], shared_mem: 0 })
    })
}

fn dispatch_bytes<S: GpuStream>(stream: &mut S, kernel: &S::Kernel, dst: &S::Buffer, dst_offset: usize,
    src: Option<(&S::Buffer, usize)>, bytes: usize) -> GpuResult<()> {
    for (offset, n, launch) in byte_grids(bytes) {
        let to = ("dst", KernelArg::Buffer(dst, dst_offset + offset));
        let len = ("n", KernelArg::U32(n));
        if let Some((src, start)) = src {
            stream.launch_kernel(kernel, launch, &[to, len, ("src", KernelArg::Buffer(src, start + offset))])?;
        } else {
            stream.launch_kernel(kernel, launch, &[to, len])?;
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum Fence {
    Primary(u64),
    Domain(DomainChannelId, u64),
}

impl Fence {
    fn wait<T: NvTransport>(self, dev: &mut NvDevice<'_, T>) -> GpuResult<()> {
        let timeout = dev.config().rpc_timeout_ms;
        match self {
            Self::Primary(f) if dev.completed_fence() < f => dev.wait_fence(f, timeout).map_err(error),
            Self::Domain(id, f) if dev.domain_completed_fence(id).map_err(error)? < f =>
                dev.wait_domain_fence(id, f, timeout).map_err(error),
            _ => Ok(()),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum VramPool { Heap, Frames }

fn allocate_in_pool<R>(bytes: u64, mut allocate: impl FnMut(VramPool) -> Result<R, NvError>) -> Result<R, NvError> {
    let (preferred, alternate) = if bytes < GpuPageSize::Page2M.bytes() {
        (VramPool::Heap, VramPool::Frames)
    } else {
        (VramPool::Frames, VramPool::Heap)
    };
    match allocate(preferred) {
        Err(NvError::VramOutOfMemory) => allocate(alternate),
        result => result,
    }
}

enum Backing {
    Heap,
    Frames(VirtualVramAlloc),
    Program(PipelineId),
}

// No device references here: a failed retirement can move to the context's
// retry queue without retaining the context through an ownership cycle.
struct Retired {
    ptr: GpuPtr,
    backing: Backing,
    mapped: u64,
    fence: Fence,
}

struct Context<'d, 't, T: NvTransport> {
    dev: RefCell<&'d mut NvDevice<'t, T>>,
    domain: Cell<Option<DomainChannelId>>,
    retired: RefCell<Vec<Retired>>,
}

impl<T: NvTransport> Context<'_, '_, T> {
    fn domain(&self) -> GpuResult<DomainChannelId> {
        if let Some(id) = self.domain.get() { return Ok(id) }
        let id = self.dev.borrow_mut().create_domain_channel().map_err(error)?;
        self.domain.set(Some(id));
        Ok(id)
    }

    fn release(&self, r: &mut Retired) -> GpuResult<()> {
        let mut dev = self.dev.borrow_mut();
        r.fence.wait(&mut dev)?;
        if r.mapped != 0 {
            // free_graph retains its own resident descriptors after a timeout.
            // Retire those graphs before dropping their external addresses.
            dev.reclaim_graphs().map_err(error)?;
            let id = self.domain.get().ok_or("native resource lost its domain")?;
            dev.unmap_domain_vram(id, r.ptr, r.mapped).map_err(error)?;
            r.mapped = 0;
        }
        match &r.backing {
            Backing::Heap => dev.free_vram(r.ptr),
            Backing::Frames(alloc) => dev.free_vram_virtual(alloc.clone()),
            Backing::Program(id) => dev.unregister_kernel(*id),
        }.map_err(error)
    }

    fn reclaim(&self) -> GpuResult<()> {
        self.dev.borrow_mut().reclaim_graphs().map_err(error)?;
        let mut retired = self.retired.borrow_mut();
        while let Some(record) = retired.last_mut() {
            self.release(record)?;
            retired.pop();
        }
        Ok(())
    }
}

impl<T: NvTransport> Drop for Context<'_, '_, T> {
    fn drop(&mut self) {
        if let Err(why) = self.reclaim() {
            eprintln!("native resource retirement failed: {why}");
            return;
        }
        if let Some(id) = self.domain.get() {
            if let Err(why) = self.dev.get_mut().destroy_domain_channel(id) {
                eprintln!("native graph channel release failed: {why}");
            }
        }
    }
}

struct Resource<'d, 't, T: NvTransport> {
    device: Device<'d, 't, T>,
    ptr: GpuPtr,
    backing: Option<Backing>,
    span: u64,
    mapped: Cell<bool>,
    last_use: Cell<Fence>,
}

impl<T: NvTransport> Resource<'_, '_, T> {
    fn map(&self, id: DomainChannelId, writable: bool) -> GpuResult<()> {
        if !self.mapped.get() {
            self.device.dev.borrow_mut().map_domain_vram(id, self.ptr, self.span, writable).map_err(error)?;
            self.mapped.set(true);
        }
        Ok(())
    }

    fn release(&mut self) -> GpuResult<()> {
        let Some(backing) = self.backing.take() else { return Ok(()) };
        let mut record = Retired { ptr: self.ptr, backing, fence: self.last_use.get(),
            mapped: if self.mapped.get() { self.span } else { 0 } };
        if let Err(why) = self.device.release(&mut record) {
            self.device.retired.borrow_mut().push(record);
            return Err(why);
        }
        Ok(())
    }
}

impl<T: NvTransport> Drop for Resource<'_, '_, T> {
    fn drop(&mut self) {
        if let Err(why) = self.release() { eprintln!("native resource release deferred: {why}"); }
    }
}

pub struct NativeBuffer<'d, 't, T: NvTransport> {
    memory: Resource<'d, 't, T>,
    bytes: usize,
}

pub struct NativeKernel<'d, 't, T: NvTransport> {
    memory: Resource<'d, 't, T>,
    id: PipelineId,
    layout: KernelLayout,
}

struct Capture<'d, 't, T: NvTransport> {
    commands: NvCmdBuffer,
    buffers: BTreeMap<u64, Rc<NativeBuffer<'d, 't, T>>>,
    kernels: BTreeMap<u32, Rc<NativeKernel<'d, 't, T>>>,
}

impl<T: NvTransport> Capture<'_, '_, T> {
    fn barrier(&mut self) {
        if !matches!(self.commands.cmds().last(), Some(NvCmd::BarrierAll)) {
            self.commands.barrier_all();
        }
    }

    fn ordered(&mut self) -> &mut NvCmdBuffer {
        if !self.commands.is_empty() { self.barrier(); }
        &mut self.commands
    }
}

pub struct NativeGraph<'d, 't, T: NvTransport> {
    device: Device<'d, 't, T>,
    domain: DomainChannelId,
    graph: Option<NvGraph>,
    _buffers: BTreeMap<u64, Rc<NativeBuffer<'d, 't, T>>>,
    _kernels: BTreeMap<u32, Rc<NativeKernel<'d, 't, T>>>,
}

impl<T: NvTransport> NativeGraph<'_, '_, T> {
    fn release(&mut self) -> GpuResult<()> {
        if let Some(graph) = self.graph.take() { self.device.dev.borrow_mut().free_graph(graph).map_err(error)?; }
        Ok(())
    }
}

impl<T: NvTransport> Drop for NativeGraph<'_, '_, T> {
    fn drop(&mut self) {
        if let Err(why) = self.release() { eprintln!("native graph release deferred: {why}"); }
    }
}

pub struct NvStream<'d, 't, T: NvTransport> {
    device: Device<'d, 't, T>,
    caps: DeviceCaps,
    capture: Option<Capture<'d, 't, T>>,
    // Captures and live graphs own the programs and share them on this device.
    copy_bytes: Weak<NativeKernel<'d, 't, T>>,
    zero_bytes: Weak<NativeKernel<'d, 't, T>>,
    last_fence: Fence,
    // GB202's kernel channel submits CE and GR to distinct hardware queues.
    last_compute: bool,
}

impl<'d, 't, T: NvTransport> NvStream<'d, 't, T> {
    pub fn new(device: &'d mut NvDevice<'t, T>) -> Self {
        let info = device.info();
        let caps = DeviceCaps {
            name: format!("NVIDIA {:?}", info.arch),
            sm_major: info.cc_major, sm_minor: info.cc_minor, total_vram: info.vram_bytes,
            supports_graphs: (info.cc_major, info.cc_minor) == (12, 0),
            supports_fp8: (info.cc_major, info.cc_minor) >= (8, 9),
            supports_bf16_hmma: info.cc_major >= 8, prefers_splash_gemm: true,
        };
        let last_fence = Fence::Primary(device.last_fence());
        let device = Rc::new(Context { dev: RefCell::new(device), domain: Cell::new(None), retired: RefCell::new(Vec::new()) });
        Self { device, caps, capture: None, copy_bytes: Weak::new(), zero_bytes: Weak::new(), last_fence, last_compute: true }
    }

    fn outside_capture(&self, op: &str) -> GpuResult<()> {
        if self.capture.is_some() { return Err(format!("{op} requires a stream outside capture")); }
        Ok(())
    }

    fn range(&self, b: &NativeBuffer<'d, 't, T>, offset: usize, bytes: usize) -> GpuResult<GpuPtr> {
        if !Rc::ptr_eq(&self.device, &b.memory.device) { return Err("buffer belongs to another native stream".into()) }
        if offset > b.bytes || bytes > b.bytes - offset { return Err("native buffer range out of bounds".into()) }
        b.memory.ptr.0.checked_add(offset as u64).map(GpuPtr).ok_or_else(|| "native address overflow".into())
    }

    fn buffer(&self, bytes: usize) -> GpuResult<Rc<NativeBuffer<'d, 't, T>>> {
        self.device.reclaim()?;
        let mut dev = self.device.dev.borrow_mut();
        let size = bytes as u64;
        let (ptr, backing, span) = if size == 0 {
            (GpuPtr(0), None, 0)
        } else {
            allocate_in_pool(size, |pool| match pool {
                VramPool::Frames => {
                    let alloc = dev.alloc_vram_virtual(size)?;
                    let span = alloc.mapped_bytes();
                    Ok((alloc.gpu_ptr(), Some(Backing::Frames(alloc)), span))
                }
                VramPool::Heap => {
                    let page = GpuPageSize::Page4K.bytes();
                    let span = size.checked_next_multiple_of(page).ok_or(NvError::VramOutOfMemory)?;
                    Ok((dev.alloc_vram(span, page)?, Some(Backing::Heap), span))
                }
            }).map_err(error)?
        };
        let memory = Resource { device: self.device.clone(), ptr, backing, span,
            mapped: Cell::new(false), last_use: Cell::new(Fence::Primary(0)) };
        Ok(Rc::new(NativeBuffer { memory, bytes }))
    }

    fn upload_kernel(device: &Device<'d, 't, T>, image: CompiledSass) -> GpuResult<Rc<NativeKernel<'d, 't, T>>> {
        let layout = kernel_layout(&image)?;
        let mut dev = device.dev.borrow_mut();
        let kernel = dev.upload_sass(&image).map_err(error)?;
        let ptr = kernel.program_va;
        let span = (kernel.code_len as u64).next_multiple_of(GpuPageSize::Page4K.bytes());
        let id = dev.register_kernel(kernel);
        let memory = Resource { device: device.clone(), ptr, span, backing: Some(Backing::Program(id)),
            mapped: Cell::new(false), last_use: Cell::new(Fence::Primary(0)) };
        Ok(Rc::new(NativeKernel { memory, id, layout }))
    }

    fn capture_bytes(&mut self, dst: &Rc<NativeBuffer<'d, 't, T>>, dst_offset: usize,
        src: Option<(&Rc<NativeBuffer<'d, 't, T>>, usize)>, bytes: usize) -> GpuResult<()> {
        let (slot, entry) = if src.is_some() {
            (&mut self.copy_bytes, "copy_bytes")
        } else {
            (&mut self.zero_bytes, "zero_bytes")
        };
        let kernel = if let Some(kernel) = slot.upgrade() {
            kernel
        } else {
            let kernel = Self::upload_kernel(&self.device, crate::compile_sass(byte_kernel(entry))?)?;
            *slot = Rc::downgrade(&kernel);
            kernel
        };
        // Keep both boundaries even for a graph starting or ending with a copy.
        // launch_kernel records the dispatch and retains all reflected arguments.
        self.capture.as_mut().unwrap().barrier();
        dispatch_bytes(self, &kernel, dst, dst_offset, src, bytes)?;
        self.capture.as_mut().unwrap().barrier();
        Ok(())
    }

    fn before_copy(&mut self) -> GpuResult<()> {
        if self.last_compute { self.sync()?; }
        self.last_compute = false;
        Ok(())
    }
}

impl<'d, 't, T: NvTransport> GpuStream for NvStream<'d, 't, T> {
    type Buffer = Rc<NativeBuffer<'d, 't, T>>;
    type Kernel = Rc<NativeKernel<'d, 't, T>>;
    type Graph = NativeGraph<'d, 't, T>;

    fn caps(&self) -> &DeviceCaps { &self.caps }
    fn buffer_len(&self, buffer: &Self::Buffer) -> GpuResult<usize> {
        self.range(buffer, 0, 0)?;
        Ok(buffer.bytes)
    }

    fn alloc(&mut self, bytes: usize) -> GpuResult<Self::Buffer> {
        self.outside_capture("allocation")?;
        self.buffer(bytes)
    }

    fn free(&mut self, buffer: Self::Buffer) -> GpuResult<()> {
        self.range(&buffer, 0, 0)?;
        if let Ok(mut allocation) = Rc::try_unwrap(buffer) { allocation.memory.release()?; }
        Ok(())
    }

    fn h2d(&mut self, dst: &Self::Buffer, offset: usize, src: &[u8]) -> GpuResult<()> {
        self.outside_capture("host upload")?;
        let ptr = self.range(dst, offset, src.len())?;
        if !src.is_empty() {
            self.before_copy()?;
            self.device.dev.borrow_mut().dma_h2d(ptr, src).map_err(error)?;
        }
        Ok(())
    }

    fn d2h(&mut self, src: &Self::Buffer, offset: usize, dst: &mut [u8]) -> GpuResult<()> {
        self.outside_capture("host readback")?;
        let ptr = self.range(src, offset, dst.len())?;
        if !dst.is_empty() {
            self.before_copy()?;
            self.device.dev.borrow_mut().dma_d2h(dst, ptr).map_err(error)?;
        }
        Ok(())
    }

    fn d2d(&mut self, dst: &Self::Buffer, dst_offset: usize, src: &Self::Buffer,
        src_offset: usize, bytes: usize) -> GpuResult<()> {
        let to = self.range(dst, dst_offset, bytes)?;
        let from = self.range(src, src_offset, bytes)?;
        // Both CE and parallel shader copies require disjoint ranges. Identical
        // ranges are no-ops, partial overlaps fail before recording any command.
        if bytes == 0 || from == to { return Ok(()) }
        if Rc::ptr_eq(src, dst) && src_offset.abs_diff(dst_offset) < bytes {
            return Err("native device copy ranges overlap".into());
        }
        if self.capture.is_some() {
            return self.capture_bytes(dst, dst_offset, Some((src, src_offset)), bytes);
        }
        self.before_copy()?;
        self.last_fence = Fence::Primary(self.device.dev.borrow_mut().dma_d2d(to, from, bytes as u64).map_err(error)?);
        src.memory.last_use.set(self.last_fence);
        dst.memory.last_use.set(self.last_fence);
        Ok(())
    }

    fn memset_zero(&mut self, dst: &Self::Buffer, offset: usize, bytes: usize) -> GpuResult<()> {
        let ptr = self.range(dst, offset, bytes)?;
        if bytes == 0 { return Ok(()) }
        if self.capture.is_some() {
            return self.capture_bytes(dst, offset, None, bytes);
        }
        let prefix = bytes.min(((4 - ptr.0 % 4) % 4) as usize);
        if prefix != 0 { self.h2d(dst, offset, &[0; 4][..prefix])?; }
        let mut pos = prefix;
        while bytes - pos >= 4 {
            let words = ((bytes - pos) / 4).min(makepad_os_nv::ce::CE_MAX_LINE as usize / 4) as u32;
            let at = GpuPtr(ptr.0 + pos as u64);
            self.before_copy()?;
            self.last_fence = Fence::Primary(self.device.dev.borrow_mut().memset32(at, 0, words).map_err(error)?);
            dst.memory.last_use.set(self.last_fence);
            pos += words as usize * 4;
        }
        if bytes != pos { self.h2d(dst, offset + pos, &[0; 4][..bytes - pos])?; }
        Ok(())
    }

    fn launch_kernel(&mut self, kernel: &Self::Kernel, launch: Launch,
        args: &[(&str, KernelArg<'_, Self::Buffer>)]) -> GpuResult<()> {
        if !Rc::ptr_eq(&self.device, &kernel.memory.device) { return Err("kernel belongs to another native stream".into()) }
        let params = kernel.layout.pack(launch, args, |b, off| self.range(b, off, 1).map(|p| p.0))?;
        if let Some(cap) = &mut self.capture {
            cap.ordered().dispatch_params(kernel.id, launch.grid, &params);
            cap.kernels.entry(kernel.id.0).or_insert_with(|| kernel.clone());
            for (_, arg) in args {
                if let KernelArg::Buffer(b, _) = arg { cap.buffers.entry(b.memory.ptr.0).or_insert_with(|| Rc::clone(b)); }
            }
        } else {
            if !self.last_compute || matches!(self.last_fence, Fence::Domain(..)) { self.sync()?; }
            let mut dev = self.device.dev.borrow_mut();
            let native = dev.get_kernel(kernel.id).ok_or("native kernel is missing")?.clone();
            self.last_fence = Fence::Primary(dev.launch_kernel(&native, launch.grid, &params).map_err(error)?);
            self.last_compute = true;
            kernel.memory.last_use.set(self.last_fence);
            for (_, arg) in args {
                if let KernelArg::Buffer(b, _) = arg { b.memory.last_use.set(self.last_fence); }
            }
        }
        Ok(())
    }

    fn sync(&mut self) -> GpuResult<()> {
        self.outside_capture("synchronization")?;
        self.last_fence.wait(&mut self.device.dev.borrow_mut())?;
        self.device.reclaim()
    }

    fn begin_graph_capture(&mut self) -> GpuResult<()> {
        self.outside_capture("begin capture")?;
        if !self.caps.supports_graphs { return Err("the native device has no executable graph support".into()) }
        self.device.reclaim()?;
        self.capture = Some(Capture { commands: NvCmdBuffer::new(), buffers: BTreeMap::new(), kernels: BTreeMap::new() });
        Ok(())
    }

    fn end_graph_capture(&mut self) -> GpuResult<Self::Graph> {
        let cap = self.capture.take().ok_or("native stream is outside capture")?;
        let domain = self.device.domain()?;
        for b in cap.buffers.values() { b.memory.map(domain, true)?; }
        for k in cap.kernels.values() { k.memory.map(domain, false)?; }
        let graph = if cap.commands.is_empty() { None } else {
            Some(self.device.dev.borrow_mut().create_domain_graph(domain, &cap.commands).map_err(error)?)
        };
        Ok(NativeGraph { device: self.device.clone(), domain, graph,
            _buffers: cap.buffers, _kernels: cap.kernels })
    }

    fn launch_graph(&mut self, graph: &Self::Graph) -> GpuResult<()> {
        self.outside_capture("graph replay")?;
        if !Rc::ptr_eq(&self.device, &graph.device) { return Err("graph belongs to another native stream".into()) }
        let Some(native) = graph.graph.as_ref() else { return Ok(()) }; // Only zero-length operations.
        let mut dev = self.device.dev.borrow_mut();
        if matches!(self.last_fence, Fence::Primary(_)) { self.last_fence.wait(&mut dev)?; }
        let f = dev.launch_domain_graph(graph.domain, native).map_err(error)?;
        self.last_fence = Fence::Domain(graph.domain, f);
        self.last_compute = true;
        Ok(())
    }

    fn destroy_graph(&mut self, mut graph: Self::Graph) -> GpuResult<()> {
        self.outside_capture("graph destruction")?;
        if !Rc::ptr_eq(&self.device, &graph.device) { return Err("graph belongs to another native stream".into()) }
        graph.release()
    }
}

impl<'d, 't, T: NvTransport> MakepadOsNvBridge for NvStream<'d, 't, T> {
    type NativeImage = CompiledSass;

    fn load_sass(&mut self, image: CompiledSass) -> GpuResult<Self::Kernel> {
        self.outside_capture("kernel loading")?;
        Self::upload_kernel(&self.device, image)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_ai_llm::gpu_exec::gemm::{GemmInput, GemmKernels, GemmShape};
    use makepad_os_nv::{NvConfig, SimNvTransport};

    const INC: SplashKernel<'static> = SplashKernel {
        file: "inc.splash", source: "{ inc: { src: shader.buffer(u32) dst: shader.buffer_rw(u32) main: fn(){ self.dst[0] = self.src[0] + 1u } } }",
        entry: "inc", constants: &[],
    };

    fn bytes(values: &[f32]) -> Vec<u8> {
        values.iter().flat_map(|v| v.to_le_bytes()).collect()
    }

    #[test]
    fn native_allocation_uses_the_other_pool_only_on_exhaustion() {
        for (size, alternate) in [(7, VramPool::Frames), (GpuPageSize::Page2M.bytes(), VramPool::Heap)] {
            let mut attempts = 0;
            let chosen = allocate_in_pool(size, |pool| {
                attempts += 1;
                if pool == alternate { Ok(pool) } else { Err(NvError::VramOutOfMemory) }
            }).unwrap();
            assert!(chosen == alternate);
            assert_eq!(attempts, 2);
            let mut attempts = 0;
            let err = allocate_in_pool(size, |_| -> Result<(), _> {
                attempts += 1;
                Err(NvError::Mmu("mapping failure"))
            });
            assert_eq!(err, Err(NvError::Mmu("mapping failure")));
            assert_eq!(attempts, 1);
        }
    }

    #[test]
    fn native_compute_graph_maps_virtual_weights_and_shares_its_domain() {
        let tx = SimNvTransport::default();
        let mut dev = NvDevice::probe_and_boot_with(&tx, None, NvConfig::mock()).unwrap();
        let initial = dev.free_vram_bytes();
        {
            let frame = GpuPageSize::Page2M.bytes() as usize;
            let mut s = NvStream::new(&mut dev);
            let w = s.alloc(frame + 4).unwrap();
            let tmp = s.alloc(4).unwrap();
            let out = s.alloc(4).unwrap();
            assert!(matches!(w.memory.backing.as_ref(), Some(Backing::Frames(_))));
            let image = crate::compile_sass(INC).unwrap();
            let k = s.load_sass(image).unwrap();
            let launch = Launch { grid: [1; 3], block: [1; 3], shared_mem: 0 };
            let args = [("src", KernelArg::Buffer(&w, frame)), ("dst", KernelArg::Buffer(&tmp, 0))];
            let mut record = || {
                s.begin_graph_capture().unwrap();
                s.launch_kernel(&k, launch, &args).unwrap();
                s.d2d(&out, 0, &tmp, 0, 4).unwrap();
                s.memset_zero(&tmp, 0, 4).unwrap();
                s.end_graph_capture().unwrap()
            };
            let g1 = record();
            let g2 = record();
            assert_eq!(g1.domain, g2.domain);
            s.free(tmp).unwrap();
            {
                let dev = s.device.dev.borrow();
                assert_eq!(dev.domain_channel_count(), 1);
                assert_eq!(dev.pipeline_count(), 3);
                for id in g1._kernels.keys() { assert_eq!(dev.pipeline_graph_refs(PipelineId(*id)), Some(2)); }
                assert!(matches!(dev.domain_va_walk(g1.domain, w.memory.ptr.0 + frame as u64),
                    Some((_, _, GpuPageSize::Page2M, true))));
                assert!(matches!(dev.domain_va_walk(g1.domain, k.memory.ptr.0),
                    Some((_, _, GpuPageSize::Page4K, false))));
            }
            s.h2d(&w, frame, &17u32.to_le_bytes()).unwrap();
            s.launch_graph(&g1).unwrap();
            s.destroy_graph(g1).unwrap();
            let mut result = [0; 4];
            s.d2h(&out, 0, &mut result).unwrap();
            assert_eq!(u32::from_le_bytes(result), 18);
            s.h2d(&w, frame, &23u32.to_le_bytes()).unwrap();
            s.launch_graph(&g2).unwrap();
            s.free(w).unwrap();
            drop(k);
            s.d2h(&out, 0, &mut result).unwrap();
            assert_eq!(u32::from_le_bytes(result), 24);
            s.destroy_graph(g2).unwrap();
            assert_eq!(s.device.dev.borrow().pipeline_count(), 0);
            s.free(out).unwrap();
        }
        assert_eq!(dev.domain_channel_count(), 0);
        assert_eq!(dev.pipeline_count(), 0);
        assert_eq!(dev.free_vram_bytes(), initial);
    }

    #[test]
    fn native_capture_orders_exact_byte_ranges_and_skips_noops() {
        let tx = SimNvTransport::default();
        let mut dev = NvDevice::probe_and_boot_with(&tx, None, NvConfig::mock()).unwrap();
        let initial = dev.free_vram_bytes();
        {
            let mut s = NvStream::new(&mut dev);
            let src = s.alloc(514).unwrap();
            let dst = s.alloc(520).unwrap();
            s.h2d(&src, 0, &[9; 514]).unwrap();
            s.d2d(&dst, 0, &src, 0, 514).unwrap();
            s.memset_zero(&dst, 1, 512).unwrap();
            let mut eager = [0; 514];
            s.d2h(&dst, 0, &mut eager).unwrap();
            assert_eq!((eager[0], eager[513]), (9, 9));
            assert_eq!(eager[1..513], [0; 512]);
            assert_eq!(s.device.dev.borrow().pipeline_count(), 0);

            s.begin_graph_capture().unwrap();
            s.d2d(&dst, 520, &src, 514, 0).unwrap();
            s.memset_zero(&dst, 520, 0).unwrap();
            s.d2d(&dst, 2, &dst, 2, 8).unwrap();
            let noop = s.end_graph_capture().unwrap();
            assert!(noop.graph.is_none() && noop._kernels.is_empty() && noop._buffers.is_empty());
            s.launch_graph(&noop).unwrap();
            s.destroy_graph(noop).unwrap();

            s.begin_graph_capture().unwrap();
            for (to, from) in [(7, 0), (0, 7)] {
                assert!(s.d2d(&dst, to, &dst, from, 8).unwrap_err().contains("overlap"));
            }
            assert!(s.d2d(&dst, 0, &src, 2, 513).is_err());
            assert!(s.memset_zero(&dst, 520, 1).is_err());
            assert!(s.capture.as_ref().unwrap().commands.is_empty());
            s.d2d(&dst, 3, &src, 1, 513).unwrap();
            s.memset_zero(&dst, 127, 259).unwrap();
            s.d2d(&dst, 516, &dst, 513, 3).unwrap();
            s.memset_zero(&dst, 519, 1).unwrap();
            let commands = s.capture.as_ref().unwrap().commands.cmds();
            assert_eq!(commands.len(), 9);
            for (i, cmd) in commands.iter().enumerate() {
                if i % 2 == 0 { assert_eq!(cmd, &NvCmd::BarrierAll); }
                else { assert!(matches!(cmd, NvCmd::Dispatch { .. })); }
            }
            let graph = s.end_graph_capture().unwrap();
            let native = graph.graph.as_ref().unwrap();
            assert_eq!((native.dispatch_count(), native.copy_count()), (4, 0));
            for seed in [11u8, 217] {
                let input: Vec<_> = (0..514).map(|i| seed.wrapping_add(i as u8)).collect();
                let mut expected = [0x55; 520];
                s.h2d(&src, 0, &input).unwrap();
                s.h2d(&dst, 0, &expected).unwrap();
                s.launch_graph(&graph).unwrap();
                expected[3..516].copy_from_slice(&input[1..]);
                expected[127..386].fill(0);
                expected.copy_within(513..516, 516);
                expected[519] = 0;
                let mut result = [0; 520];
                s.d2h(&dst, 0, &mut result).unwrap();
                assert_eq!(result, expected);
            }
            s.free(src).unwrap();
            s.free(dst).unwrap();
            s.launch_graph(&graph).unwrap();
            s.destroy_graph(graph).unwrap();
            assert_eq!(s.device.dev.borrow().pipeline_count(), 0);
        }
        assert_eq!(dev.domain_channel_count(), 0);
        assert_eq!(dev.free_vram_bytes(), initial);
    }

    #[test]
    #[cfg(target_pointer_width = "64")]
    fn graph_grids_rebase_full_u32_lengths() {
        let limit = u32::MAX as usize;
        let mut grids = byte_grids(limit + 3);
        let (offset, n, launch) = grids.next().unwrap();
        assert_eq!((offset, n), (0, u32::MAX));
        assert_eq!(u64::from(launch.grid[0]) * u64::from(launch.block[0]), 1 << 32);
        let (offset, n, launch) = grids.next().unwrap();
        assert_eq!((offset, n, launch.grid), (limit, 3, [1; 3]));
        assert!(grids.next().is_none());
    }

    #[test]
    fn graph_cubin_params_cover_the_padded_launch_block() {
        use makepad_os_nv_sass::cubin::{eiattr, parse_nv_info, ElfView};
        for (entry, bytes) in [("copy_bytes", 24), ("zero_bytes", 16)] {
            let image = crate::compile_cubin(byte_kernel(entry)).unwrap();
            let elf = ElfView::parse(&image.elf).unwrap();
            let section = elf.section(&format!(".nv.info.{}", image.symbol)).unwrap();
            let attrs = parse_nv_info(elf.data(section)).unwrap();
            let mut covered = 0;
            for record in attrs.iter().filter(|a| a.attr == eiattr::KPARAM_INFO) {
                let offset = u16::from_le_bytes(record.payload[6..8].try_into().unwrap());
                assert_eq!(u32::from(offset), covered);
                covered += u32::from_le_bytes(record.payload[8..12].try_into().unwrap()) >> 18;
            }
            assert_eq!(image.layout.param_bytes, bytes);
            assert_eq!(covered, bytes);
        }
    }

    #[cfg(all(makepad_nv_llm_cuda, target_os = "linux"))]
    #[test]
    fn blackwell_live_graph_bytes() {
        use makepad_ai_llm::gpu_exec::SplashGpuDevice;
        if std::env::var_os("NV_SASS_REQUIRE_DEVICE").is_none() { return }
        // Use the host driver only as an oracle for the same SM120 programs.
        let mut s = crate::open_cubin(0).unwrap();
        let copy = s.compile_splash_ir(byte_kernel("copy_bytes")).unwrap();
        let zero = s.compile_splash_ir(byte_kernel("zero_bytes")).unwrap();
        let inc = s.compile_splash_ir(INC).unwrap();
        let src = s.alloc(517).unwrap();
        let dst = s.alloc(521).unwrap();
        let tmp = s.alloc(4).unwrap();
        s.begin_graph_capture().unwrap();
        dispatch_bytes(&mut s, &copy, &dst, 3, Some((&src, 2)), 515).unwrap();
        dispatch_bytes(&mut s, &zero, &dst, 5, None, 129).unwrap();
        dispatch_bytes(&mut s, &copy, &dst, 136, Some((&src, 0)), 128).unwrap();
        dispatch_bytes(&mut s, &zero, &dst, 517, None, 1).unwrap();
        let launch = Launch { grid: [1; 3], block: [1; 3], shared_mem: 0 };
        s.launch_kernel(&inc, launch, &[("src", KernelArg::Buffer(&dst, 136)), ("dst", KernelArg::Buffer(&tmp, 0))]).unwrap();
        dispatch_bytes(&mut s, &copy, &dst, 264, Some((&tmp, 0)), 4).unwrap();
        let graph = s.end_graph_capture().unwrap();
        drop((copy, zero, inc));
        for seed in [13u8, 79] {
            let input: Vec<_> = (0..517).map(|i| seed.wrapping_sub(i as u8)).collect();
            let mut expected = [0xa5; 521];
            s.h2d(&src, 0, &input).unwrap();
            s.h2d(&dst, 0, &expected).unwrap();
            s.launch_graph(&graph).unwrap();
            expected[3..518].copy_from_slice(&input[2..]);
            expected[5..134].fill(0);
            expected[136..264].copy_from_slice(&input[..128]);
            expected[517] = 0;
            let sum = u32::from_le_bytes(input[..4].try_into().unwrap()).wrapping_add(1);
            expected[264..268].copy_from_slice(&sum.to_le_bytes());
            let mut result = [0; 521];
            s.d2h(&dst, 0, &mut result).unwrap();
            assert_eq!(result, expected);
        }
        s.destroy_graph(graph).unwrap();
    }

    #[test]
    fn native_sim_prefill_replays_with_live_inputs_and_frees_retained_resources() {
        let tx = SimNvTransport::default();
        let mut dev = NvDevice::probe_and_boot_with(&tx, None, NvConfig::mock()).unwrap();
        let initial = dev.vram_live_allocs();
        {
            let mut driver = crate::native_driver(&mut dev).unwrap();
            let kernels = GemmKernels::select(&mut driver, false, || panic!("native cuBLAS probe")).unwrap().unwrap();
            let w = driver.alloc(3 * 5 * 4).unwrap();
            let x = driver.alloc(2 * 5 * 4).unwrap();
            let tmp = driver.alloc(2 * 5 * 4).unwrap();
            let out = driver.alloc(2 * 5 * 4).unwrap();
            let shape = GemmShape::new(3, 2, 5, 5).unwrap();
            let weights = [1., 2., 3., 4., 5., -1., 2., -3., 4., -5., 0., 1., 0., 1., 0.];
            driver.h2d(&w, 0, &bytes(&weights)).unwrap();
            driver.h2d(&x, 0, &bytes(&[2.; 10])).unwrap();
            driver.h2d(&tmp, 0, &[0x55; 40]).unwrap();
            assert!(driver.d2d(&tmp, 4, &tmp, 2, 8).is_err());
            assert!(driver.memset_zero(&out, usize::MAX, 1).is_err());
            kernels.launch(&mut driver, GemmInput::F32, shape, &w, &x, &tmp, 4, false).unwrap();
            let mut first = [0; 4];
            driver.d2h(&tmp, 4, &mut first).unwrap();
            assert_eq!(f32::from_le_bytes(first), 30.0);

            driver.begin_graph_capture().unwrap();
            driver.memset_zero(&tmp, 1, 38).unwrap();
            kernels.launch(&mut driver, GemmInput::F32, shape, &w, &x, &tmp, 4, false).unwrap();
            driver.d2d(&out, 0, &tmp, 0, 40).unwrap();
            let graph = driver.end_graph_capture().unwrap();
            driver.free(tmp).unwrap();
            driver.free(w).unwrap();
            drop(kernels);

            for value in [3.0f32, -4.0] {
                driver.h2d(&x, 0, &bytes(&[value; 10])).unwrap();
                driver.launch_graph(&graph).unwrap();
                let mut actual = [0; 40];
                driver.d2h(&out, 0, &mut actual).unwrap();
                let mut expected = [0; 40];
                expected[0] = 0x55;
                expected[39] = 0x55;
                for token in 0..2 {
                    for row in 0..3 {
                        let dot = weights[row * 5..row * 5 + 5].iter().sum::<f32>() * value;
                        let pos = (token * 5 + 1 + row) * 4;
                        expected[pos..pos + 4].copy_from_slice(&dot.to_le_bytes());
                    }
                }
                assert_eq!(actual, expected);
            }
            driver.destroy_graph(graph).unwrap();
            driver.free(x).unwrap();
            driver.free(out).unwrap();
        }
        assert_eq!(dev.domain_channel_count(), 0);
        assert_eq!(dev.vram_live_allocs(), initial);
        assert_eq!(dev.pipeline_count(), 0);
    }
}
