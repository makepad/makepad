//! Splash PTX on a CUDA primary context and one ordered stream.

use super::sass_cubin::SlotType;
use super::{DeviceCaps, GpuResult, GpuStream, KernelArg, Launch, SplashGpuDevice, SplashKernel};
use makepad_ai_cuda::{self as cuda, ptx_driver::{self, PtxDevice, PtxModule}, ptx_library::Library};
use std::collections::HashMap;
use std::ffi::c_void;
use std::ptr::{self, NonNull};
use std::rc::Rc;
use std::sync::Arc;

struct Stream {
    device: Arc<PtxDevice>,
    handle: cuda::cudaStream_t,
}

impl Drop for Stream {
    fn drop(&mut self) {
        if self.device.make_current().is_ok() {
            let _ = cuda::destroy_stream(self.handle);
        }
    }
}

struct Allocation {
    stream: Rc<Stream>,
    address: u64,
    bytes: usize,
}

impl Drop for Allocation {
    fn drop(&mut self) {
        if self.address != 0 {
            let _ = self.stream.device.free(self.address);
        }
    }
}

pub struct CudaBuffer(Rc<Allocation>);

enum Module {
    Ptx { module: Arc<PtxModule>, types: Vec<SlotType> },
    #[cfg(target_os = "linux")]
    Cubin(super::cuda_cubin::CubinModule),
}

pub struct CudaKernel {
    stream: Rc<Stream>,
    module: Rc<Module>,
}

#[derive(Default)]
struct Resources {
    buffers: HashMap<*const Allocation, Rc<Allocation>>,
    modules: HashMap<*const Module, Rc<Module>>,
}

struct Executable {
    // CUDA destroys the executable before releasing the arguments its nodes reference.
    exec: cuda::CudaGraphExec,
    _retained: Resources,
    stream: Rc<Stream>,
}

impl Drop for Executable {
    fn drop(&mut self) {
        let _ = self.stream.device.make_current();
    }
}

pub struct CudaGraph(Rc<Executable>);

struct Pinned {
    device: Arc<PtxDevice>,
    address: NonNull<u8>,
    bytes: usize,
}

impl AsMut<[u8]> for Pinned {
    fn as_mut(&mut self) -> &mut [u8] {
        // SAFETY: this allocation is initialized, uniquely owned and lives as long as self.
        unsafe { std::slice::from_raw_parts_mut(self.address.as_ptr(), self.bytes) }
    }
}

impl Drop for Pinned {
    fn drop(&mut self) {
        if self.bytes != 0 && self.device.make_current().is_ok() {
            // SAFETY: this is the original live allocation from host_alloc_pinned.
            let _ = unsafe { cuda::free_host(self.address.cast()) };
        }
    }
}

pub struct CudaPtxDriver {
    classify: fn(&PtxModule) -> GpuResult<Vec<SlotType>>,
    stream: Rc<Stream>,
    caps: DeviceCaps,
    capture: Option<Resources>,
    pending: Resources,
    replays: HashMap<*const Executable, Rc<Executable>>,
}

impl CudaPtxDriver {
    /// The shader host classifies the module's reflected slots in layout order.
    /// This keeps the shader IR crate on the compiler side of the interface.
    pub fn new(ordinal: i32, classify: fn(&PtxModule) -> GpuResult<Vec<SlotType>>) -> GpuResult<Self> {
        let device = PtxDevice::primary(ordinal)?;
        device.make_current()?;
        let mut name = [0u8; 256];
        let (mut major, mut minor, mut total) = (0, 0, 0);
        // SAFETY: every non-null output points to writable storage of the stated size.
        let status = unsafe { ptx_driver::device_info(ordinal, name.as_mut_ptr(), name.len() as i32,
            &mut major, &mut minor, &mut total, ptr::null_mut()) };
        cuda::check(status).map_err(|e| e.to_string())?;
        let end = name.iter().position(|&b| b == 0).unwrap_or(name.len());
        let caps = DeviceCaps {
            name: String::from_utf8_lossy(&name[..end]).into_owned(),
            sm_major: major as u32, sm_minor: minor as u32, total_vram: total as u64,
            supports_graphs: true, supports_fp8: (major, minor) >= (8, 9),
            supports_bf16_hmma: major >= 8, prefers_splash_gemm: false,
        };
        let handle = cuda::create_non_blocking_stream().map_err(|e| e.to_string())?;
        Ok(Self { stream: Rc::new(Stream { device, handle }), caps, classify, capture: None,
            pending: Resources::default(), replays: HashMap::new() })
    }

    fn outside_capture(&self, op: &str) -> GpuResult<()> {
        if self.capture.is_some() {
            return Err(format!("{op} requires a CUDA stream outside capture"));
        }
        Ok(())
    }

    fn range(&self, buffer: &CudaBuffer, offset: usize, bytes: usize) -> GpuResult<u64> {
        if !Rc::ptr_eq(&self.stream, &buffer.0.stream) {
            return Err("buffer belongs to another CUDA stream".into());
        }
        if offset > buffer.0.bytes || bytes > buffer.0.bytes - offset {
            return Err("CUDA buffer range is outside its allocation".into());
        }
        buffer.0.address.checked_add(offset as u64).ok_or_else(|| "CUDA address overflow".into())
    }

    fn resources(&mut self) -> &mut Resources {
        self.capture.as_mut().unwrap_or(&mut self.pending)
    }

    fn retain_buffer(&mut self, buffer: &CudaBuffer) {
        self.resources().buffers.entry(Rc::as_ptr(&buffer.0)).or_insert_with(|| buffer.0.clone());
    }

    fn completed(&mut self) {
        self.pending.buffers.clear();
        self.pending.modules.clear();
        self.replays.clear();
    }
}

impl Drop for CudaPtxDriver {
    fn drop(&mut self) {
        if self.stream.device.make_current().is_ok() {
            if self.capture.is_some() {
                let _ = cuda::end_stream_capture(self.stream.handle);
            }
            let _ = self.stream.device.sync_stream(self.stream.handle);
        }
    }
}

impl GpuStream for CudaPtxDriver {
    type Buffer = CudaBuffer;
    type Kernel = CudaKernel;
    type Graph = CudaGraph;

    fn caps(&self) -> &DeviceCaps { &self.caps }
    fn buffer_len(&self, buffer: &Self::Buffer) -> GpuResult<usize> {
        self.range(buffer, 0, 0)?;
        Ok(buffer.0.bytes)
    }

    fn alloc(&mut self, bytes: usize) -> GpuResult<CudaBuffer> {
        self.outside_capture("allocation")?;
        let address = if bytes == 0 { 0 } else { self.stream.device.alloc(bytes)? };
        Ok(CudaBuffer(Rc::new(Allocation { stream: self.stream.clone(), address, bytes })))
    }

    fn free(&mut self, buffer: CudaBuffer) -> GpuResult<()> {
        self.range(&buffer, 0, 0)?;
        if self.capture.is_some() {
            self.retain_buffer(&buffer);
        } else if self.pending.buffers.contains_key(&Rc::as_ptr(&buffer.0)) || !self.replays.is_empty() {
            self.sync()?;
        }
        if let Ok(mut allocation) = Rc::try_unwrap(buffer.0) {
            if allocation.address != 0 {
                allocation.stream.device.free(std::mem::take(&mut allocation.address))?;
            }
        }
        Ok(())
    }

    fn h2d(&mut self, dst: &CudaBuffer, offset: usize, src: &[u8]) -> GpuResult<()> {
        self.outside_capture("host upload")?;
        let address = self.range(dst, offset, src.len())?;
        self.stream.device.upload(address, src, self.stream.handle)?;
        if !src.is_empty() { self.completed(); }
        Ok(())
    }

    fn d2h(&mut self, src: &CudaBuffer, offset: usize, dst: &mut [u8]) -> GpuResult<()> {
        self.outside_capture("host readback")?;
        let address = self.range(src, offset, dst.len())?;
        self.stream.device.download(dst, address, self.stream.handle)?;
        if !dst.is_empty() { self.completed(); }
        Ok(())
    }

    fn d2d(&mut self, dst: &CudaBuffer, dst_offset: usize, src: &CudaBuffer,
        src_offset: usize, bytes: usize) -> GpuResult<()> {
        let to = self.range(dst, dst_offset, bytes)?;
        let from = self.range(src, src_offset, bytes)?;
        if bytes == 0 || from == to { return Ok(()) }
        if Rc::ptr_eq(&dst.0, &src.0) && dst_offset.abs_diff(src_offset) < bytes {
            return Err("CUDA device copy ranges overlap".into());
        }
        self.stream.device.make_current()?;
        // SAFETY: both ranges belong to this stream, are live, and do not overlap.
        let status = unsafe { cuda::cudaMemcpyAsync(to as *mut c_void, from as *const c_void,
            bytes, 3, self.stream.handle) };
        cuda::check(status).map_err(|e| e.to_string())?;
        self.retain_buffer(src);
        self.retain_buffer(dst);
        Ok(())
    }

    fn memset_zero(&mut self, dst: &CudaBuffer, offset: usize, bytes: usize) -> GpuResult<()> {
        let address = self.range(dst, offset, bytes)?;
        if bytes != 0 {
            self.stream.device.memset_u8(address, 0, bytes, self.stream.handle)?;
            self.retain_buffer(dst);
        }
        Ok(())
    }

    fn alloc_host_pinned(&mut self, bytes: usize) -> GpuResult<Box<dyn AsMut<[u8]>>> {
        self.outside_capture("pinned allocation")?;
        if bytes > isize::MAX as usize { return Err("pinned slice is too large".into()) }
        self.stream.device.make_current()?;
        let mut address = NonNull::dangling();
        if bytes != 0 {
            // SAFETY: the owner frees the allocation, and all bytes are initialized before use.
            unsafe {
                address = cuda::host_alloc_pinned(bytes).map_err(|e| e.to_string())?.cast::<u8>();
                address.as_ptr().write_bytes(0, bytes);
            }
        }
        Ok(Box::new(Pinned { device: self.stream.device.clone(), address, bytes }))
    }

    fn sync(&mut self) -> GpuResult<()> {
        self.outside_capture("synchronization")?;
        self.stream.device.sync_stream(self.stream.handle)?;
        self.completed();
        Ok(())
    }

    fn begin_graph_capture(&mut self) -> GpuResult<()> {
        self.outside_capture("begin capture")?;
        self.stream.device.make_current()?;
        cuda::begin_stream_capture(self.stream.handle, cuda::CUDA_STREAM_CAPTURE_MODE_RELAXED)
            .map_err(|e| e.to_string())?;
        self.capture = Some(Resources::default());
        Ok(())
    }

    fn end_graph_capture(&mut self) -> GpuResult<CudaGraph> {
        self.stream.device.make_current()?;
        let retained = self.capture.take().ok_or("CUDA stream is outside capture")?;
        let graph = cuda::end_stream_capture(self.stream.handle).map_err(|e| e.to_string())?;
        let exec = graph.instantiate().map_err(|e| e.to_string())?;
        Ok(CudaGraph(Rc::new(Executable { stream: self.stream.clone(), exec, _retained: retained })))
    }

    fn launch_graph(&mut self, graph: &CudaGraph) -> GpuResult<()> {
        self.outside_capture("graph replay")?;
        if !Rc::ptr_eq(&self.stream, &graph.0.stream) {
            return Err("graph belongs to another CUDA stream".into());
        }
        self.stream.device.make_current()?;
        graph.0.exec.launch(self.stream.handle).map_err(|e| e.to_string())?;
        self.replays.entry(Rc::as_ptr(&graph.0)).or_insert_with(|| graph.0.clone());
        Ok(())
    }

    fn destroy_graph(&mut self, graph: CudaGraph) -> GpuResult<()> {
        if !Rc::ptr_eq(&self.stream, &graph.0.stream) {
            return Err("graph belongs to another CUDA stream".into());
        }
        self.outside_capture("graph destruction")?;
        if self.replays.contains_key(&Rc::as_ptr(&graph.0)) { self.sync()?; }
        drop(graph);
        Ok(())
    }

    fn launch_kernel(&mut self, kernel: &CudaKernel, launch: Launch,
        args: &[(&str, KernelArg<'_, CudaBuffer>)]) -> GpuResult<()> {
        if !Rc::ptr_eq(&self.stream, &kernel.stream) {
            return Err("kernel belongs to another CUDA stream".into());
        }
        let mut raw = Vec::with_capacity(args.len());
        for &(name, ref arg) in args {
            let value = match *arg {
                KernelArg::Buffer(buffer, offset) => {
                    self.range(buffer, offset, 1)?;
                    KernelArg::Buffer(&buffer.0.address, offset)
                }
                KernelArg::U32(v) => KernelArg::U32(v),
                KernelArg::I32(v) => KernelArg::I32(v),
                KernelArg::U64(v) => KernelArg::U64(v),
                KernelArg::I64(v) => KernelArg::I64(v),
                KernelArg::F32(v) => KernelArg::F32(v),
            };
            raw.push((name, value));
        }
        // SAFETY: the module and stream share a context. The in-flight set keeps
        // every bound allocation and module alive through sync or captured replay.
        unsafe {
            match &*kernel.module {
                Module::Ptx { module, types } =>
                    launch_ptx_typed(module, Some(types), self.stream.handle, launch, &raw)?,
                #[cfg(target_os = "linux")]
                Module::Cubin(module) => module.launch(self.stream.handle, launch, &raw)?,
            }
        }
        self.resources().modules.entry(Rc::as_ptr(&kernel.module)).or_insert_with(|| kernel.module.clone());
        for (_, arg) in args {
            if let KernelArg::Buffer(buffer, _) = arg { self.retain_buffer(buffer); }
        }
        Ok(())
    }
}

impl SplashGpuDevice for CudaPtxDriver {
    fn compile_splash_ir(&mut self, kernel: SplashKernel<'_>) -> GpuResult<CudaKernel> {
        self.outside_capture("PTX module compilation")?;
        let mut library = Library::new(&[(kernel.file, kernel.source)])?;
        let module = library.get_constants(&self.stream.device, kernel.entry, kernel.constants)?;
        let types = (self.classify)(&module)?;
        if types.len() != module.layout.slots.len() { return Err("wrong number of reflected PTX slot types".into()) }
        Ok(CudaKernel { stream: self.stream.clone(), module: Rc::new(Module::Ptx { module, types }) })
    }
}

#[cfg(target_os = "linux")]
impl super::sass_cubin::CubinLoader for CudaPtxDriver {
    fn load_cubin(&mut self, image: super::sass_cubin::Cubin) -> GpuResult<CudaKernel> {
        self.outside_capture("CUBIN module loading")?;
        let module = super::cuda_cubin::CubinModule::load(image, self.stream.device.clone())?;
        Ok(CudaKernel { stream: self.stream.clone(), module: Rc::new(Module::Cubin(module)) })
    }
}

/// Launch a preloaded module on an executor's existing stream.
///
/// # Safety
/// All device addresses must support the kernel's complete access range. The stream
/// and allocations must belong to the module's context. Keep the module and buffers
/// live until the last submission or captured replay that uses them completes.
/// Each argument must use the scalar type declared by this fixed executor kernel.
pub(crate) unsafe fn launch_ptx(module: &PtxModule, stream: cuda::cudaStream_t, launch: Launch,
    args: &[(&str, KernelArg<'_, u64>)]) -> GpuResult<()> {
    // SAFETY: the fixed GEMM callers supply the shader's declared scalar types.
    unsafe { launch_ptx_typed(module, None, stream, launch, args) }
}

unsafe fn launch_ptx_typed(module: &PtxModule, slot_types: Option<&[SlotType]>, stream: cuda::cudaStream_t,
    launch: Launch, args: &[(&str, KernelArg<'_, u64>)]) -> GpuResult<()> {
    let layout = &module.layout;
    if layout.workgroup != launch.block || layout.dynamic_shared_bytes != launch.shared_mem {
        return Err("CUDA launch block or dynamic shared memory differs from the kernel layout".into());
    }
    if launch.grid.contains(&0) || launch.grid[0] > i32::MAX as u32
        || launch.grid[1] > 65535 || launch.grid[2] > 65535 {
        return Err("CUDA launch grid is outside the device limits".into());
    }
    if layout.slots.len() != args.len() || layout.length_slots().next().is_some() {
        return Err("CUDA argument count differs from the kernel or an array length is required".into());
    }
    let mut packed = module.args();
    for (index, slot) in layout.slots.iter().enumerate() {
        let &(name, value) = slot.name.as_string(|s| args.iter().find(|(name, _)| Some(*name) == s))
            .ok_or_else(|| format!("missing CUDA argument {}", slot.name))?;
        if let Some(types) = slot_types {
            check_type(name, &value, types[index])?;
        }
        let binding = layout.buffers.iter().find(|b| b.global == slot.global);
        packed = match value {
            KernelArg::Buffer(ptr, offset) => {
                let buffer = binding.ok_or_else(|| format!("expected a scalar argument for {name}"))?;
                let ptr = ptr.checked_add(offset as u64).ok_or("CUDA buffer address overflow")?;
                let alignment = buffer.alignment.max(1);
                if ptr == 0 || ptr % u64::from(alignment) != 0 {
                    return Err(format!("invalid CUDA address alignment for {name}"));
                }
                packed.buffer(name, ptr)
            }
            KernelArg::U32(v) if binding.is_none() && slot.size == 4 => packed.u32(name, v),
            KernelArg::I32(v) if binding.is_none() && slot.size == 4 => packed.i32(name, v),
            KernelArg::F32(v) if binding.is_none() && slot.size == 4 => packed.f32(name, v),
            KernelArg::U64(v) if binding.is_none() && slot.size == 8 => packed.u64(name, v),
            KernelArg::I64(v) if binding.is_none() && slot.size == 8 => packed.i64(name, v),
            _ => return Err(format!("CUDA argument type mismatch for {name}")),
        };
    }
    // SAFETY: caller owns the stream and allocation lifetimes. The compiled layout
    // supplies the packed parameter offsets, block size, and shared memory size.
    unsafe { module.launch(&packed, launch.grid, stream) }
}

fn check_type<B>(name: &str, arg: &KernelArg<'_, B>, expected: SlotType) -> GpuResult<()> {
    let actual = match arg {
        KernelArg::Buffer(..) => SlotType::Buffer,
        KernelArg::U32(_) => SlotType::U32,
        KernelArg::I32(_) => SlotType::I32,
        KernelArg::U64(_) => SlotType::U64,
        KernelArg::I64(_) => SlotType::I64,
        KernelArg::F32(_) => SlotType::F32,
    };
    if actual != expected { return Err(format!("CUDA argument {name} is {actual:?}, expected {expected:?}")) }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_width_scalar_mismatch_is_an_error_before_launch() {
        let arg = KernelArg::<u64>::U32(7);
        assert!(check_type("n", &arg, SlotType::F32).is_err());
        assert!(check_type("n", &arg, SlotType::I32).is_err());
        assert!(check_type("n", &arg, SlotType::U32).is_ok());
    }
}
