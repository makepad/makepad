//! SM120 compute and graphics. The native NvGpuContext uses trusted desktop
//! domains on GB202. Guest workers must open a separate NvGuestContext
//! through NvDevice::guest_factory and use the ISA backend paired with it.

use crate::eng3d::{self, Push3d, RasterState, Stage, StageCode, VertexStream};
use crate::mmu::VramAllocator;
use crate::pushbuf::{PushBuf, FENCE_TAIL_WORDS, SUBCH_3D};
use crate::qmd::QmdV5;
use crate::surface::{Surface3d, SurfaceFormat, PITCH_TARGET_ALIGN};
use crate::tic::{self, Tic, TicFormat, Tsc, TscAddress, TscFilter, TIC_BYTES, TSC_BYTES};
use crate::transport::{DmaChunks, MAX_CONTIGUOUS_DMA_BYTES};
use crate::{ce, cmd, launch, DomainChannelId, GpuPtr, NvDevice, NvError,
    NvKernel, NvTransport, PinnedId, Ring, DOMAIN_3D_PUSHBUF_BYTES, DOMAIN_CBUF0_RING_BYTES,
    DOMAIN_PUSHBUF_BYTES, DOMAIN_QMD_RING_BYTES};
pub use makepad_os_gpu_exec as exec;
use exec::*;
use makepad_os_nv_sass::sph::{Sph, SPH_BYTES, SPH_TARGETS};
use makepad_os_nv_sass::{compile_ir, gfx, isa, CompileOptions, QmdKernelDesc};
use makepad_shader::shader_ir::{FuncId, IrModule, IrStage};
use makepad_shader::shader_ir_compute::{compute_target_layout, ComputeLayout, ComputeTarget};
use makepad_shader::shader_ir_draw::SassDrawInfo;
use std::collections::BTreeMap;
use std::sync::atomic::{fence, Ordering};
use std::sync::{Arc, Mutex, TryLockError};

mod guest;
pub use guest::{NvGuestContext, NvGuestFactory};

pub struct NvIsaBackend;

impl NvIsaBackend {
    pub fn compile_sass(&self, ir: &IrModule, entry: FuncId) -> Result<makepad_os_nv_sass::CompiledSass, String> {
        let stage = ir.functions.get(entry as usize).and_then(|f| f.entry.as_ref()).map(|e| e.stage);
        if stage != Some(IrStage::Compute) { return Err("invalid compute entry".into()) }
        let layout = compute_target_layout(ir, ComputeTarget::Ptx)?;
        compile_ir(ir, entry, &layout, CompileOptions::default())
    }

    pub fn native_kernel(&self, d: &QmdKernelDesc, code: Arc<[u8]>) -> NativeKernel {
        let meta = KernelMeta::NvQmd {
            reg_count: d.reg_count, barrier_count: d.barrier_count, conv_barrier_count: d.conv_barrier_count,
            reserved_shared_bytes: d.reserved_shared_bytes, static_shared_bytes: d.static_shared_bytes,
            dynamic_shared_bytes: d.dynamic_shared_bytes, local_mem_bytes: d.local_mem_bytes,
            workgroup: d.workgroup, param_cbank_offset: d.param_cbank_offset, param_size: d.param_size,
            cbuf0_size: d.cbuf0_size, ntid_offsets: d.ntid_offsets, nctaid_offsets: d.nctaid_offsets,
        };
        NativeKernel { code, meta }
    }
}

impl IsaBackend for NvIsaBackend {
    fn compile_compute(&self, ir: &IrModule, entry: FuncId) -> Result<(NativeKernel, ComputeLayout), String> {
        let sass = self.compile_sass(ir, entry)?;
        Ok((self.native_kernel(&sass.to_qmd_desc()?, Arc::from(sass.code_bytes())), sass.layout))
    }

    fn compile_draw(&self, ir: &IrModule, info: &SassDrawInfo) -> Result<NativeDraw, String> {
        let io = gfx::DrawIo::from_info(info)?;
        let stages = gfx::compile_draw(ir, info.vertex, info.fragment, &io, CompileOptions::default())?;
        let mut code = stages.vertex.image();
        let start = code.len().checked_next_multiple_of(256).ok_or("vertex image too large")?;
        let meta = DrawMeta::Nv3d {
            vertex_offset: 0,
            fragment_offset: start.try_into().map_err(|_| "vertex image too large")?,
            vertex_registers: stages.vertex.reg_count,
            fragment_registers: stages.fragment.reg_count,
            geometry_words: info.geometry_words.try_into().map_err(|_| "vertex record too large")?,
            instance_words: info.instance_words.try_into().map_err(|_| "instance record too large")?,
            cbuf0_bytes: info.cbuf0_bytes,
            texture_count: info.textures.len().try_into().map_err(|_| "too many draw textures")?,
        };
        code.resize(start, 0);
        code.extend_from_slice(&stages.fragment.image());
        Ok(NativeDraw { code: Arc::from(code), meta })
    }
}

fn kernel_desc(kernel: &NativeKernel, physical: bool) -> Result<QmdKernelDesc, GpuError> {
    let KernelMeta::NvQmd {
        reg_count, barrier_count, conv_barrier_count, reserved_shared_bytes, static_shared_bytes,
        dynamic_shared_bytes, local_mem_bytes, workgroup, param_cbank_offset, param_size,
        cbuf0_size, ntid_offsets, nctaid_offsets,
    } = kernel.meta else { return Err(GpuError::Unsupported) };
    if kernel.code.is_empty() || kernel.code.len() % 16 != 0
        || cbuf0_size as usize > DOMAIN_CBUF0_RING_BYTES
        || u32::from(param_cbank_offset).checked_add(param_size).is_none_or(|end| end > cbuf0_size) {
        return Err(GpuError::OutOfBounds)
    }
    let shared_bytes_total = reserved_shared_bytes.checked_add(static_shared_bytes)
        .and_then(|n| n.checked_add(dynamic_shared_bytes)).ok_or(GpuError::OutOfBounds)?;
    let desc = QmdKernelDesc {
        code_bytes_len: kernel.code.len().try_into().map_err(|_| GpuError::OutOfBounds)?,
        reg_count, barrier_count, conv_barrier_count, shared_bytes_total, reserved_shared_bytes,
        static_shared_bytes, dynamic_shared_bytes, local_mem_bytes, workgroup, param_cbank_offset,
        param_size, cbuf0_size, ntid_offsets, nctaid_offsets, exit_offsets: Vec::new(),
    };
    launch::build_cbuf0(&desc, [1; 3], &[]).map_err(gpu_error)?;
    if physical {
        crate::qmd_gb202::Gb202QmdV5::from_desc_sm120(GpuPtr(0), &desc, [1; 3], GpuPtr(0), cbuf0_size, None).map_err(gpu_error)?;
    } else {
        QmdV5::from_desc(GpuPtr(0), &desc, [1; 3], GpuPtr(0), cbuf0_size, None).map_err(gpu_error)?;
    }
    Ok(desc)
}

struct DrawProgram {
    vertex: StageCode,
    fragment: StageCode,
    allocation: u64,
    words: [u32; 2],
    attrs: Vec<eng3d::VertexAttr>,
    reads_instance_id: bool,
    cbuf0_bytes: u32,
    texture_count: u32,
}

impl DrawProgram {
    fn decode(d: &NativeDraw, max_draw_bytes: u32) -> Result<Self, GpuError> {
        let DrawMeta::Nv3d { vertex_offset, fragment_offset, vertex_registers, fragment_registers,
            geometry_words, instance_words, cbuf0_bytes, texture_count } = d.meta else { return Err(GpuError::Unsupported) };
        if (vertex_offset | fragment_offset) % 256 != 0 || cbuf0_bytes % 4 != 0 {
            return Err(GpuError::InvalidAlignment)
        }
        if vertex_offset != 0 || fragment_offset as usize > d.code.len()
            || cbuf0_bytes > max_draw_bytes || texture_count > cbuf0_bytes / 4 {
            return Err(GpuError::OutOfBounds)
        }
        let (vs, fs) = d.code.split_at(fragment_offset as usize);
        let vs = stage_header(vs, gfx::Stage::Vertex, vertex_registers)?;
        let fs = stage_header(fs, gfx::Stage::Fragment, fragment_registers)?;
        if (1..SPH_TARGETS).any(|i| fs.target_mask(i) != 0) { return Err(GpuError::Unsupported) }
        let words = [geometry_words, instance_words];
        if geometry_words.div_ceil(4) + instance_words.div_ceil(4) > eng3d::NVCE97_VERTEX_ATTRIBUTES {
            return Err(GpuError::Unsupported)
        }
        // The shader bridge groups consecutive 32-bit lanes into attributes of
        // at most four words, starting the instance record on a fresh attribute.
        let mut attrs = Vec::new();
        for (stream, n) in words.into_iter().filter(|&n| n != 0).enumerate() {
            for start in (0..n).step_by(4) {
                attrs.push(eng3d::VertexAttr {
                    stream: stream as u8, offset: (start * 4) as u16, lanes: (n - start).min(4) as u8,
                });
            }
        }
        let size = (d.code.len() as u64).max(PAGE).checked_next_power_of_two().ok_or(GpuError::OutOfBounds)?;
        Ok(Self {
            vertex: StageCode { addr: GpuPtr(0), reg_count: vertex_registers.into() },
            fragment: StageCode { addr: GpuPtr(u64::from(fragment_offset)), reg_count: fragment_registers.into() },
            allocation: size, attrs, words, reads_instance_id: vs.vertex_input(isa::ATTR_INSTANCE_ID), cbuf0_bytes, texture_count,
        })
    }

    fn relocate(&mut self, addr: GpuPtr) {
        self.vertex.addr = addr;
        self.fragment.addr.0 += addr.0;
    }
}

fn stage_header(image: &[u8], stage: gfx::Stage, registers: u8) -> Result<Sph, GpuError> {
    if registers == 0 || image.len() < SPH_BYTES + 16 || image.len() % 16 != 0 {
        return Err(GpuError::OutOfBounds)
    }
    let raw = image[..SPH_BYTES].try_into().map_err(|_| GpuError::OutOfBounds)?;
    let header = Sph::from_bytes(raw);
    header.validate(stage).map_err(GpuError::ShaderError)?;
    Ok(header)
}

// Each sampled texture consumes at least one bank word. Reserve the same span of
// slots as the batch's bank words, so the existing bank wrap fence protects both pools.
const TEXTURE_SLOTS: usize = DOMAIN_CBUF0_RING_BYTES / 4;
const _: () = assert!(TEXTURE_SLOTS <= tic::TIC_MAX_ENTRIES as usize && TEXTURE_SLOTS <= tic::TSC_MAX_ENTRIES as usize);
pub(crate) const TSC_OFFSET: usize = TEXTURE_SLOTS * TIC_BYTES;
pub const DOMAIN_TEXTURE_POOL_BYTES: usize = TSC_OFFSET + TEXTURE_SLOTS * TSC_BYTES;

struct TexturePool<'a, T: NvTransport> {
    pages: Arc<DomainPages<'a, T>>,
    va: GpuPtr,
    bound: bool,
}

#[derive(Default)]
struct TextureWrites {
    headers: Vec<u8>,
    samplers: Vec<u8>,
}

impl TextureWrites {
    fn len(&self) -> usize { self.headers.len() / TIC_BYTES }

    fn push(&mut self, tex: &TextureBind, ptr: GpuPtr) -> Result<(), GpuError> {
        if self.len() >= TEXTURE_SLOTS { return Err(GpuError::OutOfBounds) }
        if (ptr.0 | u64::from(tex.row_pitch)) % u64::from(tic::TIC_PITCH_ALIGN) != 0 {
            return Err(GpuError::InvalidAlignment)
        }
        let format = match tex.format {
            ImageFormat::Rgba8 | ImageFormat::Bgra8 => TicFormat::Rgba8,
            ImageFormat::Rgba16F => TicFormat::Rgba16F,
            ImageFormat::D32F => return Err(GpuError::Unsupported),
        };
        let mut header = Tic::pitch(ptr, tex.row_pitch, tex.width, tex.height, format);
        if tex.format == ImageFormat::Bgra8 { header.swizzle.swap(0, 2); }
        let filter = |f| match f {
            FilterMode::Nearest => TscFilter::Point,
            FilterMode::Linear => TscFilter::Linear,
        };
        let sampler = Tsc {
            address: [tex.sampler.wrap_u, tex.sampler.wrap_v].map(|mode| match mode {
                WrapMode::ClampToEdge => TscAddress::ClampToEdge,
                WrapMode::Repeat => TscAddress::Wrap,
            }),
            mag: filter(tex.sampler.mag_filter), min: filter(tex.sampler.min_filter), border: [0.; 4],
        };
        self.headers.extend_from_slice(&tic::entry_bytes(&header.encode().map_err(gpu_error)?));
        self.samplers.extend_from_slice(&tic::entry_bytes(&sampler.encode()));
        Ok(())
    }
}

/// One validated draw. Program images and stream addresses belong to this domain.
pub struct DomainDraw<'a> {
    program: &'a DrawProgram,
    params: &'a [u8],
    textures: &'a [TextureBind],
    first_texture: usize,
    bind_pool: Option<GpuPtr>,
    raster: RasterState,
    streams: [VertexStream; 2],
    index: Option<(GpuPtr, u64, bool)>,
    first: u32,
    count: u32,
    first_instance: u32,
    instances: u32,
}

impl DomainDraw<'_> {
    fn encode(&self, pb: &mut PushBuf, bank: GpuPtr) {
        let mut p = Push3d::new(pb);
        if let Some(base) = self.bind_pool {
            p.set_pools(base, TEXTURE_SLOTS as u32, GpuPtr(base.0 + TSC_OFFSET as u64), TEXTURE_SLOTS as u32);
        }
        let n = self.program.words.iter().filter(|&&w| w != 0).count();
        p.set_raster(&self.raster);
        p.set_streams(&self.streams[..n], &self.program.attrs);
        p.set_programs(&self.program.vertex, &self.program.fragment);
        if !self.params.is_empty() {
            p.set_cbuf0(Stage::Vertex, bank, self.program.cbuf0_bytes);
            p.set_cbuf0(Stage::Fragment, bank, self.program.cbuf0_bytes);
        }
        if let Some((ptr, len, wide)) = self.index {
            p.set_index_buffer(ptr, len, wide);
            p.draw_indexed(self.first, self.count, wide, self.first_instance, self.instances);
        } else {
            p.draw(self.first, self.count, self.first_instance, self.instances);
        }
    }
}

/// Resolved host commands. The addresses are in the submitting channel's VAS.
pub enum DomainCmd<'a> {
    Copy { src: GpuPtr, dst: GpuPtr, bytes: u64 },
    Copy2d { src: GpuPtr, src_pitch: u32, dst: GpuPtr, dst_pitch: u32, width_bytes: u32, height: u32 },
    Fill { dst: GpuPtr, word: u32, count: u32 },
    Dispatch { kernel: &'a NvKernel, grid: [u32; 3], params: &'a [u8] },
    BeginPass { color: Surface3d, clear: Option<[f32; 4]> },
    Draw(DomainDraw<'a>),
    Barrier,
}

// Snapshot only the placement information. Preparing a batch needs no device
// lock, and commit rechecks the positions before writing any DMA memory.
#[derive(Clone, Copy, PartialEq, Eq)]
struct DomainRings {
    physical: bool,
    qmd: u64,
    cbuf: u64,
    barrier: u64,
    qmd_put: usize,
    cbuf_put: usize,
    last: u64,
}

struct DomainBatch {
    rings: DomainRings,
    push: Ring,
    qat: usize,
    cat: usize,
    qmds: Vec<u8>,
    banks: Vec<u8>,
    pb: PushBuf,
    copies: Vec<std::ops::Range<usize>>,
    local: u32,
}

impl DomainBatch {
    fn encode(rings: DomainRings, cmds: &[DomainCmd<'_>]) -> Result<Self, NvError> {
        Self::encode_at(rings, cmds, false)
    }

    fn encode_at(rings: DomainRings, cmds: &[DomainCmd<'_>], isolated: bool) -> Result<Self, NvError> {
        let too_large = NvError::InvalidArg("a submission larger than its domain rings");
        let (mut qbytes, mut cbytes) = (0, 0);
        let mut push = Ring::Push;
        let mut local = 0;
        let mut copies = Vec::new();
        for cmd in cmds {
            match cmd {
                DomainCmd::Dispatch { kernel, .. } => {
                    local = local.max(kernel.desc.local_mem_bytes);
                    qbytes += if rings.physical { crate::qmd_gb202::QMD_STRIDE } else { 256 };
                    cbytes += (kernel.desc.cbuf0_size as usize).next_multiple_of(256);
                }
                DomainCmd::BeginPass { .. } => push = Ring::Push3d,
                DomainCmd::Draw(d) => {
                    push = Ring::Push3d;
                    cbytes += d.params.len().next_multiple_of(256);
                }
                _ => {}
            }
            if qbytes > DOMAIN_QMD_RING_BYTES || cbytes > DOMAIN_CBUF0_RING_BYTES { return Err(too_large) }
        }
        if rings.physical && !isolated && push == Ring::Push3d {
            return Err(NvError::InvalidArg("GB202 render passes require the 3D submission path"));
        }
        let capacity = if push == Ring::Push3d { DOMAIN_3D_PUSHBUF_BYTES } else { DOMAIN_PUSHBUF_BYTES };
        let qat = if rings.qmd_put + qbytes > DOMAIN_QMD_RING_BYTES { 0 } else { rings.qmd_put };
        let cat = if rings.cbuf_put + cbytes > DOMAIN_CBUF0_RING_BYTES { 0 } else { rings.cbuf_put };
        let mut qmds = Vec::with_capacity(qbytes);
        let mut banks = Vec::with_capacity(cbytes);
        let mut pb = PushBuf::new();
        for cmd in cmds {
            let start = pb.words.len();
            match *cmd {
                DomainCmd::Copy { src, dst, bytes } => {
                    if bytes == 0 || src.0.abs_diff(dst.0) < bytes || [src, dst].iter().any(|p| p.0.checked_add(bytes).is_none_or(|end| end > 1 << 49)) {
                        return Err(NvError::InvalidArg("invalid domain copy range"));
                    }
                    ce::ce_copy(&mut pb, src.0, dst.0, bytes);
                }
                DomainCmd::Copy2d { src, src_pitch, dst, dst_pitch, width_bytes, height } => {
                    ce::ce_copy_2d(&mut pb, src.0, src_pitch, dst.0, dst_pitch, width_bytes, height)?;
                }
                DomainCmd::Fill { dst, word, count } => {
                    if count == 0 || dst.0 % 4 != 0 || dst.0.checked_add(u64::from(count) * 4).is_none_or(|end| end > 1 << 49) {
                        return Err(NvError::InvalidArg("invalid domain fill range"));
                    }
                    ce::ce_memset32(&mut pb, dst.0, word, count);
                }
                DomainCmd::Dispatch { kernel, grid, params } => {
                    let desc = &kernel.desc;
                    let bank = launch::build_cbuf0(desc, grid, params)?;
                    let va = GpuPtr(rings.cbuf + (cat + banks.len()) as u64);
                    let qmd = GpuPtr(rings.qmd + (qat + qmds.len()) as u64);
                    cmd::encode_dispatch(rings.physical, &mut pb, &mut qmds, qmd, kernel.program_va, desc, grid, va, None)?;
                    banks.extend_from_slice(&bank);
                    banks.resize(banks.len().next_multiple_of(256), 0);
                }
                DomainCmd::BeginPass { color, clear } => {
                    // A previous draw may have left scissor 0 enabled across submissions.
                    pb.inc(SUBCH_3D, eng3d::nvce97_set_scissor_enable(0), &[0]);
                    let mut p = Push3d::new(&mut pb);
                    p.set_targets(&[&color], None);
                    p.clear(clear.map(|rgba| (0, rgba)), None);
                }
                DomainCmd::Draw(ref draw) => {
                    let start = banks.len();
                    banks.extend_from_slice(draw.params);
                    for (i, tex) in draw.textures.iter().enumerate() {
                        let slot = (cat / 4 + draw.first_texture + i) as u32;
                        tex.write_params(&mut banks[start..], tic::handle(slot, slot))
                            .map_err(|_| NvError::InvalidArg("invalid texture slots in draw bank"))?;
                    }
                    draw.encode(&mut pb, GpuPtr(rings.cbuf + (cat + start) as u64));
                    banks.resize(banks.len().next_multiple_of(256), 0);
                }
                DomainCmd::Barrier => {
                    // Same self-resetting WFI as a graph, separate from the fence timeline.
                    let va = rings.barrier;
                    pb.sem_release(va, 1, true).sem_acquire_eq(va, 1).sem_release(va, 0, true).sem_acquire_eq(va, 0);
                }
            }
            if rings.physical && matches!(cmd, DomainCmd::Copy { .. } | DomainCmd::Copy2d { .. } | DomainCmd::Fill { .. }) {
                copies.push(start..pb.words.len());
            }
            if pb.words.len() + FENCE_TAIL_WORDS > capacity / 4 { return Err(too_large) }
        }
        Ok(Self { rings, push, qat, cat, qmds, banks, pb, copies, local })
    }
}

impl<'a, T: NvTransport> NvDevice<'a, T> {
    fn domain_rings(&self, id: DomainChannelId) -> Result<DomainRings, NvError> {
        if let crate::DeviceBackend::Gb202(rt) = &self.backend {
            let (qmd, cbuf, qmd_put, cbuf_put) = rt.batch_rings();
            return Ok(DomainRings {
                physical: true, qmd, cbuf, qmd_put, cbuf_put, barrier: rt.graph_barrier_va(id)?,
                last: rt.domain_last_fence(id).unwrap_or(0),
            });
        }
        let d = self.live_domain(id)?;
        Ok(DomainRings {
            physical: false, qmd: d.qmd_ring.va, cbuf: d.cbuf0_ring.va, barrier: d.chan.sem.va + cmd::SEM_OFF_GRAPH_BARRIER,
            qmd_put: d.qmd_put, cbuf_put: d.cbuf0_put, last: d.last_fence,
        })
    }

    /// One fence for the entire batch, including any COPY4 work. A batch that cannot fit even
    /// empty rings is an error. A temporary shortage leaves every ring intact.
    pub fn try_submit_domain_cmds(&mut self, id: DomainChannelId, cmds: &[DomainCmd<'_>]) -> Result<Option<u64>, NvError> {
        if let crate::DeviceBackend::Gb202(rt) = &self.backend {
            for cmd in cmds {
                if let DomainCmd::Dispatch { kernel, .. } = cmd { rt.check_domain_program(id, kernel)?; }
            }
        }
        let batch = DomainBatch::encode(self.domain_rings(id)?, cmds)?;
        self.try_submit_staged(id, &batch, || Ok(()))
    }

    fn try_submit_staged(&mut self, id: DomainChannelId, batch: &DomainBatch, stage: impl FnOnce() -> Result<(), NvError>) -> Result<Option<u64>, NvError> {
        if self.domain_fault_va(id).is_some() {
            return Err(NvError::Mmu("the domain's channel stopped on a GPU MMU fault"));
        }
        let rings = self.domain_rings(id)?;
        let wraps = batch.qat < rings.qmd_put || batch.cat < rings.cbuf_put;
        if rings != batch.rings || (!rings.physical && wraps && self.domain_completed_fence(id)? < rings.last) {
            return Ok(None);
        }
        let mut prefix = PushBuf::new();
        if batch.local != 0 {
            let layout = crate::LocalLayout::new(batch.local, self.info.sm_count, rings.physical)?;
            if self.domain_local(id)?.is_some_and(|s| s.layout.stride < layout.stride)
                && self.domain_completed_fence(id)? < rings.last { return Ok(None) }
            self.ensure_domain_local(id, batch.local)?.bind(&mut prefix);
        }
        if let crate::DeviceBackend::Gb202(rt) = &mut self.backend {
            return rt.try_compute_batch(Some(id), &batch.pb, &batch.copies, prefix,
                batch.qat, &batch.qmds, batch.cat, &batch.banks, stage);
        }
        let methods = if prefix.words.is_empty() { &batch.pb.words } else {
            prefix.words.extend_from_slice(&batch.pb.words);
            &prefix.words
        };
        if batch.push == Ring::Push3d && !self.domain_has_3d(id) { return Err(crate::NO_3D) }
        self.try_submit_runs_with(id, batch.push, &[methods], |dom| {
            stage()?;
            if !batch.banks.is_empty() {
                dom.cbuf0_ring.buf.write(batch.cat, &batch.banks)?;
                dom.cbuf0_put = batch.cat + batch.banks.len();
            }
            if !batch.qmds.is_empty() {
                dom.qmd_ring.buf.write(batch.qat, &batch.qmds)?;
                dom.qmd_put = batch.qat + batch.qmds.len();
            }
            Ok(())
        })
    }

    fn pin_private(&mut self, id: DomainChannelId, pages: Arc<DomainPages<'a, T>>, writable: bool) -> Result<GpuPtr, NvError> {
        if let crate::DeviceBackend::Gb202(rt) = &mut self.backend {
            return rt.pin_private(id, pages, writable);
        }
        let key = self.mock_mut()?.next_pinned_key();
        self.domain_mut(id)?.private_pinned.insert(key, pages);
        let mapped = self.map_domain_pinned_rw(id, PinnedId(key), writable);
        if mapped.is_err() { self.domain_mut(id)?.private_pinned.remove(&key); }
        mapped
    }
}

// Mock VM pages are private to the domain. Physical DMA uses the shared VAS.
// The channel retains the allocation even after the worker drops its reference.
pub(crate) struct DomainPages<'a, T: NvTransport> {
    pub(super) buf: DmaChunks<'a, T>,
    pub(super) align: u64,
}

impl<'a, T: NvTransport> DomainPages<'a, T> {
    fn new(tx: &'a T, len: u64, align: u64) -> Result<Arc<Self>, GpuError> {
        let buf = DmaChunks::contiguous(tx, len.try_into().map_err(|_| GpuError::OutOfMemory)?).map_err(gpu_error)?;
        Ok(Arc::new(Self { buf, align }))
    }

    fn host_pages(&self) -> HostPages {
        let [buf] = self.buf.buffers() else { unreachable!("host-visible pages require one CPU and bus span") };
        HostPages { kva: buf.cpu_address() as u64, bus: buf.dma(), len: buf.len() as u64 }
    }

    fn read(&self, off: u64, dst: &mut [u8]) -> Result<(), NvError> {
        self.buf.read(off as usize, dst)
    }

    fn write(&self, off: u64, src: &[u8]) -> Result<(), NvError> {
        self.buf.write(off as usize, src)
    }
}

pub(crate) fn gpu_error(err: NvError) -> GpuError {
    match err {
        NvError::DmaOutOfMemory | NvError::VramOutOfMemory => GpuError::OutOfMemory,
        NvError::SassCompile(msg) => GpuError::ShaderError(msg),
        NvError::InvalidArg(_) => GpuError::OutOfBounds,
        NvError::GspTimeout(_) => GpuError::ContextLost(Fault::Timeout),
        _ => GpuError::ContextLost(Fault::Lost),
    }
}

const PAGE: u64 = 4096;

struct Heap {
    base: GpuPtr,
    blocks: VramAllocator,
}

struct Allocation<'a, T: NvTransport> {
    va: u64,
    len: u64,
    charge: u64,
    host: Option<Arc<DomainPages<'a, T>>>,
}

/// Construct and destroy on a GPU worker. The only paths that perform RM RPCs
/// are channel setup (including the first color target or pipeline) and teardown.
/// Queue operations use try_lock throughout.
pub struct NvGpuContext<'a, T: NvTransport> {
    device: Arc<Mutex<NvDevice<'a, T>>>,
    tx: &'a T,
    id: DomainChannelId,
    caps: GpuCaps,
    physical: bool,
    spill_charge: u64,
    budget: Budget,
    heaps: Vec<Heap>,
    kernels: Vec<NvKernel>,
    programs: Vec<DrawProgram>,
    next_mem: u32,
    memory: BTreeMap<u32, Allocation<'a, T>>,
    pending: BTreeMap<u64, Vec<Allocation<'a, T>>>,
    idle_host: BTreeMap<(u64, u64), Vec<Allocation<'a, T>>>,
    staging: Arc<DomainPages<'a, T>>,
    staging_va: u64,
    staging_put: u64,
    staging_fence: u64,
    texture_pool: Option<TexturePool<'a, T>>,
    submitted: u64,
    progress: Progress,
    // Physical backing, including the reserved heap, code and private DMA.
    owned: u64,
    released: bool,
}

// SAFETY: the raw pointers are coherent DMA from a Send + Sync transport.
// One worker owns all CPU access to this context's private pages. All shared
// device state (including the other DMA owners) is accessed under its mutex.
unsafe impl<T: NvTransport> Send for NvGpuContext<'_, T> {}

// SAFETY: this factory holds only a weak reference to the shared device.
// The GSP transport, channel and FB allocator, teardown and quarantined
// owners are each serialized. No raw DMA access is exposed to its callers.
unsafe impl<T: NvTransport> Send for NvGuestFactory<'_, T> {}
// SAFETY: concurrent opens receive separate transport allocations and RM
// handles. Shared immutable boot metadata contains no CPU buffer pointers.
unsafe impl<T: NvTransport> Sync for NvGuestFactory<'_, T> {}
// SAFETY: the single guest worker owns the queue's coherent DMA. Guest
// imports use Send accessors, and shared device access is as above.
unsafe impl<T: NvTransport> Send for NvGuestContext<'_, T> {}

trait Bindings {
    fn base_va(&self, mem: MemId, off: u64, len: u64) -> Result<u64, GpuError>;
    fn programs(&self) -> &[DrawProgram];
    fn texture_table(&self) -> Option<(GpuPtr, bool)>;

    fn color_target(&self, target: Target) -> Result<Surface3d, GpuError> {
        let format = match target.format {
            ImageFormat::Rgba8 => SurfaceFormat::Rgba8,
            ImageFormat::Bgra8 => SurfaceFormat::Bgra8,
            ImageFormat::Rgba16F => SurfaceFormat::Rgba16F,
            ImageFormat::D32F => return Err(GpuError::Unsupported),
        };
        if target.samples != Samples::One { return Err(GpuError::Unsupported) }
        let allocation = self.base_va(target.mem, target.offset, target.byte_len()?)?;
        let ptr = GpuPtr(allocation + target.offset);
        if ptr.0 % u64::from(PITCH_TARGET_ALIGN) != 0 || target.row_pitch % PITCH_TARGET_ALIGN != 0 {
            return Err(GpuError::InvalidAlignment)
        }
        let mut color = Surface3d::color(ptr, target.width, target.height, format).map_err(gpu_error)?;
        color.pitch = target.row_pitch;
        Ok(color)
    }

    fn copy_rows(&self, image: Target, rect: [u32; 4], buf: MemId, off: u64, pitch: u32, to_image: bool)
        -> Result<DomainCmd<'static>, GpuError> {
        let region = image.copy_region(rect, pitch)?;
        region.check_buffer(buf, off)?;
        let iv = self.base_va(image.mem, image.offset, image.byte_len()?)?;
        let bv = self.base_va(buf, off, region.buffer_bytes)?;
        let surface = (GpuPtr(iv + region.image_offset), image.row_pitch);
        let buffer = (GpuPtr(bv + off), pitch);
        let ((src, src_pitch), (dst, dst_pitch)) = if to_image { (buffer, surface) } else { (surface, buffer) };
        Ok(DomainCmd::Copy2d { src, src_pitch, dst, dst_pitch, width_bytes: region.width_bytes, height: rect[3] })
    }

    fn copy_image(&self, src: Target, dst: Target, region: ImageRegion) -> Result<DomainCmd<'static>, GpuError> {
        region.check(&src, &dst, ImageOp::Copy)?;
        let [from, to] = region.rects();
        let (a, b) = (src.copy_region(from, src.row_pitch)?, dst.copy_region(to, dst.row_pitch)?);
        Ok(DomainCmd::Copy2d {
            src: GpuPtr(self.base_va(src.mem, src.offset, src.byte_len()?)? + a.image_offset), src_pitch: src.row_pitch,
            dst: GpuPtr(self.base_va(dst.mem, dst.offset, dst.byte_len()?)? + b.image_offset), dst_pitch: dst.row_pitch,
            width_bytes: a.width_bytes, height: from[3],
        })
    }

    fn resolve_draw<'b>(&'b self, draw: &Cmd<'b>, writes: &mut TextureWrites, rebase: bool) -> Result<DomainDraw<'b>, GpuError> {
        let Cmd::Draw { prog, vertex, index, state, params, textures, count, instances, first, base_vertex, first_instance } = *draw
            else { return Err(GpuError::Unsupported) };
        let program = self.programs().get(prog.0.wrapping_sub(1) as usize).ok_or(GpuError::InvalidHandle)?;
        let [x, y, w, h, near, far] = state.viewport;
        if (base_vertex != 0 && (!rebase || index.is_none())) || !state.front_ccw || state.depth_test || state.depth_write
            || state.samples != Samples::One || state.alpha_to_coverage || near != 0. || far != 1. || (first_instance != 0 && program.reads_instance_id) {
            return Err(GpuError::Unsupported)
        }
        let top = if h < 0. { y + h } else { y };
        if [x, top, w, h.abs()].iter().any(|v| !(0.0..=65535.0).contains(v)) || w == 0. || h == 0.
            || params.len() != program.cbuf0_bytes as usize || textures.len() != program.texture_count as usize
            || first.checked_add(count.saturating_sub(1)).is_none()
            || first_instance.checked_add(instances.saturating_sub(1)).is_none() {
            return Err(GpuError::OutOfBounds)
        }
        let raster = RasterState {
            viewport: [x, y, w, h], scissor: Some(state.scissor),
            cull: match state.cull {
                Cull::None => eng3d::Cull::None,
                Cull::Front => eng3d::Cull::Front,
                Cull::Back => eng3d::Cull::Back,
            },
            depth_test: false, depth_write: false, depth_func: eng3d::Compare::Less,
            blend: match state.blend {
                Blend::Replace => None,
                Blend::Over => Some(eng3d::Blend::PREMUL_OVER),
                Blend::Add => Some(eng3d::Blend::ADD),
                Blend::Max => Some(eng3d::Blend::MAX),
            },
            color_mask: 0xf,
        };
        let index = if let Some(binding) = index {
            let size = binding.ty.byte_len();
            if binding.offset % size != 0 { return Err(GpuError::InvalidAlignment) }
            let len = (u64::from(first) + u64::from(count)) * size;
            let va = self.base_va(binding.mem, binding.offset, len)?;
            Some((GpuPtr(va + binding.offset), len, binding.ty == IndexType::U32))
        } else { None };
        let mut streams = [VertexStream { ptr: GpuPtr(0), len: 0, stride: 0, per_instance: false }; 2];
        let mut n = 0;
        for (i, words) in program.words.into_iter().enumerate() {
            if words == 0 { continue }
            let bind = vertex.get(n).ok_or(GpuError::InvalidHandle)?;
            if bind.stride > eng3d::NVCE97_VERTEX_STREAM_MAX_STRIDE { return Err(GpuError::Unsupported) }
            // Indexed fetches use the exact stream limit, never the whole allocation.
            let (start, records) = if i == 1 { (first_instance, instances) }
                else if index.is_some() { (0, 1) } else { (first, count) };
            bind.check_range(start, records, words * 4)?;
            let ptr = GpuPtr(self.base_va(bind.mem, bind.offset, bind.len)? + bind.offset);
            streams[n] = VertexStream { ptr, len: bind.len, stride: bind.stride, per_instance: i == 1 };
            n += 1;
        }
        if vertex.len() != n { return Err(GpuError::InvalidHandle) }
        let first_texture = writes.len();
        let mut bind_pool = None;
        if !textures.is_empty() && count != 0 && instances != 0 {
            let (va, bound) = self.texture_table().ok_or(GpuError::InvalidHandle)?;
            if first_texture == 0 && !bound { bind_pool = Some(va); }
            for tex in textures {
                let va = self.base_va(tex.mem, tex.offset, tex.target().byte_len()?)?;
                writes.push(tex, GpuPtr(va + tex.offset))?;
            }
        }
        Ok(DomainDraw { program, params, textures, first_texture, bind_pool, raster, streams,
            index, first, count, first_instance, instances })
    }
}

impl<T: NvTransport> Bindings for NvGpuContext<'_, T> {
    fn base_va(&self, mem: MemId, off: u64, len: u64) -> Result<u64, GpuError> {
        Ok(self.range(mem, off, len)?.va)
    }
    fn programs(&self) -> &[DrawProgram] { &self.programs }
    fn texture_table(&self) -> Option<(GpuPtr, bool)> {
        self.texture_pool.as_ref().map(|pool| (pool.va, pool.bound))
    }
}

impl<'a, T: NvTransport> NvGpuContext<'a, T> {
    /// Reserve whole pages up to the requested budget. Live device blocks,
    /// resident code and retained host pages consume that budget. Teardown
    /// counts the actual backing, including the staging window and unused VRAM.
    pub fn new(device: Arc<Mutex<NvDevice<'a, T>>>, vram_budget_bytes: u64) -> Result<Self, GpuError> {
        let cap = vram_budget_bytes / PAGE * PAGE;
        if cap == 0 { return Err(GpuError::BudgetExceeded) }
        let (tx, staging_bytes, physical) = {
            let d = device.lock().unwrap();
            if cap > d.free_vram_bytes() { return Err(GpuError::OutOfMemory) }
            (d.tx, d.config().staging_bytes.max(MAX_UPDATE_BYTES), matches!(d.backend, crate::DeviceBackend::Gb202(_)))
        };
        let len = staging_bytes.checked_next_multiple_of(PAGE as usize).ok_or(GpuError::OutOfMemory)?;
        let staging = Arc::new(DomainPages { buf: DmaChunks::staging(tx, len).map_err(gpu_error)?, align: PAGE });
        // The first submit checks the binding fence without entering a wait.
        let (id, _) = device.lock().unwrap().issue_domain_channel().map_err(gpu_error)?;
        let mut ctx = Self {
            device, tx, id, physical, spill_charge: 0, caps: GpuCaps {
                family: GpuFamily::Nv, image_alignment: u64::from(PITCH_TARGET_ALIGN), max_draw_bytes: DOMAIN_CBUF0_RING_BYTES as u32,
                // RGBA16F is encoded but unproven on hardware.
                images: ImageCaps::default(), ..GpuCaps::default()
            },
            budget: Budget { cap, used: 0 }, heaps: Vec::new(), kernels: Vec::new(), programs: Vec::new(),
            next_mem: 1, memory: BTreeMap::new(), pending: BTreeMap::new(), idle_host: BTreeMap::new(),
            staging, staging_va: 0, staging_put: 0, staging_fence: 0, texture_pool: None, submitted: 0,
            progress: Progress { done: 0, fault: None }, owned: 0, released: false,
        };
        ctx.staging_va = ctx.device.lock().unwrap().pin_private(id, ctx.staging.clone(), false).map_err(gpu_error)?.0;
        ctx.owned = ctx.staging.buf.len as u64;
        // Decompose a non-power-of-two budget without charging a larger buddy.
        let mut left = cap;
        while left > 0 {
            let size = 1 << (63 - left.leading_zeros());
            let base = ctx.map_vram(size, &[], true)?;
            ctx.heaps.push(Heap { base, blocks: VramAllocator::new(size) });
            ctx.owned += size;
            left -= size;
        }
        Ok(ctx)
    }

    pub fn domain_id(&self) -> DomainChannelId { self.id }

    // BAR1 writes need no channel 0 submission or fence. Scrub all padding
    // before installing the first PTE, including the tail of read-only code.
    fn map_vram(&self, bytes: u64, data: &[u8], writable: bool) -> Result<GpuPtr, GpuError> {
        if self.physical {
            let mut d = self.device.lock().unwrap();
            let ptr = d.alloc_vram(bytes, PAGE).map_err(gpu_error)?;
            // BAR1 is not mapped here. Finish COPY4 initialization before
            // changing the heap PTEs to read-only for a program image.
            let init = (|| {
                let count = u32::try_from(bytes / 4).map_err(|_| NvError::VramOutOfMemory)?;
                let f = d.memset32(ptr, 0, count)?;
                let timeout = d.config().rpc_timeout_ms;
                if data.is_empty() { d.wait_fence(f, timeout)?; } else { d.dma_h2d(ptr, data)?; }
                d.map_domain_vram(self.id, ptr, bytes, writable)
            })();
            if let Err(e) = init {
                if d.completed_fence() >= d.last_fence() { let _ = d.free_vram(ptr); }
                return Err(gpu_error(e))
            }
            return Ok(ptr)
        }
        let (ptr, offset) = {
            let mut d = self.device.lock().unwrap();
            let ptr = d.alloc_vram(bytes, PAGE).map_err(gpu_error)?;
            (ptr, d.bar1_offset(ptr).expect("a live VRAM block"))
        };
        let init = || -> Result<(), NvError> {
            if !data.is_empty() { self.tx.bar1_write(offset, data)?; }
            let mut at = data.len() as u64;
            const ZERO: [u8; 4096] = [0; 4096];
            while at < bytes {
                let n = (bytes - at).min(PAGE);
                self.tx.bar1_write(offset + at, &ZERO[..n as usize])?;
                at += n;
            }
            fence(Ordering::SeqCst);
            self.device.lock().unwrap().map_domain_vram(self.id, ptr, bytes, writable)
        };
        if let Err(e) = init() {
            self.device.lock().unwrap().free_vram(ptr).expect("unmapped private VRAM");
            return Err(gpu_error(e))
        }
        Ok(ptr)
    }

    fn check_live(&self) -> Result<(), GpuError> {
        if let Some(fault) = self.progress.fault { return Err(GpuError::ContextLost(fault)) }
        Ok(())
    }

    fn check_budget(&self, bytes: u64) -> Result<(), GpuError> {
        if bytes > self.budget.cap - self.budget.used { return Err(GpuError::BudgetExceeded) }
        Ok(())
    }

    fn range(&self, mem: MemId, off: u64, len: u64) -> Result<&Allocation<'a, T>, GpuError> {
        let buf = self.memory.get(&mem.0).ok_or(GpuError::InvalidHandle)?;
        if off > buf.len || len > buf.len - off { return Err(GpuError::OutOfBounds) }
        Ok(buf)
    }

    fn retire(&mut self) {
        while self.pending.first_key_value().is_some_and(|(&after, _)| after <= self.progress.done) {
            for buf in self.pending.pop_first().unwrap().1 {
                // Pinned pages stay mapped and charged until channel release.
                if let Some(pages) = &buf.host {
                    self.idle_host.entry((buf.charge, pages.align)).or_default().push(buf);
                    continue
                }
                let heap = self.heaps.iter_mut().find(|h| (h.base.0..h.base.0 + h.blocks.size()).contains(&buf.va)).unwrap();
                assert!(heap.blocks.free(buf.va - heap.base.0));
                self.budget.used -= buf.charge;
            }
        }
        if self.staging_fence <= self.progress.done { self.staging_put = 0; }
    }

    fn release(&mut self) -> Teardown {
        if self.released { return Teardown::default() }
        self.released = true;
        let mut d = self.device.lock().unwrap_or_else(|e| e.into_inner());
        if (self.physical && d.drain_domain_channel(self.id).is_err()) || d.release_domain_channel(self.id).is_err() {
            // RM still owns the channel. Its page references and the global
            // allocator's live VRAM blocks survive up to device shutdown.
            return Teardown { reclaimed_bytes: 0, quarantined_bytes: self.owned }
        }
        let mut report = Teardown { reclaimed_bytes: self.owned, quarantined_bytes: 0 };
        let mut give_back = |ptr, bytes| {
            if d.free_vram(ptr).is_err() {
                report.reclaimed_bytes -= bytes;
                report.quarantined_bytes += bytes;
            }
        };
        for h in &self.heaps { give_back(h.base, h.blocks.size()); }
        for k in &self.kernels { give_back(k.program_va, (k.code_len as u64).max(PAGE).next_power_of_two()); }
        for p in &self.programs { give_back(p.vertex.addr, p.allocation); }
        report
    }
}

impl<T: NvTransport> Drop for NvGpuContext<'_, T> {
    fn drop(&mut self) {
        let report = self.release();
        if report.quarantined_bytes != 0 {
            eprintln!("GPU context dropped with {} bytes quarantined", report.quarantined_bytes);
        }
    }
}

impl<T: NvTransport> GpuContext for NvGpuContext<'_, T> {
    fn caps(&self) -> &GpuCaps { &self.caps }

    fn budget(&self) -> Budget { self.budget }

    fn alloc(&mut self, len: u64, align: u64, place: Placement) -> Result<GpuMem, GpuError> {
        self.check_live()?;
        if len == 0 { return Err(GpuError::OutOfBounds) }
        if !align.is_power_of_two() { return Err(GpuError::InvalidAlignment) }
        let id = MemId(self.next_mem);
        let next = self.next_mem.checked_add(1).ok_or(GpuError::OutOfMemory)?;
        let (va, charge, host) = match place {
            Placement::Device => {
                let charge = len.max(align).max(PAGE).checked_next_power_of_two().ok_or(GpuError::BudgetExceeded)?;
                self.check_budget(charge)?;
                // Use the smallest suitable region first to preserve larger buddies.
                let va = self.heaps.iter_mut().rev().find_map(|h| h.blocks.alloc(charge, align).map(|off| h.base.0 + off))
                    .ok_or(GpuError::OutOfMemory)?;
                (va, charge, None)
            }
            Placement::HostVisible => {
                let charge = len.checked_next_multiple_of(PAGE).ok_or(GpuError::BudgetExceeded)?;
                let align = align.max(PAGE);
                if let Some(buf) = self.idle_host.get_mut(&(charge, align)).and_then(Vec::pop) {
                    let pages = buf.host.unwrap();
                    pages.buf.zero(pages.buf.len).map_err(gpu_error)?;
                    (buf.va, 0, Some(pages))
                } else {
                    self.check_budget(charge)?;
                    // HostPages exposes a single CPU address and a single bus address.
                    if self.physical && charge > MAX_CONTIGUOUS_DMA_BYTES as u64 { return Err(GpuError::OutOfMemory); }
                    let pages = DomainPages::new(self.tx, charge, align)?;
                    let va = self.device.lock().unwrap().pin_private(self.id, pages.clone(), true).map_err(gpu_error)?;
                    self.owned += charge;
                    (va.0, charge, Some(pages))
                }
            }
        };
        let info = GpuMem { id, va, len, host: host.as_ref().map(|p| p.host_pages()) };
        self.budget.used += charge;
        let charge = host.as_ref().map_or(charge, |p| p.buf.len as u64);
        self.memory.insert(id.0, Allocation { va, len, charge, host });
        self.next_mem = next;
        Ok(info)
    }

    fn free(&mut self, mem: MemId, after: u64) {
        if let Some(buf) = self.memory.remove(&mem.0) {
            self.pending.entry(after).or_default().push(buf);
            // An idle worker has no more fence polls scheduled. Reuse an
            // already retired device block inside this domain immediately.
            if after <= self.progress.done { self.retire(); }
        }
    }

    fn read_host(&self, mem: MemId, off: u64, dst: &mut [u8]) -> Result<(), GpuError> {
        self.check_live()?;
        let buf = self.range(mem, off, dst.len() as u64)?;
        buf.host.as_ref().ok_or(GpuError::Unsupported)?.read(off, dst).map_err(gpu_error)
    }

    fn write_host(&mut self, mem: MemId, off: u64, data: &[u8]) -> Result<(), GpuError> {
        self.check_live()?;
        let buf = self.range(mem, off, data.len() as u64)?;
        buf.host.as_ref().ok_or(GpuError::Unsupported)?.write(off, data).map_err(gpu_error)
    }

    fn load_kernel(&mut self, k: &NativeKernel) -> Result<KernelId, GpuError> {
        self.check_live()?;
        let desc = kernel_desc(k, self.physical)?;
        let code_len = k.code.len();
        let size = (code_len as u64).max(PAGE).next_power_of_two();
        self.check_budget(size)?;
        let id = KernelId(u32::try_from(self.kernels.len() + 1).map_err(|_| GpuError::OutOfMemory)?);
        self.kernels.try_reserve(1).map_err(|_| GpuError::OutOfMemory)?;
        if desc.local_mem_bytes != 0 {
            let mut d = self.device.lock().unwrap();
            let layout = crate::LocalLayout::new(desc.local_mem_bytes, d.info.sm_count, self.physical).map_err(gpu_error)?;
            let charge = layout.bytes.next_power_of_two();
            let extra = charge.saturating_sub(self.spill_charge);
            self.check_budget(size + extra)?;
            if d.domain_local(self.id).map_err(gpu_error)?.is_some_and(|s| s.layout.stride < layout.stride) {
                d.drain_domain_channel(self.id).map_err(gpu_error)?;
            }
            d.ensure_domain_local(self.id, desc.local_mem_bytes).map_err(gpu_error)?;
            self.spill_charge += extra;
            self.budget.used += extra;
            self.owned += extra;
        }
        let program_va = self.map_vram(size, &k.code, false)?;
        self.kernels.push(NvKernel { program_va, code_len, desc });
        self.owned += size;
        self.budget.used += size;
        Ok(id)
    }

    fn prepare_graphics(&mut self) -> Result<(), GpuError> {
        self.check_live()?;
        let mut device = self.device.lock().map_err(|_| GpuError::ContextLost(Fault::Lost))?;
        if device.info().threed_class.is_none() { return Err(GpuError::Unsupported) }
        device.ensure_domain_3d(self.id).map_err(gpu_error)
    }

    fn load_draw(&mut self, d: &NativeDraw) -> Result<DrawProgId, GpuError> {
        self.check_live()?;
        let mut program = DrawProgram::decode(d, self.caps.max_draw_bytes)?;
        let size = program.allocation;
        self.check_budget(size)?;
        let id = DrawProgId(u32::try_from(self.programs.len() + 1).map_err(|_| GpuError::OutOfMemory)?);
        self.programs.try_reserve(1).map_err(|_| GpuError::OutOfMemory)?;
        self.prepare_graphics()?;
        if program.texture_count != 0 && self.texture_pool.is_none() {
            // Like staging, this coherent ring is host-owned and read-only in the domain.
            let pages = DomainPages::new(self.tx, DOMAIN_TEXTURE_POOL_BYTES as u64, PAGE)?;
            let va = self.device.lock().map_err(|_| GpuError::ContextLost(Fault::Lost))?
                .pin_private(self.id, pages.clone(), false).map_err(gpu_error)?;
            self.owned += pages.buf.len as u64;
            self.texture_pool = Some(TexturePool { pages, va, bound: false });
        }
        let addr = self.map_vram(size, &d.code, false)?;
        program.relocate(addr);
        self.programs.push(program);
        self.owned += size;
        self.budget.used += size;
        Ok(id)
    }

    fn try_submit(&mut self, cmds: &[Cmd<'_>]) -> Result<Option<u64>, GpuError> {
        self.check_live()?;
        let mut resolved = Vec::new();
        let mut updates = Vec::new();
        let mut textures = TextureWrites::default();
        let mut staged = 0u64;
        let mut in_pass = false;
        for cmd in cmds {
            if in_pass && !matches!(cmd, Cmd::Draw { .. } | Cmd::EndPass | Cmd::Barrier) {
                return Err(GpuError::Unsupported)
            }
            let op = match *cmd {
                Cmd::Copy { src, src_off, dst, dst_off, len } => {
                    if len == 0 || (src == dst && src_off.abs_diff(dst_off) < len) { return Err(GpuError::OutOfBounds) }
                    let src = GpuPtr(self.range(src, src_off, len)?.va + src_off);
                    let dst = GpuPtr(self.range(dst, dst_off, len)?.va + dst_off);
                    DomainCmd::Copy { src, dst, bytes: len }
                }
                Cmd::Fill { dst, off, len, word } => {
                    if len == 0 { return Err(GpuError::OutOfBounds) }
                    if (off | len) % 4 != 0 { return Err(GpuError::InvalidAlignment) }
                    let dst = GpuPtr(self.range(dst, off, len)?.va + off);
                    let count = u32::try_from(len / 4).map_err(|_| GpuError::OutOfBounds)?;
                    DomainCmd::Fill { dst, word, count }
                }
                Cmd::Write { dst, off, data } => {
                    if data.is_empty() || data.len() > MAX_UPDATE_BYTES { return Err(GpuError::OutOfBounds) }
                    let bytes = data.len() as u64;
                    if (off | bytes) % 4 != 0 { return Err(GpuError::InvalidAlignment) }
                    let dst = GpuPtr(self.range(dst, off, bytes)?.va + off);
                    let at = self.staging_put + staged;
                    updates.push((at, data));
                    staged += bytes;
                    DomainCmd::Copy { src: GpuPtr(self.staging_va + at), dst, bytes }
                }
                Cmd::Dispatch { kernel, params, groups } => {
                    let k = self.kernels.get(kernel.0.wrapping_sub(1) as usize).ok_or(GpuError::InvalidHandle)?;
                    if params.len() != k.desc.param_size as usize || groups.iter().zip(self.caps.max_groups).any(|(&n, max)| n > max) {
                        return Err(GpuError::OutOfBounds)
                    }
                    if groups.contains(&0) { continue }
                    DomainCmd::Dispatch { kernel: k, grid: groups, params }
                }
                Cmd::Barrier => DomainCmd::Barrier,
                Cmd::BeginPass { color, depth, clear, resolve } => {
                    // This class can only attach block-linear depth surfaces.
                    if resolve.is_some() || depth.is_some() || clear.depth.is_some() { return Err(GpuError::Unsupported) }
                    in_pass = true;
                    DomainCmd::BeginPass { color: self.color_target(color)?, clear: clear.color }
                }
                Cmd::Draw { count, instances, .. } => {
                    if !in_pass { return Err(GpuError::Unsupported) }
                    let draw = self.resolve_draw(cmd, &mut textures, false)?;
                    if count == 0 || instances == 0 { continue }
                    DomainCmd::Draw(draw)
                }
                Cmd::EndPass => {
                    if !in_pass { return Err(GpuError::Unsupported) }
                    in_pass = false;
                    // Wait for raster writes before a following CE readback.
                    DomainCmd::Barrier
                }
                Cmd::ImageToBuffer { src, rect, dst, dst_off, row_pitch } => {
                    self.copy_rows(src, rect, dst, dst_off, row_pitch, false)?
                }
                Cmd::BufferToImage { src, src_off, row_pitch, dst, rect } => {
                    self.copy_rows(dst, rect, src, src_off, row_pitch, true)?
                }
                Cmd::ImageToImage { src, dst, op: ImageOp::Copy, region } => self.copy_image(src, dst, region)?,
                // Resolves and scaled blits need a shader, and `caps` reports neither.
                Cmd::ImageToImage { .. } => return Err(GpuError::Unsupported),
            };
            // Even the shortest method sequence (a launch) takes four words.
            if resolved.len() >= (DOMAIN_3D_PUSHBUF_BYTES / 4 - FENCE_TAIL_WORDS) / 4 {
                return Err(GpuError::OutOfBounds)
            }
            resolved.push(op);
        }
        if in_pass { return Err(GpuError::Unsupported) }
        if staged > self.staging.buf.len as u64 { return Err(GpuError::OutOfBounds) }
        let rings = match self.device.try_lock() {
            Ok(d) => d.domain_rings(self.id).map_err(gpu_error)?,
            Err(TryLockError::WouldBlock) => return Ok(None),
            Err(TryLockError::Poisoned(_)) => return Err(GpuError::ContextLost(Fault::Lost)),
        };
        let batch = DomainBatch::encode(rings, &resolved).map_err(gpu_error)?;
        let mut d = match self.device.try_lock() {
            Ok(d) => d,
            Err(TryLockError::WouldBlock) => return Ok(None),
            Err(TryLockError::Poisoned(_)) => return Err(GpuError::ContextLost(Fault::Lost)),
        };
        d.poll_events().map_err(gpu_error)?;
        if let Some(va) = d.domain_fault_va(self.id) {
            self.progress.fault = Some(Fault::Mmu { va });
            return Err(GpuError::ContextLost(Fault::Mmu { va }))
        }
        if self.submitted == 0 && d.domain_completed_fence(self.id).map_err(gpu_error)? < rings.last {
            return Ok(None)
        }
        if self.staging_put + staged > self.staging.buf.len as u64 { return Ok(None) }
        let pool = self.texture_pool.as_mut().filter(|_| !textures.headers.is_empty());
        let seq = d.try_submit_staged(self.id, &batch, || {
            for (at, data) in updates { self.staging.write(at, data)?; }
            if let Some(pool) = &pool {
                let first = batch.cat / 4;
                pool.pages.write((first * TIC_BYTES) as u64, &textures.headers)?;
                pool.pages.write((TSC_OFFSET + first * TSC_BYTES) as u64, &textures.samplers)?;
            }
            Ok(())
        }).map_err(gpu_error)?;
        if let Some(f) = seq {
            self.submitted = f;
            if let Some(pool) = pool { pool.bound = true; }
            if staged != 0 {
                self.staging_put += staged;
                self.staging_fence = f;
            }
        }
        Ok(seq)
    }

    fn poll(&mut self) -> Progress {
        if self.progress.fault.is_some() { return self.progress }
        let mut d = match self.device.try_lock() {
            Ok(d) => d,
            Err(TryLockError::WouldBlock) => return self.progress,
            Err(TryLockError::Poisoned(_)) => {
                self.progress.fault = Some(Fault::Lost);
                return self.progress
            }
        };
        let done = d.poll_events().and_then(|_| d.domain_completed_fence(self.id));
        if let Some(va) = d.domain_fault_va(self.id) {
            self.progress.fault = Some(Fault::Mmu { va });
        } else if let Ok(done) = done {
            fence(Ordering::Acquire);
            self.progress.done = self.progress.done.max(done.min(self.submitted));
        } else {
            self.progress.fault = Some(Fault::Lost);
        }
        drop(d);
        self.retire();
        self.progress
    }

    fn destroy(mut self: Box<Self>) -> Teardown { self.release() }
}

#[cfg(all(test, feature = "mock-hw"))]
mod tests {
    use super::*;
    use crate::{NvConfig, SimNvTransport, H_CLIENT};
    use crate::pushbuf::USERD_GP_GET;

    #[test]
    fn domain_launch_checks_every_ring_before_writing() {
        let tx = SimNvTransport::default();
        let mut d = NvDevice::probe_and_boot_with(&tx, None, NvConfig::mock()).unwrap();
        let id = d.create_domain_channel().unwrap();
        let kernel = d.upload_sass(&launch::canary_sass(0xBEEF).unwrap()).unwrap();
        let dst = d.alloc_vram(PAGE, PAGE).unwrap();
        d.map_domain_vram(id, kernel.program_va, PAGE, false).unwrap();
        d.map_domain_vram(id, dst, PAGE, true).unwrap();
        d.ensure_domain_3d(id).unwrap();
        let params = dst.0.to_le_bytes();
        let mixed = [
            DomainCmd::BeginPass {
                color: Surface3d::color(dst, 8, 8, SurfaceFormat::Bgra8).unwrap(),
                clear: Some([1.0, 0.0, 0.0, 1.0]),
            },
            DomainCmd::Barrier,
            DomainCmd::Dispatch { kernel: &kernel, grid: [1; 3], params: &params },
        ];
        let waits = d.fence_waits();
        let snapshot = |d: &NvDevice<SimNvTransport>| {
            let dom = d.domain(id).unwrap();
            let gfx = dom.threed.as_ref().unwrap();
            let bytes = [&dom.chan.gpfifo, &dom.chan.pb, &gfx.ring, &dom.qmd_ring, &dom.cbuf0_ring].map(|b| {
                let mut data = vec![0; b.buf.len()];
                b.buf.read(0, &mut data).unwrap();
                data
            });
            (bytes, dom.chan.gp_put, dom.chan.pb_put, gfx.put, dom.qmd_put, dom.cbuf0_put,
                dom.next_fence, dom.last_fence, tx.with_hw(|hw, _| hw.stats.doorbells))
        };
        let dom = d.domain_mut(id).unwrap();
        let (put, get) = (dom.chan.pb_put, dom.chan.gp_get());
        let gfx_put = dom.threed.as_ref().unwrap().put;
        dom.chan.sem.buf.write_u64(0, 0).unwrap();
        for ring in [None, Some(Ring::Push), Some(Ring::Push3d), Some(Ring::Qmd), Some(Ring::Cbuf0)] {
            let dom = d.domain_mut(id).unwrap();
            let stalled = (dom.chan.gp_put + 1) % dom.chan.entries;
            dom.chan.userd.write_u32(USERD_GP_GET, if ring.is_none() { stalled } else { get }).unwrap();
            dom.chan.pb_put = if ring == Some(Ring::Push) { DOMAIN_PUSHBUF_BYTES } else { put };
            dom.threed.as_mut().unwrap().put = if ring == Some(Ring::Push3d) { DOMAIN_3D_PUSHBUF_BYTES } else { gfx_put };
            dom.qmd_put = if ring == Some(Ring::Qmd) { DOMAIN_QMD_RING_BYTES } else { 0 };
            dom.cbuf0_put = if ring == Some(Ring::Cbuf0) { DOMAIN_CBUF0_RING_BYTES } else { 0 };
            let before = snapshot(&d);
            if ring != Some(Ring::Push3d) {
                assert_eq!(d.try_launch_kernel_on(id, &kernel, [1; 3], &params), Ok(None));
            }
            if ring != Some(Ring::Push) {
                assert_eq!(d.try_submit_domain_cmds(id, &mixed), Ok(None));
            }
            assert_eq!(snapshot(&d), before, "busy {ring:?} changed a ring or submitted work");
        }
        let dom = d.domain(id).unwrap();
        dom.chan.sem.buf.write_u64(0, dom.last_fence).unwrap();
        let seq = d.try_launch_kernel_on(id, &kernel, [1; 3], &params).unwrap().unwrap();
        assert_eq!(d.domain_completed_fence(id), Ok(seq));
        let mut word = [0; 4];
        tx.bar1_read(d.bar1_offset(dst).unwrap(), &mut word).unwrap();
        assert_eq!(word, 0xBEEFu32.to_le_bytes());
        assert_eq!(d.try_submit_domain_cmds(id, &mixed), Ok(Some(seq + 1)));
        assert_eq!(d.domain_completed_fence(id), Ok(seq + 1));
        assert_eq!(d.fence_waits(), waits);
        let mut word = [0; 8];
        tx.bar1_read(d.bar1_offset(dst).unwrap(), &mut word).unwrap();
        assert_eq!(word[..4], 0xBEEFu32.to_le_bytes());
        assert_eq!(word[4..], [0, 0, 255, 255]);
        d.release_domain_channel(id).unwrap();
        d.free_vram(dst).unwrap();
        d.free_kernel(kernel).unwrap();
        d.shutdown().unwrap();
        assert_eq!(tx.live_dma_allocs(), 0);
    }

    #[test]
    fn texture_slots_are_private_and_wrap_with_the_constant_bank() {
        let tx = SimNvTransport::default();
        let dev = Arc::new(Mutex::new(NvDevice::probe_and_boot_with(&tx, None, NvConfig::mock()).unwrap()));
        let mut ctx = NvGpuContext::new(dev.clone(), 2 * PAGE).unwrap();
        let id = ctx.domain_id();
        let mem = ctx.alloc(PAGE, PAGE, Placement::Device).unwrap();
        // A single vertex and an EXIT in each stage exercise the rings without rasterizing.
        let mut vs = Sph::vertex();
        for i in 0..4 { vs.mark_vertex_output(isa::ATTR_POSITION + 4 * i).unwrap(); }
        let exit = isa::isa_for(makepad_os_nv_sass::SassArch::Sm120).unwrap()
            .encode_inst(&isa::Inst::new(isa::Opc::Exit), 0, &[]).unwrap().to_bytes();
        let mut code = vec![0; 512];
        for (stage, header) in code.chunks_mut(256).zip([vs, Sph::pixel()]) {
            stage[..SPH_BYTES].copy_from_slice(&header.to_bytes());
            stage[SPH_BYTES..][..16].copy_from_slice(&exit);
        }
        let prog = ctx.load_draw(&NativeDraw {
            code: code.into(),
            meta: DrawMeta::Nv3d {
                vertex_offset: 0, fragment_offset: 256, vertex_registers: 4, fragment_registers: 4,
                geometry_words: 0, instance_words: 0, cbuf0_bytes: DOMAIN_CBUF0_RING_BYTES as u32, texture_count: 2,
            },
        }).unwrap();
        let pool = ctx.texture_pool.as_ref().unwrap();
        for off in [0, TSC_OFFSET as u64] {
            assert!(!dev.lock().unwrap().domain_va_walk(id, pool.va.0 + off).unwrap().3);
        }
        let pages = pool.pages.clone();
        let entry = |off| {
            let mut raw = [0; 32];
            pages.read(off as u64, &mut raw).unwrap();
            tic::entry_words(&raw)
        };
        assert_eq!((entry(0), entry(TSC_OFFSET)), ([0; 8], [0; 8]));
        let color = Target { mem: mem.id, offset: 0, width: 4, height: 4, row_pitch: 128, format: ImageFormat::Rgba8, samples: Samples::One };
        let state = DrawState {
            viewport: [0., 0., 4., 4., 0., 1.], scissor: [0, 0, 4, 4], cull: Cull::None,
            front_ccw: true, depth_test: false, depth_write: false, depth_compare: CompareOp::Less, blend: Blend::Replace,
            samples: Samples::One, alpha_to_coverage: false,
        };
        let tex = TextureBind {
            mem: mem.id, offset: 512, width: 3, height: 2, row_pitch: 32, format: ImageFormat::Rgba8,
            sampler: SamplerCreateInfo { mag_filter: FilterMode::Linear, min_filter: FilterMode::Nearest,
                wrap_u: WrapMode::Repeat, wrap_v: WrapMode::ClampToEdge },
            handle_cbuf_off: 0, size_cbuf_off: None,
        };
        let draw = |ctx: &mut NvGpuContext<'_, SimNvTransport>, color, state: DrawState, tex: [TextureBind; 2]| ctx.try_submit(&[
            Cmd::BeginPass { color, depth: None, clear: Clear { color: None, depth: None }, resolve: None },
            Cmd::Draw {
                prog, state: &state, params: &[0; DOMAIN_CBUF0_RING_BYTES], vertex: &[], index: None,
                textures: &tex,
                count: 1, instances: 1, first: 0, first_instance: 0, base_vertex: 0,
            },
            Cmd::EndPass,
        ]);
        let second = |offset, format| [tex, TextureBind { offset, format, handle_cbuf_off: 4, ..tex }];
        let half = Target { format: ImageFormat::Rgba16F, ..color };
        let four = Samples::Four;
        for (color, state, format) in [
            (Target { samples: four, ..color }, DrawState { samples: four, ..state }, ImageFormat::Rgba8),
            (color, DrawState { samples: four, ..state }, ImageFormat::Rgba8),
            (color, DrawState { alpha_to_coverage: true, ..state }, ImageFormat::Rgba8),
            (color, DrawState { depth_test: true, ..state }, ImageFormat::Rgba8),
            (Target { format: ImageFormat::D32F, ..color }, state, ImageFormat::Rgba8),
            (color, state, ImageFormat::D32F),
        ] { assert_eq!(draw(&mut ctx, color, state, second(640, format)), Err(GpuError::Unsupported)); }
        let submit = |ctx: &mut _, offset| draw(ctx, color, state, second(offset, ImageFormat::Bgra8));
        assert_eq!(submit(&mut ctx, 528), Err(GpuError::InvalidAlignment));
        assert_eq!(submit(&mut ctx, PAGE - 32), Err(GpuError::OutOfBounds));
        let seq = submit(&mut ctx, 640).unwrap().unwrap();
        let header = Tic::decode(&entry(TIC_BYTES)).unwrap();
        assert_eq!(header.ptr, GpuPtr(mem.va + 640));
        assert_eq!(header.swizzle, [tic::TicSource::B, tic::TicSource::G, tic::TicSource::R, tic::TicSource::A]);
        let sampler = Tsc::decode(&entry(TSC_OFFSET + TSC_BYTES)).unwrap();
        assert_eq!(sampler.address, [TscAddress::Wrap, TscAddress::ClampToEdge]);
        assert_eq!((sampler.mag, sampler.min), (TscFilter::Linear, TscFilter::Point));
        let set_fence = |value| {
            let d = dev.lock().unwrap();
            let dom = d.domain(id).unwrap();
            assert_eq!(dom.cbuf0_ring.buf.read_u32(4), Ok(tic::handle(1, 1)));
            dom.chan.sem.buf.write_u64(0, value).unwrap();
        };
        set_fence(seq - 1);
        assert_eq!(submit(&mut ctx, 768), Ok(None));
        assert_eq!(Tic::decode(&entry(TIC_BYTES)), Ok(header));
        set_fence(seq);
        assert_eq!(submit(&mut ctx, 768), Ok(Some(seq + 1)));
        assert_eq!(ctx.poll(), Progress { done: seq + 1, fault: None });
        assert_eq!(Tic::decode(&entry(TIC_BYTES)).unwrap().ptr, GpuPtr(mem.va + 768));
        set_fence(seq + 1);
        for (n, blend) in [Blend::Replace, Blend::Over, Blend::Add, Blend::Max].into_iter().enumerate() {
            let seq = seq + 2 + n as u64;
            let state = DrawState { blend, ..state };
            assert_eq!(draw(&mut ctx, half, state, second(1024, ImageFormat::Rgba16F)), Ok(Some(seq)));
            assert_eq!(Tic::decode(&entry(TIC_BYTES)).unwrap(), Tic::pitch(GpuPtr(mem.va + 1024), 32, 3, 2, TicFormat::Rgba16F));
            set_fence(seq);
        }
        let region = ImageRegion { src: [1, 0, 3, 2], dst: [0, 1, 2, 3] };
        let copy = |op| Cmd::ImageToImage { src: half, dst: Target { offset: 2048, ..half }, op, region };
        assert!(matches!(ctx.copy_image(half, Target { offset: 2048, ..half }, region), Ok(DomainCmd::Copy2d {
            src, dst, src_pitch: 128, dst_pitch: 128, width_bytes: 16, height: 2,
        }) if (src, dst) == (GpuPtr(mem.va + 8), GpuPtr(mem.va + 2048 + 128))));
        assert_eq!(ctx.try_submit(&[copy(ImageOp::Blit(FilterMode::Nearest))]), Err(GpuError::Unsupported));
        assert_eq!(ctx.try_submit(&[copy(ImageOp::Copy)]), Ok(Some(seq + 6)));
        set_fence(seq + 6);
        drop(pages);
        let bytes = 3 * PAGE + (NvConfig::mock().staging_bytes + DOMAIN_TEXTURE_POOL_BYTES) as u64;
        assert_eq!(Box::new(ctx).destroy(), Teardown { reclaimed_bytes: bytes, quarantined_bytes: 0 });
        Arc::into_inner(dev).unwrap().into_inner().unwrap().shutdown().unwrap();
        assert_eq!(tx.live_dma_allocs(), 0);
    }

    #[test]
    fn reject_invalid_draw_images_before_charging_or_binding() {
        let tx = SimNvTransport::default();
        let dev = Arc::new(Mutex::new(NvDevice::probe_and_boot_with(&tx, None, NvConfig::mock()).unwrap()));
        let mut ctx = NvGpuContext::new(dev.clone(), PAGE).unwrap();
        let before = dev.lock().unwrap().free_vram_bytes();
        let program = |fragment_offset, size| NativeDraw {
            code: vec![0; size].into(),
            meta: DrawMeta::Nv3d {
                vertex_offset: 0, fragment_offset, vertex_registers: 4, fragment_registers: 4,
                geometry_words: 4, instance_words: 0, cbuf0_bytes: 16, texture_count: 0,
            },
        };
        assert_eq!(ctx.load_draw(&program(128, 512)), Err(GpuError::InvalidAlignment));
        assert_eq!(ctx.load_draw(&program(768, 512)), Err(GpuError::OutOfBounds));
        assert_eq!(ctx.load_draw(&program(0, 512)), Err(GpuError::OutOfBounds));
        assert!(matches!(ctx.load_draw(&program(256, 512)), Err(GpuError::ShaderError(_))));
        assert_eq!(ctx.budget().used, 0);
        assert_eq!(dev.lock().unwrap().free_vram_bytes(), before);
        assert!(!dev.lock().unwrap().domain_has_3d(ctx.domain_id()));
        assert_eq!(Box::new(ctx).destroy().quarantined_bytes, 0);
        Arc::into_inner(dev).unwrap().into_inner().unwrap().shutdown().unwrap();
        assert_eq!(tx.live_dma_allocs(), 0);
    }

    #[test]
    fn orphan_retains_private_dma_heap_and_read_only_code_until_shutdown() {
        let tx = SimNvTransport::default();
        let dev = Arc::new(Mutex::new(NvDevice::probe_and_boot_with(&tx, None, NvConfig::mock()).unwrap()));
        let mut ctx = NvGpuContext::new(dev.clone(), 4 * PAGE).unwrap();
        let id = ctx.domain_id();
        let host = ctx.alloc(4, 1, Placement::HostVisible).unwrap();
        let (ir, entry, _) = launch::vec_add_ir().unwrap();
        let (k, layout) = NvIsaBackend.compile_compute(&ir, entry).unwrap();
        let kernel = ctx.load_kernel(&k).unwrap();
        let code = ctx.kernels[0].program_va;
        let size = (k.code.len() as u64).max(PAGE).next_power_of_two();
        let owned = 4 * PAGE + PAGE + size + NvConfig::mock().staging_bytes as u64;
        // Try writing the result over the running program itself.
        let src = GpuPtr(host.va);
        let params = launch::vec_add_params(&layout, code, src, src, 1).unwrap();
        let batch = [Cmd::Dispatch { kernel, params: &params, groups: [1; 3] }];
        assert!(ctx.try_submit(&batch).unwrap().is_some());
        let fault = Fault::Mmu { va: code.0 };
        assert_eq!(ctx.poll().fault, Some(fault));
        assert_eq!(ctx.try_submit(&batch), Err(GpuError::ContextLost(fault)));
        {
            let mut d = dev.lock().unwrap();
            assert!(!d.domain_va_walk(id, code.0).unwrap().3);
            assert!(!d.domain_va_walk(id, ctx.staging_va).unwrap().3);
            // RM refuses to free a channel while it still has a child.
            let (parent, h, class) = (d.domain(id).unwrap().h_channel, d.domain_rm_handle(), d.info.copy_class);
            d.mock_mut().unwrap().rpc.rm_alloc(H_CLIENT, parent, h, class, &[]).unwrap();
        }
        let live = tx.live_dma_allocs();
        assert_eq!(Box::new(ctx).destroy(), Teardown { reclaimed_bytes: 0, quarantined_bytes: owned });
        let d = Arc::into_inner(dev).unwrap().into_inner().unwrap();
        assert_eq!(tx.live_dma_allocs(), live);
        assert!(d.domain(id).unwrap().orphaned);
        assert_eq!((d.vram_live_allocs(), d.pinned_live_count()), (2, 2));
        assert_eq!(d.domain_va_walk(id, host.va).unwrap().1, host.host.unwrap().bus);
        assert!(matches!(d.shutdown(), Err(NvError::GspRpc { .. })));
        assert!(tx.with_hw(|hw, _| hw.gsp_halted()));
        assert_eq!(tx.live_dma_allocs(), 0);
    }
}
