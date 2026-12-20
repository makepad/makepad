//! A single ordered compute stream and the Splash compiler targeting it.

pub mod gemm;
pub mod makepados_nv;
pub mod sass_cubin;
#[cfg(makepad_llama_cuda_kernels)]
pub mod cuda_ptx;
#[cfg(all(makepad_llama_cuda_kernels, target_os = "linux"))]
mod cuda_cubin;

pub type GpuResult<T> = Result<T, String>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceCaps {
    pub name: String,
    pub sm_major: u32,
    pub sm_minor: u32,
    pub total_vram: u64,
    pub supports_graphs: bool,
    pub supports_fp8: bool,
    pub supports_bf16_hmma: bool,
    pub prefers_splash_gemm: bool,
}

/// A named entry in a Splash document with its compile-time overrides.
#[derive(Clone, Copy, Debug)]
pub struct SplashKernel<'a> {
    pub file: &'a str,
    pub source: &'a str,
    pub entry: &'a str,
    pub constants: &'a [(&'a str, u32)],
}

#[derive(Clone, Copy, Debug)]
pub enum KernelArg<'a, B> {
    Buffer(&'a B, usize),
    U32(u32),
    I32(i32),
    U64(u64),
    I64(i64),
    F32(f32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Launch {
    pub grid: [u32; 3],
    pub block: [u32; 3],
    pub shared_mem: u32,
}

/// Resources and ordering belong to one stream. Implementations must reject
/// foreign handles. Captured commands retain their resources through replay.
pub trait GpuStream {
    type Buffer;
    type Kernel;
    type Graph;

    fn caps(&self) -> &DeviceCaps;
    fn buffer_len(&self, buffer: &Self::Buffer) -> GpuResult<usize>;
    fn alloc(&mut self, bytes: usize) -> GpuResult<Self::Buffer>;
    fn free(&mut self, buffer: Self::Buffer) -> GpuResult<()>;
    fn h2d(&mut self, dst: &Self::Buffer, offset: usize, src: &[u8]) -> GpuResult<()>;
    fn d2h(&mut self, src: &Self::Buffer, offset: usize, dst: &mut [u8]) -> GpuResult<()>;
    fn d2d(&mut self, dst: &Self::Buffer, dst_offset: usize, src: &Self::Buffer,
        src_offset: usize, bytes: usize) -> GpuResult<()>;
    fn memset_zero(&mut self, dst: &Self::Buffer, offset: usize, bytes: usize) -> GpuResult<()>;
    fn alloc_host_pinned(&mut self, _bytes: usize) -> GpuResult<Box<dyn AsMut<[u8]>>> {
        Err("pinned host allocation is unavailable on this device".into())
    }

    fn launch_kernel(&mut self, kernel: &Self::Kernel, launch: Launch,
        args: &[(&str, KernelArg<'_, Self::Buffer>)]) -> GpuResult<()>;
    fn sync(&mut self) -> GpuResult<()>;
    fn begin_graph_capture(&mut self) -> GpuResult<()>;
    fn end_graph_capture(&mut self) -> GpuResult<Self::Graph>;
    fn launch_graph(&mut self, graph: &Self::Graph) -> GpuResult<()>;
    fn destroy_graph(&mut self, graph: Self::Graph) -> GpuResult<()>;
}

pub trait SplashGpuDevice: GpuStream {
    fn compile_splash_ir(&mut self, kernel: SplashKernel<'_>) -> GpuResult<Self::Kernel>;
}

/// SASS backends share stream and resource management with the transport that
/// loads their native image. Select the compiler once, when opening the device.
pub struct CompiledDevice<Q, C> {
    stream: Q,
    compiler: C,
    caps: DeviceCaps,
}

impl<Q: GpuStream, C> CompiledDevice<Q, C> {
    fn sm120(stream: Q, compiler: C) -> GpuResult<Self> {
        let mut caps = stream.caps().clone();
        if (caps.sm_major, caps.sm_minor) != (12, 0) {
            return Err(format!("SM120 SASS cannot run on sm_{}{}", caps.sm_major, caps.sm_minor));
        }
        caps.prefers_splash_gemm = true;
        Ok(Self { stream, compiler, caps })
    }
}

impl<Q: GpuStream, C> GpuStream for CompiledDevice<Q, C> {
    type Buffer = Q::Buffer;
    type Kernel = Q::Kernel;
    type Graph = Q::Graph;

    fn caps(&self) -> &DeviceCaps { &self.caps }
    fn buffer_len(&self, buffer: &Self::Buffer) -> GpuResult<usize> { self.stream.buffer_len(buffer) }
    fn alloc(&mut self, bytes: usize) -> GpuResult<Self::Buffer> { self.stream.alloc(bytes) }
    fn free(&mut self, buffer: Self::Buffer) -> GpuResult<()> { self.stream.free(buffer) }
    fn h2d(&mut self, dst: &Self::Buffer, offset: usize, src: &[u8]) -> GpuResult<()> {
        self.stream.h2d(dst, offset, src)
    }
    fn d2h(&mut self, src: &Self::Buffer, offset: usize, dst: &mut [u8]) -> GpuResult<()> {
        self.stream.d2h(src, offset, dst)
    }
    fn d2d(&mut self, dst: &Self::Buffer, dst_offset: usize, src: &Self::Buffer,
        src_offset: usize, bytes: usize) -> GpuResult<()> {
        self.stream.d2d(dst, dst_offset, src, src_offset, bytes)
    }
    fn memset_zero(&mut self, dst: &Self::Buffer, offset: usize, bytes: usize) -> GpuResult<()> {
        self.stream.memset_zero(dst, offset, bytes)
    }
    fn alloc_host_pinned(&mut self, bytes: usize) -> GpuResult<Box<dyn AsMut<[u8]>>> {
        self.stream.alloc_host_pinned(bytes)
    }
    fn launch_kernel(&mut self, kernel: &Self::Kernel, launch: Launch,
        args: &[(&str, KernelArg<'_, Self::Buffer>)]) -> GpuResult<()> {
        self.stream.launch_kernel(kernel, launch, args)
    }
    fn sync(&mut self) -> GpuResult<()> { self.stream.sync() }
    fn begin_graph_capture(&mut self) -> GpuResult<()> { self.stream.begin_graph_capture() }
    fn end_graph_capture(&mut self) -> GpuResult<Self::Graph> { self.stream.end_graph_capture() }
    fn launch_graph(&mut self, graph: &Self::Graph) -> GpuResult<()> { self.stream.launch_graph(graph) }
    fn destroy_graph(&mut self, graph: Self::Graph) -> GpuResult<()> { self.stream.destroy_graph(graph) }
}

#[cfg(test)]
mod tests;
