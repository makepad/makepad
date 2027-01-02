//! A GPU worker owns one isolated context and its Vulkan objects. The wire decoder
//! supplies handles and data. Only the host driver emits hardware commands.

#![forbid(unsafe_code)]

mod slab;
mod pipeline;
mod eval;
mod exec;
mod format;
pub mod bridge;
pub mod qos;
mod raster;
pub mod soft;
pub mod topology;
pub mod worker;

pub use eval::DrawProgram;
pub use exec::*;
pub use format::*;
pub use worker::*;
pub use makepad_shader::shader_ir_draw::{DrawVertexLayout, VertexAttr, VertexStep};
pub use pipeline::{BindPlan, DescriptorBinding, DescriptorType, PushRange};
pub use slab::Handle;

use makepad_shader::shader_ir::{FuncId, IrModule};
use makepad_shader::shader_ir_compute::ComputeLayout;
use makepad_shader::shader_ir_draw::SassDrawInfo;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

pub const MAX_UPDATE_BYTES: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemId(pub u32);
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KernelId(pub u32);
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DrawProgId(pub u32);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Placement {
    Device,
    HostVisible,
}

/// Contiguous pages owned by the context. Only an adapter can access the host mapping.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HostPages {
    pub kva: u64,
    pub bus: u64,
    pub len: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GpuMem {
    pub id: MemId,
    pub va: u64,
    pub len: u64,
    pub host: Option<HostPages>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GpuFamily {
    Soft,
    Nv,
    Amd,
    Agx,
}

/// Image features beyond RGBA8 rendering and linear copies. A backend names
/// only those it executes, so a new one starts with none.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ImageCaps {
    /// Render to, blend and sample RGBA16F.
    pub half_float: bool,
    /// Test and write D32F. No shader reads it.
    pub depth: bool,
    /// Render to four samples, copy and resolve them, and cover them by alpha.
    pub multisample: bool,
    pub blit: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GpuCaps {
    pub family: GpuFamily,
    pub max_groups: [u32; 3],
    pub max_workgroup: [u32; 3],
    pub max_invocations: u32,
    pub max_shared_bytes: u32,
    pub buffer_alignment: u64,
    /// Additional base alignment for images, including sampled and render targets.
    pub image_alignment: u64,
    pub max_push_bytes: u32,
    /// Largest packed constant bank that a draw can bind.
    pub max_draw_bytes: u32,
    pub images: ImageCaps,
}

impl GpuCaps {
    /// A generic allocation can back buffers and the largest image texels.
    pub fn allocation_alignment(&self) -> u64 { self.buffer_alignment.max(self.image_alignment).max(8) }

    /// The same pitch is used to size a guest image and execute copies. Every
    /// backend takes rows of 256 bytes, however strict its base alignment is.
    pub fn image_pitch(&self, width: u32, format: ImageFormat, samples: Samples) -> Option<u32> {
        let row = width.checked_mul(format.bytes_per_texel() * samples.count())?;
        u64::from(row).checked_next_multiple_of(256)?.try_into().ok()
    }
}

impl Default for GpuCaps {
    fn default() -> Self {
        Self {
            family: GpuFamily::Soft,
            max_groups: [65535; 3],
            max_workgroup: [1024, 1024, 64],
            max_invocations: 1024,
            max_shared_bytes: 32768,
            buffer_alignment: 16,
            image_alignment: 16,
            max_push_bytes: 128,
            max_draw_bytes: 64 * 1024,
            images: ImageCaps::default(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Budget {
    pub cap: u64,
    pub used: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    Mmu { va: u64 },
    Timeout,
    Engine(u32),
    Lost,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Progress {
    pub done: u64,
    pub fault: Option<Fault>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Teardown {
    pub reclaimed_bytes: u64,
    pub quarantined_bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GpuError {
    OutOfMemory,
    BudgetExceeded,
    InvalidHandle,
    OutOfBounds,
    InvalidAlignment,
    Unsupported,
    ShaderError(String),
    ContextLost(Fault),
}

fn check_range(off: u64, len: u64, size: u64) -> Result<(), GpuError> {
    if off > size || len > size - off { return Err(GpuError::OutOfBounds) }
    Ok(())
}

fn check_alignment(off: u64, align: u64) -> Result<(), GpuError> {
    if !align.is_power_of_two() || off % align != 0 { return Err(GpuError::InvalidAlignment) }
    Ok(())
}

/// One VA space, non-blocking queue and host-tracked timeline, owned by a single worker.
pub trait GpuContext: Send {
    fn caps(&self) -> &GpuCaps;
    fn budget(&self) -> Budget;
    fn alloc(&mut self, len: u64, align: u64, place: Placement) -> Result<GpuMem, GpuError>;
    /// An untrusted shader may forge a GPU-visible fence. Retirement at `after`
    /// permits reuse only within this context's pool. No pages leave it until
    /// destroy stops the channel, unmaps and invalidates the TLB, or quarantines them.
    fn free(&mut self, mem: MemId, after: u64);
    /// Scatter-backed unified memory can be CPU-visible without exposing a
    /// fictitious contiguous CPU or DMA address in HostPages.
    fn host_len(&self, mem: GpuMem) -> Option<u64> { mem.host.map(|pages| pages.len) }
    fn read_host(&self, mem: MemId, off: u64, dst: &mut [u8]) -> Result<(), GpuError>;
    fn write_host(&mut self, mem: MemId, off: u64, data: &[u8]) -> Result<(), GpuError>;
    fn load_kernel(&mut self, k: &NativeKernel) -> Result<KernelId, GpuError>;
    /// Direct launch adapters need the compiler's address slots even after
    /// descriptor resolution. The slots need not be consecutive.
    fn load_kernel_with_layout(&mut self, k: &NativeKernel, _layout: &ComputeLayout) -> Result<KernelId, GpuError> {
        self.load_kernel(k)
    }
    /// Prepare a color attachment even for a clear-only pass with no pipeline.
    fn prepare_graphics(&mut self) -> Result<(), GpuError> { Ok(()) }
    fn load_draw(&mut self, d: &NativeDraw) -> Result<DrawProgId, GpuError>;
    /// Accept the entire slice and return a strictly increasing nonzero sequence,
    /// or accept nothing. On `Ok(None)` poll for ring space and retry the same work.
    fn try_submit(&mut self, cmds: &[Cmd<'_>]) -> Result<Option<u64>, GpuError>;
    /// Give up a submission that is still running inside `try_submit` once `stop`
    /// is set. Contexts that only queue work there have nothing to give up.
    fn stop_with(&mut self, _stop: Arc<AtomicBool>) {}
    fn poll(&mut self) -> Progress;
    fn destroy(self: Box<Self>) -> Teardown;
}

#[derive(Debug)]
pub enum Cmd<'a> {
    Copy { src: MemId, src_off: u64, dst: MemId, dst_off: u64, len: u64 },
    Fill { dst: MemId, off: u64, len: u64, word: u32 },
    /// A snapshot of up to 64 KiB of update data.
    Write { dst: MemId, off: u64, data: &'a [u8] },
    Dispatch { kernel: KernelId, params: &'a [u8], groups: [u32; 3] },
    Barrier,
    BeginPass { color: Target, depth: Option<Target>, clear: Clear, resolve: Option<Resolve<Target>> },
    Draw {
        prog: DrawProgId, state: &'a DrawState, params: &'a [u8], vertex: &'a [VertexBind],
        textures: &'a [TextureBind],
        index: Option<IndexBind>, count: u32, instances: u32, first: u32,
        base_vertex: i32, first_instance: u32,
    },
    EndPass,
    ImageToBuffer { src: Target, rect: [u32; 4], dst: MemId, dst_off: u64, row_pitch: u32 },
    BufferToImage { src: MemId, src_off: u64, row_pitch: u32, dst: Target, rect: [u32; 4] },
    ImageToImage { src: Target, dst: Target, op: ImageOp, region: ImageRegion },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FilterMode {
    Nearest,
    Linear,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WrapMode {
    ClampToEdge,
    Repeat,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SamplerCreateInfo {
    pub mag_filter: FilterMode,
    pub min_filter: FilterMode,
    pub wrap_u: WrapMode,
    pub wrap_v: WrapMode,
}

/// One resolved image and sampler. Only the adapter chooses the native handle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TextureBind {
    pub mem: MemId,
    pub offset: u64,
    pub width: u32,
    pub height: u32,
    pub row_pitch: u32,
    pub format: ImageFormat,
    pub sampler: SamplerCreateInfo,
    pub handle_cbuf_off: u32,
    pub size_cbuf_off: Option<u32>,
}

impl TextureBind {
    pub fn target(&self) -> Target {
        Target {
            mem: self.mem, offset: self.offset, width: self.width, height: self.height,
            row_pitch: self.row_pitch, format: self.format, samples: Samples::One,
        }
    }

    /// The draw ABI stores dimensions in two f32 words, even for integer queries.
    pub fn write_params(&self, params: &mut [u8], handle: u32) -> Result<(), GpuError> {
        let at = self.handle_cbuf_off as usize;
        check_alignment(at as u64, 4)?;
        check_range(at as u64, 4, params.len() as u64)?;
        if let Some(size) = self.size_cbuf_off {
            check_alignment(size.into(), 4)?;
            check_range(size.into(), 8, params.len() as u64)?;
            let size = size as usize;
            if (size..size + 8).contains(&at) { return Err(GpuError::OutOfBounds) }
            params[size..size + 4].copy_from_slice(&(self.width as f32).to_le_bytes());
            params[size + 4..size + 8].copy_from_slice(&(self.height as f32).to_le_bytes());
        }
        params[at..at + 4].copy_from_slice(&handle.to_le_bytes());
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Target {
    pub mem: MemId,
    pub offset: u64,
    pub width: u32,
    pub height: u32,
    pub row_pitch: u32,
    pub format: ImageFormat,
    pub samples: Samples,
}

/// The first image byte and the two transfer spans. Buffer padding after the
/// last row is never accessed, so it need not be present in the buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImageCopyRegion {
    pub image_offset: u64,
    pub width_bytes: u32,
    pub buffer_bytes: u64,
    texel: u32,
    image_mem: MemId,
    image_end: u64,
}

impl ImageCopyRegion {
    /// Validate the two spans after resolving the buffer's memory binding.
    pub fn check_buffer(self, mem: MemId, offset: u64) -> Result<(), GpuError> {
        check_alignment(offset, self.texel.into())?;
        let end = offset.checked_add(self.buffer_bytes).ok_or(GpuError::OutOfBounds)?;
        if self.image_mem == mem && offset < self.image_end && self.image_offset < end {
            return Err(GpuError::OutOfBounds)
        }
        Ok(())
    }
}

impl Target {
    fn overlaps(self, other: Self) -> Result<bool, GpuError> {
        Ok(self.mem == other.mem && self.offset < other.offset + other.byte_len()?
            && other.offset < self.offset + self.byte_len()?)
    }

    pub fn byte_len(self) -> Result<u64, GpuError> {
        let texel = self.format.bytes_per_texel();
        let row = self.width.checked_mul(texel * self.samples.count()).ok_or(GpuError::OutOfBounds)?;
        if row == 0 || self.height == 0 || self.row_pitch < row { return Err(GpuError::OutOfBounds) }
        check_alignment(self.offset | u64::from(self.row_pitch), texel.into())?;
        let size = u64::from(self.row_pitch) * u64::from(self.height);
        self.offset.checked_add(size).ok_or(GpuError::OutOfBounds)?;
        Ok(size)
    }

    /// Both pitches are byte strides. Rectangles are [x, y, width, height] in texels.
    pub fn copy_region(self, rect: [u32; 4], row_pitch: u32) -> Result<ImageCopyRegion, GpuError> {
        self.byte_len()?;
        if self.samples != Samples::One { return Err(GpuError::Unsupported) }
        let texel = self.format.bytes_per_texel();
        let [x, y, w, h] = rect;
        if w == 0 || h == 0 { return Err(GpuError::OutOfBounds) }
        check_range(x.into(), w.into(), self.width.into())?;
        check_range(y.into(), h.into(), self.height.into())?;
        let width_bytes = w * texel;
        if row_pitch < width_bytes { return Err(GpuError::OutOfBounds) }
        check_alignment(row_pitch.into(), texel.into())?;
        // The entire image fits, and the copied columns fit in both pitches.
        let image_offset = self.offset + u64::from(y) * u64::from(self.row_pitch) + u64::from(x) * u64::from(texel);
        let span = |pitch| u64::from(h - 1) * u64::from(pitch) + u64::from(width_bytes);
        Ok(ImageCopyRegion {
            image_offset, width_bytes, buffer_bytes: span(row_pitch), texel,
            image_mem: self.mem, image_end: image_offset + span(self.row_pitch),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Clear {
    pub color: Option<[f32; 4]>,
    pub depth: Option<f32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cull {
    None,
    Front,
    Back,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DrawState {
    /// [x, y, width, height, min_depth, max_depth].
    pub viewport: [f32; 6],
    /// [x, y, width, height] in top-left pixels.
    pub scissor: [u32; 4],
    pub cull: Cull,
    pub front_ccw: bool,
    pub depth_test: bool,
    pub depth_write: bool,
    pub depth_compare: CompareOp,
    pub blend: Blend,
    pub samples: Samples,
    pub alpha_to_coverage: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VertexBind {
    pub mem: MemId,
    pub offset: u64,
    /// Bytes available from offset to the end of the bound buffer.
    pub len: u64,
    pub stride: u32,
}

impl VertexBind {
    pub fn check_range(self, first: u32, count: u32, record_bytes: u32) -> Result<(), GpuError> {
        check_alignment(self.offset | u64::from(self.stride), 4)?;
        if record_bytes == 0 || self.stride < record_bytes { return Err(GpuError::OutOfBounds) }
        if count == 0 { return Ok(()) }
        let last = first.checked_add(count - 1).ok_or(GpuError::OutOfBounds)?;
        check_range(u64::from(last) * u64::from(self.stride), record_bytes.into(), self.len)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IndexType {
    U16,
    U32,
}

impl IndexType {
    pub fn byte_len(self) -> u64 {
        match self { Self::U16 => 2, Self::U32 => 4 }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IndexBind {
    pub mem: MemId,
    pub offset: u64,
    pub ty: IndexType,
}

/// Pure compilation, independent of the worker and device state.
pub trait IsaBackend: Send + Sync {
    fn compile_compute(&self, ir: &IrModule, entry: FuncId) -> Result<(NativeKernel, ComputeLayout), String>;
    fn compile_draw(&self, ir: &IrModule, info: &SassDrawInfo) -> Result<NativeDraw, String>;
}

#[derive(Clone, Debug)]
pub struct NativeKernel {
    pub code: Arc<[u8]>,
    pub meta: KernelMeta,
}

#[derive(Clone, Debug)]
pub enum KernelMeta {
    Soft,
    NvQmd {
        reg_count: u8,
        barrier_count: u8,
        conv_barrier_count: u8,
        reserved_shared_bytes: u32,
        static_shared_bytes: u32,
        dynamic_shared_bytes: u32,
        local_mem_bytes: u32,
        workgroup: [u32; 3],
        param_cbank_offset: u16,
        param_size: u32,
        cbuf0_size: u32,
        ntid_offsets: [u16; 3],
        nctaid_offsets: [u16; 3],
    },
    AmdRsrc { rsrc1: u32, rsrc2: u32, workgroup: [u32; 3] },
    /// Apple9 direct launch. Root zero points at the three dispatch group counts.
    /// Each ComputeLayout buffer uses root 1 + index, with its address read
    /// from the common argument block at the buffer's byte offset.
    AgxLaunch {
        /// Visible roots, including the optional last parameter root.
        resource_count: u8,
        /// When nonzero, bind this many bytes of the common argument block
        /// at the last root. ComputeLayout slots give all parameter offsets.
        uniform_bytes: u32,
        registers: u32,
        shared_bytes: u32,
        scratch_bytes: u32,
        workgroup: [u32; 3],
    },
}

#[derive(Clone, Debug)]
pub struct NativeDraw {
    pub code: Arc<[u8]>,
    pub meta: DrawMeta,
}

#[derive(Clone, Debug)]
pub enum DrawMeta {
    Soft(Arc<DrawProgram>),
    /// MKPAGX1 carries the Apple9 stage and binding metadata alongside the code.
    AgxDraw,
    Nv3d {
        vertex_offset: u32,
        fragment_offset: u32,
        vertex_registers: u8,
        fragment_registers: u8,
        geometry_words: u32,
        instance_words: u32,
        cbuf0_bytes: u32,
        texture_count: u32,
    },
}

#[cfg(test)]
mod tests;
