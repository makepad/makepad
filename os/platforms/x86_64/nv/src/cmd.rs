//! Batched submission: an `NvCmdBuffer` records dispatches, copies, memsets, semaphores and
//! barriers (it is the HAL's `GpuCmdEncoder` for compute), and `NvDevice::submit_cmd_buffer`
//! sends it under one fence. GB202 orders COPY4 and GR0 through GPU semaphores.
//!
//! `NvDevice::instantiate_graph` goes further: the constant banks, the QMDs and the pushbuffer
//! itself are written once into VRAM. A replay publishes their GPFIFO entries and one fence
//! tail behind one doorbell on the channel that owns the graph.
//!
//! The channel's semaphore page: `+0x00` the fence timeline, `+0x10` `submit_cmd_buffer`'s
//! barrier word (a rising value), `+0x20` the graphs' barrier word: every graph barrier takes it
//! `0 -> 1 -> 0` (each step a wait-for-idle release and an equality acquire), so it is 0 between
//! barriers and between replays, and no later barrier or replay can pass on a stale 1.

use crate::ce::{ce_copy, ce_copy_2d, ce_memset32, CE_MAX_LINE};
use crate::launch::build_cbuf0;
use crate::pushbuf::{Channel, PushBuf, FENCE_TAIL_WORDS};
use crate::qmd::QmdV5;
use crate::{DeviceBackend, DomainChannelId, GpuPtr, NvDevice, NvError, NvTransport, PinnedId, PipelineId, Ring};
use makepad_os_core::gpu_types::{GpuCmdEncoder, RenderPassDesc, RootData, TexId};
use makepad_os_nv_sass::QmdKernelDesc;
use std::sync::atomic::{fence, Ordering};

/// Offsets in the channel's semaphore page.
pub const SEM_OFF_BARRIER: u64 = 0x10;
pub const SEM_OFF_GRAPH_BARRIER: u64 = 0x20;

/// Pushbuffer words `ce_copy` takes for `bytes`: one 9-word launch (`5 + 2 + 2`) per
/// `CE_MAX_LINE` chunk.
fn ce_copy_words(bytes: u64) -> usize {
    (bytes.div_ceil(u64::from(CE_MAX_LINE)) as usize).saturating_mul(9)
}

/// The exact pushbuffer words `cmd` encodes to (without the fence tail), with graph barriers
/// (`0 -> 1 -> 0`, 24 words) or one-shot rising barriers (12 words). No allocation, one pass.
pub(crate) fn encoded_pushbuf_words(cmd: &NvCmdBuffer, graph: bool) -> usize {
    cmd.cmds.iter().fold(0usize, |n, c| {
        n.saturating_add(match c {
            NvCmd::Dispatch { .. } => 4,
            NvCmd::CopyBuffer { bytes, .. } => ce_copy_words(*bytes),
            NvCmd::Copy2D { .. } => 12,
            NvCmd::Memset32 { .. } => 11,
            NvCmd::SemRelease { .. } | NvCmd::SemAcquireGeq { .. } => 6,
            NvCmd::BarrierAll => {
                if graph {
                    24
                } else {
                    12
                }
            }
        })
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NvCmd {
    Dispatch { pipeline: PipelineId, grid: [u32; 3], params: Vec<u8>, inline_sem: Option<(GpuPtr, u64)> },
    CopyBuffer { dst: GpuPtr, src: GpuPtr, bytes: u64 },
    Copy2D { src: GpuPtr, src_pitch: u32, dst: GpuPtr, dst_pitch: u32, width_bytes: u32, height_lines: u32 },
    Memset32 { dst: GpuPtr, value: u32, count: u32 },
    SemRelease { addr: GpuPtr, payload: u64, wfi: bool },
    SemAcquireGeq { addr: GpuPtr, payload: u64 },
    BarrierAll,
}

/// Compute work recorded for one submission. Unsupported encoder calls (graphics, indirect,
/// textures) are remembered as an error that fails the submission: nothing is dropped
/// silently.
#[derive(Clone, Debug)]
pub struct NvCmdBuffer {
    current_pipeline: Option<PipelineId>,
    current_root: RootData,
    cmds: Vec<NvCmd>,
    error: Option<NvError>,
}

impl Default for NvCmdBuffer {
    fn default() -> Self {
        NvCmdBuffer { current_pipeline: None, current_root: RootData::empty(), cmds: Vec::new(), error: None }
    }
}

impl NvCmdBuffer {
    pub fn new() -> Self {
        Self::default()
    }

    fn fail(&mut self, why: &'static str) {
        self.error.get_or_insert(NvError::InvalidArg(why));
    }

    /// A dispatch of `pipeline` with its whole parameter block.
    pub fn dispatch_params(&mut self, pipeline: PipelineId, grid: [u32; 3], params: &[u8]) -> &mut Self {
        self.cmds.push(NvCmd::Dispatch { pipeline, grid, params: params.to_vec(), inline_sem: None });
        self
    }

    /// A dispatch whose grid releases the 64-bit `payload` at `sem` when it finishes (QMD
    /// `RELEASE0`).
    pub fn dispatch_signaling(&mut self, pipeline: PipelineId, grid: [u32; 3], params: &[u8], sem: GpuPtr, payload: u64) -> &mut Self {
        self.cmds.push(NvCmd::Dispatch { pipeline, grid, params: params.to_vec(), inline_sem: Some((sem, payload)) });
        self
    }

    pub fn copy_2d(&mut self, src: GpuPtr, src_pitch: u32, dst: GpuPtr, dst_pitch: u32, width_bytes: u32, height_lines: u32) -> &mut Self {
        self.cmds.push(NvCmd::Copy2D { src, src_pitch, dst, dst_pitch, width_bytes, height_lines });
        self
    }

    pub fn memset32(&mut self, dst: GpuPtr, value: u32, count: u32) -> &mut Self {
        self.cmds.push(NvCmd::Memset32 { dst, value, count });
        self
    }

    pub fn sem_release(&mut self, addr: GpuPtr, payload: u64, wfi: bool) -> &mut Self {
        self.cmds.push(NvCmd::SemRelease { addr, payload, wfi });
        self
    }

    pub fn sem_acquire_geq(&mut self, addr: GpuPtr, payload: u64) -> &mut Self {
        self.cmds.push(NvCmd::SemAcquireGeq { addr, payload });
        self
    }

    pub fn cmds(&self) -> &[NvCmd] {
        &self.cmds
    }

    pub fn error(&self) -> Option<&NvError> {
        self.error.as_ref()
    }

    pub fn len(&self) -> usize {
        self.cmds.len()
    }

    pub fn is_empty(&self) -> bool {
        self.cmds.is_empty()
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }
}

impl GpuCmdEncoder for NvCmdBuffer {
    fn begin_render_pass(&mut self, _desc: &RenderPassDesc) {
        self.fail("graphics/indirect cmd not supported on NVCEC0 compute encoder");
    }
    fn end_render_pass(&mut self) {
        self.fail("graphics/indirect cmd not supported on NVCEC0 compute encoder");
    }
    fn set_pipeline(&mut self, pipeline: PipelineId) {
        self.current_pipeline = Some(pipeline);
    }
    fn set_root_data(&mut self, root: &RootData) {
        if root.len as usize > RootData::MAX_BYTES {
            self.fail("root data length past RootData::MAX_BYTES");
            return;
        }
        self.current_root = *root;
    }
    fn draw(&mut self, _vertex_count: u32, _instance_count: u32, _first_vertex: u32, _first_instance: u32) {
        self.fail("graphics/indirect cmd not supported on NVCEC0 compute encoder");
    }
    fn draw_indexed(&mut self, _index_ptr: GpuPtr, _index_u32: bool, _index_count: u32, _instance_count: u32, _first_index: u32, _vertex_offset: i32, _first_instance: u32) {
        self.fail("graphics/indirect cmd not supported on NVCEC0 compute encoder");
    }
    fn draw_indirect(&mut self, _args_ptr: GpuPtr, _draw_count: u32, _stride: u32) {
        self.fail("graphics/indirect cmd not supported on NVCEC0 compute encoder");
    }
    fn dispatch(&mut self, groups_x: u32, groups_y: u32, groups_z: u32) {
        match self.current_pipeline {
            Some(_) if self.current_root.len as usize > RootData::MAX_BYTES => self.fail("root data length past RootData::MAX_BYTES"),
            Some(p) => {
                let params = self.current_root.bytes[..self.current_root.len as usize].to_vec();
                self.cmds.push(NvCmd::Dispatch { pipeline: p, grid: [groups_x, groups_y, groups_z], params, inline_sem: None });
            }
            None => self.fail("a dispatch before set_pipeline"),
        }
    }
    fn dispatch_indirect(&mut self, _args_ptr: GpuPtr) {
        self.fail("graphics/indirect cmd not supported on NVCEC0 compute encoder");
    }
    fn copy_buffer(&mut self, dst: GpuPtr, src: GpuPtr, bytes: u64) {
        self.cmds.push(NvCmd::CopyBuffer { dst, src, bytes });
    }
    fn copy_texture(&mut self, _dst: TexId, _src: TexId, _width: u32, _height: u32) {
        self.fail("graphics/indirect cmd not supported on NVCEC0 compute encoder");
    }
    fn barrier_all(&mut self) {
        self.cmds.push(NvCmd::BarrierAll);
    }
}

/// The free GPFIFO entries of `chan` (one slot always stays empty).
fn gpfifo_free_entries<T: NvTransport>(chan: &Channel<'_, T>) -> u32 {
    chan.entries - 1 - (chan.gp_put + chan.entries - (chan.gp_get() % chan.entries)) % chan.entries
}

pub(super) fn encode_dispatch(
    physical: bool, pb: &mut PushBuf, qmds: &mut Vec<u8>, qmd: GpuPtr, program: GpuPtr,
    desc: &QmdKernelDesc, grid: [u32; 3], bank: GpuPtr, inline: Option<(GpuPtr, u64)>,
) -> Result<(), NvError> {
    if physical {
        let raw = crate::gb202_runtime::encode_graph_dispatch(pb, qmd, program, desc, grid, bank, inline)?;
        let end = qmds.len() + crate::qmd_gb202::QMD_STRIDE;
        qmds.extend_from_slice(&raw);
        qmds.resize(end, 0);
    } else {
        let image = QmdV5::from_desc(program, desc, grid, bank, desc.cbuf0_size, inline)?;
        qmds.extend_from_slice(&image.to_bytes());
        pb.launch_qmd(qmd.0);
    }
    Ok(())
}

/// One dispatch, checked and with its constant bank built, before anything is written.
struct Prepared {
    program_va: GpuPtr,
    desc: QmdKernelDesc,
    grid: [u32; 3],
    cbuf0: Vec<u8>,
    inline_sem: Option<(GpuPtr, u64)>,
}

/// Where a submission's QMDs and banks go and what its barriers release.
struct Placement {
    qmd_va: u64,
    cbuf0_va: u64,
    barrier: Barrier,
}

#[derive(Clone, Copy)]
enum Barrier {
    /// Release and wait on a rising value at this address (a one-shot submission).
    Rising(u64),
    /// Take the word at this address `0 -> 1 -> 0`, waiting for each value (a replayable
    /// graph: the word is 0 again after every barrier, so a replay needs no rewrite).
    SelfReset(u64),
}

/// Resident command stream and its pipeline references. Replay on the channel
/// it was built for and return it to the originating device with `free_graph`.
#[derive(Debug)]
pub struct NvGraph {
    owner: std::sync::Arc<()>,
    retained: bool,
    uploading: bool,
    domain: Option<DomainChannelId>,
    entries: Vec<u64>,
    pb_dwords: u32,
    slabs: Vec<GraphSlab>,
    pipelines: Vec<PipelineId>,
    pub(crate) dispatch_count: u32,
    pub(crate) copy_count: u32,
}

#[derive(Debug)]
struct GraphSlab {
    ptr: GpuPtr,
    bytes: u64,
    mapped: u64,
}

impl NvGraph {
    /// Number of resident pushbuffer segments, excluding the fence tail.
    pub fn pushbuf_entries(&self) -> usize {
        self.entries.len()
    }

    pub fn dispatch_count(&self) -> u32 {
        self.dispatch_count
    }
    pub fn copy_count(&self) -> u32 {
        self.copy_count
    }
    pub fn pushbuf_dwords(&self) -> u32 {
        self.pb_dwords
    }
}

impl<'a, T: NvTransport> NvDevice<'a, T> {
    /// Pass 1 of a submission: every pipeline resolved, every bank built and every QMD and
    /// copy checked, with no side effect. Returns the dispatches and the largest local-memory
    /// need.
    fn prepare(&self, cmd: &NvCmdBuffer, domain: Option<DomainChannelId>) -> Result<(Vec<Prepared>, u32), NvError> {
        if domain.map_or_else(|| self.fault_va(), |id| self.domain_fault_va(id)).is_some() {
            return Err(NvError::Mmu("the channel stopped on a GPU MMU fault"));
        }
        if let Some(e) = &cmd.error {
            return Err(e.clone());
        }
        if cmd.is_empty() {
            return Err(NvError::InvalidArg("an empty command buffer"));
        }
        let mut out = Vec::new();
        let mut local = 0u32;
        for c in &cmd.cmds {
            match c {
                NvCmd::Dispatch { pipeline, grid, params, inline_sem } => {
                    let k = self.get_kernel(*pipeline).ok_or(NvError::InvalidArg("a dispatch of a pipeline that is not registered"))?;
                    if matches!(self.backend, DeviceBackend::Gb202(_)) {
                        crate::qmd_gb202::Gb202QmdV5::from_desc_sm120(k.program_va, &k.desc, *grid, GpuPtr(0), k.desc.cbuf0_size, *inline_sem)?;
                    } else {
                        QmdV5::from_desc(k.program_va, &k.desc, *grid, GpuPtr(0), k.desc.cbuf0_size, *inline_sem)?;
                    }
                    let cbuf0 = build_cbuf0(&k.desc, *grid, params)?;
                    local = local.max(k.desc.local_mem_bytes);
                    out.push(Prepared { program_va: k.program_va, desc: k.desc.clone(), grid: *grid, cbuf0, inline_sem: *inline_sem });
                }
                NvCmd::Copy2D { src, src_pitch, dst, dst_pitch, width_bytes, height_lines } => {
                    ce_copy_2d(&mut PushBuf::new(), src.0, *src_pitch, dst.0, *dst_pitch, *width_bytes, *height_lines)?;
                }
                NvCmd::CopyBuffer { src, dst, bytes } if *bytes == 0 || (src != dst && src.0.abs_diff(dst.0) < *bytes)
                    || src.0.max(dst.0).checked_add(*bytes).is_none_or(|end| end > 1 << 49) =>
                    return Err(NvError::InvalidArg("invalid or overlapping copy")),
                NvCmd::Memset32 { dst, count, .. } if *count == 0 || dst.0 % 4 != 0
                    || dst.0.checked_add(u64::from(*count) * 4).is_none_or(|end| end > 1 << 49) =>
                    return Err(NvError::InvalidArg("invalid memset range")),
                NvCmd::SemRelease { addr, .. } | NvCmd::SemAcquireGeq { addr, .. } if addr.0 % 8 != 0 => return Err(NvError::InvalidArg("a semaphore not 8-byte aligned")),
                _ => {}
            }
        }
        Ok((out, local))
    }

    /// Encode the pushbuffer against its final GPU addresses. Pack the QMDs and
    /// constant banks separately, each dispatch starting on a 256-byte boundary.
    fn encode(&mut self, cmd: &NvCmdBuffer, prepared: &[Prepared], place: &Placement, copies: &mut Vec<std::ops::Range<usize>>) -> Result<(PushBuf, Vec<u8>, Vec<u8>), NvError> {
        let (qsize, csize) = self.bank_bytes(prepared);
        let mut qmds = Vec::with_capacity(qsize);
        let mut banks = Vec::with_capacity(csize);
        let mut pb = PushBuf::new();
        let mut k = 0;
        for c in &cmd.cmds {
            let start = pb.words.len();
            match c {
                NvCmd::Dispatch { .. } => {
                    let p = &prepared[k];
                    k += 1;
                    let bank = GpuPtr(place.cbuf0_va + banks.len() as u64);
                    let qmd = GpuPtr(place.qmd_va + qmds.len() as u64);
                    encode_dispatch(matches!(self.backend, DeviceBackend::Gb202(_)), &mut pb, &mut qmds,
                        qmd, p.program_va, &p.desc, p.grid, bank, p.inline_sem)?;
                    banks.extend_from_slice(&p.cbuf0);
                    banks.resize(banks.len().next_multiple_of(256), 0);
                }
                NvCmd::CopyBuffer { dst, src, bytes } => ce_copy(&mut pb, src.0, dst.0, *bytes),
                NvCmd::Copy2D { src, src_pitch, dst, dst_pitch, width_bytes, height_lines } => {
                    ce_copy_2d(&mut pb, src.0, *src_pitch, dst.0, *dst_pitch, *width_bytes, *height_lines)?;
                }
                NvCmd::Memset32 { dst, value, count } => ce_memset32(&mut pb, dst.0, *value, *count),
                NvCmd::SemRelease { addr, payload, wfi } => {
                    pb.sem_release(addr.0, *payload, *wfi);
                }
                NvCmd::SemAcquireGeq { addr, payload } => {
                    pb.sem_acquire_geq(addr.0, *payload);
                }
                NvCmd::BarrierAll => match place.barrier {
                    Barrier::Rising(va) => {
                        let m = self.mock_mut()?;
                        m.barrier_seq += 1;
                        pb.sem_release(va, m.barrier_seq, true).sem_acquire_geq(va, m.barrier_seq);
                    }
                    Barrier::SelfReset(va) => {
                        pb.sem_release(va, 1, true).sem_acquire_eq(va, 1).sem_release(va, 0, true).sem_acquire_eq(va, 0);
                    }
                },
            }
            if matches!(self.backend, DeviceBackend::Gb202(_))
                && matches!(c, NvCmd::CopyBuffer { .. } | NvCmd::Copy2D { .. } | NvCmd::Memset32 { .. }) {
                copies.push(start..pb.words.len());
            }
        }
        Ok((pb, qmds, banks))
    }

    fn bank_bytes(&self, prepared: &[Prepared]) -> (usize, usize) {
        let stride = match self.backend {
            DeviceBackend::Gb202(_) => crate::qmd_gb202::QMD_STRIDE,
            DeviceBackend::Mock(_) => 256,
        };
        (stride * prepared.len(), prepared.iter().map(|p| p.cbuf0.len().next_multiple_of(256)).sum())
    }

    /// Validate every command before publishing the batch. One fence covers all
    /// participating queues, including GB202's separate COPY4 channel.
    pub fn submit_cmd_buffer(&mut self, cmd: &NvCmdBuffer) -> Result<u64, NvError> {
        let (prepared, local) = self.prepare(cmd, None)?;
        let (qmd_bytes, cb_bytes) = self.bank_bytes(&prepared);
        if let DeviceBackend::Gb202(rt) = &self.backend {
            if qmd_bytes > crate::DOMAIN_QMD_RING_BYTES || cb_bytes > crate::DOMAIN_CBUF0_RING_BYTES {
                return Err(NvError::InvalidArg("GB202 command buffer exceeds descriptor rings"));
            }
            let (qmd_va, cbuf0_va, _, _) = rt.batch_rings();
            let place = Placement { qmd_va, cbuf0_va, barrier: Barrier::SelfReset(rt.batch_barrier_va()) };
            let mut copies = Vec::new();
            let (pb, qmds, banks) = self.encode(cmd, &prepared, &place, &mut copies)?;
            let DeviceBackend::Gb202(rt) = &mut self.backend else { unreachable!() };
            return rt.submit_compute(&pb, &copies, &qmds, &banks, local);
        }
        let (qmd_cap, cb_cap, pb_cap) = {
            let m = self.mock()?;
            (m.qmd_ring.buf.len(), m.cbuf0_ring.buf.len(), m.chan.pb.buf.len())
        };
        if qmd_bytes > qmd_cap || cb_bytes > cb_cap {
            return Err(NvError::InvalidArg("a command buffer with more dispatches than its rings hold"));
        }
        // The size check, counted (method counts do not depend on addresses).
        let words = encoded_pushbuf_words(cmd, false).saturating_add(FENCE_TAIL_WORDS);
        if words.checked_mul(4).is_none_or(|b| b > pb_cap) {
            return Err(NvError::InvalidArg("a command buffer larger than the pushbuffer"));
        }
        if local > 0 {
            self.ensure_local_mem(local)?;
        }
        // Both spans contiguous: a span that would wrap waits for the GPU once and starts over.
        let (qmd_wraps, cb_wraps) = {
            let m = self.mock()?;
            (m.qmd_put + qmd_bytes > m.qmd_ring.buf.len(), m.cbuf0_put + cb_bytes > m.cbuf0_ring.buf.len())
        };
        if qmd_wraps || cb_wraps {
            self.drain()?;
            let m = self.mock_mut()?;
            if qmd_wraps {
                m.qmd_put = 0;
            }
            if cb_wraps {
                m.cbuf0_put = 0;
            }
        }
        let (qmd_at, cb_at, place) = {
            let m = self.mock()?;
            let (q, c) = (m.qmd_put, m.cbuf0_put);
            (q, c, Placement { qmd_va: m.qmd_ring.va + q as u64, cbuf0_va: m.cbuf0_ring.va + c as u64, barrier: Barrier::Rising(m.chan.sem.va + SEM_OFF_BARRIER) })
        };
        let (pb, qmds, banks) = self.encode(cmd, &prepared, &place, &mut Vec::new())?;
        {
            let m = self.mock_mut()?;
            m.cbuf0_ring.buf.write(cb_at, &banks)?;
            m.qmd_ring.buf.write(qmd_at, &qmds)?;
            m.qmd_put = qmd_at + qmd_bytes;
            m.cbuf0_put = cb_at + cb_bytes;
        }
        self.submit(pb)
    }

    /// Capture banks, QMDs and methods in VRAM for replay on channel zero.
    pub fn instantiate_graph(&mut self, cmd: &NvCmdBuffer) -> Result<NvGraph, NvError> {
        self.capture_graph(None, cmd)
    }

    /// Capture for this domain. Kernel code and caller-owned data referenced by the
    /// command buffer must remain mapped in the domain through the last replay fence.
    pub fn create_domain_graph(&mut self, id: DomainChannelId, cmd: &NvCmdBuffer) -> Result<NvGraph, NvError> {
        self.capture_graph(Some(id), cmd)
    }

    fn capture_graph(&mut self, domain: Option<DomainChannelId>, cmd: &NvCmdBuffer) -> Result<NvGraph, NvError> {
        self.reclaim_graphs()?;
        let (barrier, entries, segment) = match (&self.backend, domain) {
            (DeviceBackend::Gb202(rt), Some(id)) => {
                if cmd.cmds.iter().any(|c| matches!(c, NvCmd::CopyBuffer { .. } | NvCmd::Copy2D { .. } | NvCmd::Memset32 { .. })) {
                    return Err(NvError::InvalidArg("GB202 COPY4 methods require a copy channel"));
                }
                (rt.graph_barrier_va(id)?, crate::gb202_runtime::GPFIFO_ENTRIES, crate::DOMAIN_PUSHBUF_BYTES)
            }
            (DeviceBackend::Gb202(_), None) => return Err(NvError::InvalidArg("GB202 graphs require a domain channel")),
            (DeviceBackend::Mock(_), Some(id)) => {
                let chan = &self.live_domain(id)?.chan;
                (chan.sem.va + SEM_OFF_GRAPH_BARRIER, chan.entries, chan.pb.buf.len())
            }
            (DeviceBackend::Mock(m), None) => (m.chan.sem.va + SEM_OFF_GRAPH_BARRIER, m.chan.entries, m.chan.pb.buf.len()),
        };
        let (prepared, local) = self.prepare(cmd, domain)?;
        let mut pipelines = std::collections::BTreeSet::new();
        let mut copies = 0;
        for c in &cmd.cmds {
            match c {
                NvCmd::Dispatch { pipeline, .. } => {
                    if pipelines.insert(pipeline.0) {
                        if let Some(id) = domain {
                            let kernel = self.get_kernel(*pipeline).ok_or(NvError::InvalidArg("unregistered graph pipeline"))?;
                            if let DeviceBackend::Gb202(rt) = &self.backend {
                                rt.check_domain_program(id, kernel)?;
                                continue
                            }
                            for off in (0..kernel.code_len).step_by(4096) {
                                if !matches!(self.domain_va_walk(id, kernel.program_va.0 + off as u64), Some((crate::GmmuAperture::VidMem, _, _, false))) {
                                    return Err(NvError::InvalidArg("graph program needs a read-only domain VRAM mapping"));
                                }
                            }
                        }
                    }
                }
                NvCmd::CopyBuffer { .. } | NvCmd::Copy2D { .. } | NvCmd::Memset32 { .. } => copies += 1,
                _ => {}
            }
        }
        let mut graph = NvGraph {
            owner: self.graph_owner.clone(), domain, entries: Vec::new(), pb_dwords: 0,
            slabs: Vec::new(), pipelines: pipelines.into_iter().map(PipelineId).collect(),
            dispatch_count: prepared.len() as u32, copy_count: copies,
            retained: false, uploading: false,
        };
        let capture = (|| {
            let (qsize, csize) = self.bank_bytes(&prepared);
            let q = self.graph_slab(&mut graph, qsize)?;
            let c = self.graph_slab(&mut graph, csize)?;
            let place = Placement { qmd_va: q.0, cbuf0_va: c.0, barrier: Barrier::SelfReset(barrier) };
            let (mut pb, qmds, banks) = self.encode(cmd, &prepared, &place, &mut Vec::new())?;
            let mut scratch = None;
            if local != 0 {
                // Replay owns this binding even after another kernel grows the
                // domain's transient store or another domain reprograms GR0.
                let layout = crate::LocalLayout::new(local, self.info.sm_count, matches!(self.backend, DeviceBackend::Gb202(_)))?;
                let ptr = self.graph_slab(&mut graph, layout.bytes.try_into().map_err(|_| NvError::VramOutOfMemory)?)?;
                let mut init = PushBuf::new();
                crate::LocalStore { ptr, layout }.bind(&mut init);
                init.words.append(&mut pb.words);
                pb = init;
                scratch = Some(ptr);
            }
            graph.pb_dwords = u32::try_from(pb.words.len()).map_err(|_| NvError::InvalidArg("graph pushbuffer size overflow"))?;
            let p = self.graph_slab(&mut graph, 4 * pb.words.len())?;
            // One ring slot stays empty, and the final slot carries the replay fence.
            graph.entries = crate::pushbuf::graph_entries(&pb.words, p.0, segment / 4, entries.saturating_sub(2) as usize)?;
            graph.uploading = true;
            if !qmds.is_empty() { self.dma_h2d(q, &qmds)?; }
            if !banks.is_empty() { self.dma_h2d(c, &banks)?; }
            self.dma_h2d(p, &pb.bytes())?;
            graph.uploading = false;
            // COPY4 shares these PTEs. Seal descriptors and methods only after upload.
            if let Some(id) = domain {
                for slab in &mut graph.slabs {
                    self.map_domain_vram(id, slab.ptr, slab.bytes, Some(slab.ptr) == scratch)?;
                    slab.mapped = slab.bytes;
                }
            }
            self.retain_graph(&graph, true)?;
            graph.retained = true;
            Ok(())
        })();
        if let Err(e) = capture {
            let _ = self.discard_graph(graph);
            return Err(e);
        }
        Ok(graph)
    }

    fn graph_slab(&mut self, graph: &mut NvGraph, bytes: usize) -> Result<GpuPtr, NvError> {
        if bytes == 0 { return Ok(GpuPtr(0)); }
        let len = (bytes as u64).next_multiple_of(4096);
        let ptr = self.alloc_vram(len, 4096)?;
        graph.slabs.push(GraphSlab { ptr, bytes: len, mapped: 0 });
        Ok(ptr)
    }

    fn retain_graph(&mut self, graph: &NvGraph, retain: bool) -> Result<(), NvError> {
        match &mut self.backend {
            DeviceBackend::Gb202(rt) => {
                if let Some(id) = graph.domain { rt.retain_domain_graph(id, retain)?; }
                for &p in &graph.pipelines {
                    if retain { rt.retain_graph_pipeline(p); } else { rt.release_graph_pipeline(p); }
                }
            }
            DeviceBackend::Mock(m) => {
                if let Some(id) = graph.domain {
                    let dom = m.domain_channels.get_mut(&id.0).ok_or(NvError::InvalidArg("not a live domain channel"))?;
                    if retain { dom.graph_refs += 1; } else { dom.graph_refs -= 1; }
                }
                for p in &graph.pipelines {
                    let entry = m.pipelines.get_mut(&p.0).expect("a live graph pipeline");
                    if retain { entry.graph_refs += 1; } else { entry.graph_refs -= 1; }
                }
            }
        }
        Ok(())
    }

    fn check_graph(&self, graph: &NvGraph, domain: Option<DomainChannelId>) -> Result<(), NvError> {
        if !std::sync::Arc::ptr_eq(&self.graph_owner, &graph.owner) || graph.domain != domain {
            return Err(NvError::InvalidArg("graph belongs to another device or channel"));
        }
        Ok(())
    }

    /// Update an input address already recorded in the graph's kernel parameters.
    /// The caller obtains that address from `map_domain_pinned`. An earlier replay
    /// finishes reading the slot before the CPU writes it for the next step.
    pub fn patch_domain_graph_metadata(&mut self, graph: &NvGraph, slot: PinnedId, offset: usize, data: &[u8]) -> Result<(), NvError> {
        let id = graph.domain.ok_or(NvError::InvalidArg("expected a domain graph"))?;
        self.check_graph(graph, Some(id))?;
        let (_, len) = self.domain_pinned_range(id, slot)?;
        if (offset as u64).checked_add(data.len() as u64).is_none_or(|end| end > len) {
            return Err(NvError::InvalidArg("graph metadata exceeds mapped slot"));
        }
        self.drain_domain_channel(id)?;
        self.pinned_write(slot, offset, data)
    }

    pub fn launch_domain_graph(&mut self, id: DomainChannelId, graph: &NvGraph) -> Result<u64, NvError> {
        self.check_graph(graph, Some(id))?;
        if let DeviceBackend::Gb202(rt) = &mut self.backend {
            return rt.launch_domain_graph(id, &graph.entries);
        }
        self.replay_graph(graph)
    }

    /// Publish the resident segments followed by one fence tail and ring once.
    pub fn launch_graph(&mut self, graph: &NvGraph) -> Result<u64, NvError> {
        self.check_graph(graph, None)?;
        self.replay_graph(graph)
    }

    fn replay_graph(&mut self, graph: &NvGraph) -> Result<u64, NvError> {
        let (chan, faulted, value) = match graph.domain {
            Some(id) => {
                let dom = self.live_domain(id)?;
                (&dom.chan, dom.faulted, dom.next_fence)
            }
            None => {
                let m = self.mock()?;
                (&m.chan, m.faulted, m.next_fence)
            }
        };
        if faulted.is_some() {
            return Err(NvError::Mmu("the graph channel stopped on a GPU MMU fault"));
        }
        let next = value.checked_add(1).ok_or(NvError::InvalidArg("graph fence overflow"))?;
        let tail = crate::pushbuf::fence_tail(chan.sem.va, value);
        if (gpfifo_free_entries(chan) as usize) < graph.entries.len() + 1 {
            match graph.domain {
                Some(id) => self.drain_domain_channel(id)?,
                None => self.drain()?,
            }
        }
        let at = match graph.domain {
            Some(id) => self.domain_ring_room(id, Ring::Push, FENCE_TAIL_WORDS * 4)?,
            None => self.ring_room(Ring::Push, FENCE_TAIL_WORDS * 4)?,
        };
        let tx = self.tx;
        let (chan, next_fence, last_fence) = match graph.domain {
            Some(id) => {
                let dom = self.domain_mut(id)?;
                (&mut dom.chan, &mut dom.next_fence, &mut dom.last_fence)
            }
            None => {
                let m = self.mock_mut()?;
                (&mut m.chan, &mut m.next_fence, &mut m.last_fence)
            }
        };
        if (gpfifo_free_entries(chan) as usize) < graph.entries.len() + 1 {
            return Err(NvError::GspTimeout("graph GPFIFO space"));
        }
        let tail_entry = crate::pushbuf::gpfifo_entry(chan.pb.va + at as u64, FENCE_TAIL_WORDS as u32)?;
        for (i, &word) in tail.iter().enumerate() { chan.pb.buf.write_u32(at + 4 * i, word)?; }
        for &entry in &graph.entries { chan.push_encoded_entry(entry)?; }
        chan.push_encoded_entry(tail_entry)?;
        fence(Ordering::Release);
        chan.write_gp_put()?;
        fence(Ordering::SeqCst);
        tx.bar0_write32(chan.doorbell_offset(), chan.token);
        *next_fence = next;
        *last_fence = value;
        Ok(value)
    }

    fn cleanup_graph(&mut self, graph: &mut NvGraph) -> Result<(), NvError> {
        if graph.uploading { self.drain()?; }
        if graph.retained {
            match graph.domain {
                Some(id) => self.drain_domain_channel(id)?,
                None => self.drain()?,
            }
        }
        while let Some(slab) = graph.slabs.last_mut() {
            if let Some(id) = graph.domain {
                if slab.mapped != 0 {
                    self.unmap_domain_vram(id, slab.ptr, slab.mapped)?;
                    slab.mapped = 0;
                }
            }
            self.free_vram(slab.ptr)?;
            graph.slabs.pop();
        }
        if graph.retained { self.retain_graph(graph, false)?; }
        Ok(())
    }

    /// Retry retirement after a transient fence timeout. Busy GPU storage stays
    /// owned by the device until both the upload and execution channels finish.
    pub fn reclaim_graphs(&mut self) -> Result<(), NvError> {
        let mut retired = std::mem::take(&mut self.retired_graphs);
        while let Some(mut graph) = retired.pop() {
            if let Err(e) = self.cleanup_graph(&mut graph) {
                retired.push(graph);
                self.retired_graphs = retired;
                return Err(e);
            }
        }
        Ok(())
    }

    fn discard_graph(&mut self, mut graph: NvGraph) -> Result<(), NvError> {
        if let Err(e) = self.cleanup_graph(&mut graph) {
            self.retired_graphs.push(graph);
            return Err(e);
        }
        Ok(())
    }

    /// Wait for this channel, release its mappings and free the resident graph.
    pub fn free_graph(&mut self, graph: NvGraph) -> Result<(), NvError> {
        self.check_graph(&graph, graph.domain)?;
        self.discard_graph(graph)
    }

}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::launch::*;
    use crate::transport::SimNvTransport;
    use crate::NvConfig;
    use makepad_os_core::gpu_types::RootData;

    /// The three-stage pipeline's buffers and CPU reference.
    struct Ml {
        rows: u32,
        dim: u32,
        x: Vec<f32>,
        w: Vec<f32>,
        up: Vec<f32>,
        bias: Vec<f32>,
    }

    impl Ml {
        fn new(rows: u32, dim: u32, seed: u32) -> Ml {
            let n = (rows * dim) as usize;
            let f = |i: usize, k: u32| ((i as u32).wrapping_mul(2_654_435_761).wrapping_add(seed * k) >> 8) as f32 / (1 << 24) as f32 * 4.0 - 2.0;
            Ml { rows, dim, x: (0..n).map(|i| f(i, 3)).collect(), w: (0..dim as usize).map(|i| 0.5 + f(i, 5).abs() * 0.5).collect(), up: (0..n).map(|i| f(i, 7)).collect(), bias: (0..n).map(|i| f(i, 11) * 0.25).collect() }
        }
        fn reference(&self) -> Vec<f32> {
            let y = rms_norm_cpu_ref(&self.x, &self.w, self.rows as usize, self.dim as usize, 1e-5);
            let s = silu_mul_cpu_ref(&y, &self.up);
            s.iter().zip(&self.bias).map(|(a, b)| a + b).collect()
        }
    }

    fn max_err(got: &[u8], want: &[f32]) -> f32 {
        got.chunks(4).zip(want).map(|(b, w)| (f32::from_le_bytes(b.try_into().unwrap()) - w).abs()).fold(0.0, f32::max)
    }

    struct Kernels {
        rms: PipelineId,
        silu: PipelineId,
        add: PipelineId,
        rms_l: makepad_shader::shader_ir_compute::ComputeLayout,
        silu_l: makepad_shader::shader_ir_compute::ComputeLayout,
        add_l: makepad_shader::shader_ir_compute::ComputeLayout,
    }

    fn register<T: NvTransport>(dev: &mut NvDevice<'_, T>) -> Kernels {
        let (rs, rms_l) = rms_norm_sass().unwrap();
        let (ss, silu_l) = silu_mul_sass().unwrap();
        let (_, _, add_l) = vec_add_ir().unwrap();
        let rk = dev.upload_sass(&rs).unwrap();
        let sk = dev.upload_sass(&ss).unwrap();
        let ak = dev.upload_sass(&vec_add_sass().unwrap()).unwrap();
        Kernels { rms: dev.register_kernel(rk), silu: dev.register_kernel(sk), add: dev.register_kernel(ak), rms_l, silu_l, add_l }
    }

    #[test]
    fn cmd_buffer_gpu_cmd_encoder_ml_pipeline_inline_sem_and_pinned_zero_copy() {
        let tx = SimNvTransport::default();
        let mut dev = NvDevice::probe_and_boot_with(&tx, None, NvConfig::mock()).unwrap();
        let k = register(&mut dev);
        let ml = Ml::new(4, 128, 1);
        let n = ml.rows * ml.dim;
        let bytes = 4 * u64::from(n);
        let [x, w, up, y, s] = [bytes, 4 * u64::from(ml.dim), bytes, bytes, bytes].map(|b| dev.alloc_vram(b, 256).unwrap());
        dev.dma_h2d(x, &f32_bytes(&ml.x)).unwrap();
        dev.dma_h2d(w, &f32_bytes(&ml.w)).unwrap();
        dev.dma_h2d(up, &f32_bytes(&ml.up)).unwrap();
        // The bias is read by the GPU straight from pinned system memory; the result lands in
        // another pinned buffer; the inline semaphore is a third.
        let bias = dev.alloc_pinned(bytes as usize, 0).unwrap();
        dev.pinned_write(bias.id, 0, &f32_bytes(&ml.bias)).unwrap();
        let out = dev.alloc_pinned(bytes as usize, 0).unwrap();
        let sem = dev.alloc_pinned(64, 0).unwrap();
        dev.pinned_write(sem.id, 0, &[0u8; 64]).unwrap();
        let c = dev.alloc_vram(bytes, 256).unwrap();

        let mut cb = NvCmdBuffer::new();
        cb.set_pipeline(k.rms);
        cb.set_root_data(&RootData::from_bytes(&rms_norm_params(&k.rms_l, x, w, y, ml.dim, 1e-5).unwrap()).unwrap());
        cb.dispatch(ml.rows, 1, 1);
        cb.barrier_all();
        cb.dispatch_signaling(k.silu, [n.div_ceil(64), 1, 1], &silu_mul_params(&k.silu_l, y, up, s, n).unwrap(), sem.gpu_va, 0xCAFE_0001);
        cb.sem_acquire_geq(sem.gpu_va, 0xCAFE_0001);
        cb.set_pipeline(k.add);
        cb.set_root_data(&RootData::from_bytes(&vec_add_params(&k.add_l, c, s, bias.gpu_va, n).unwrap()).unwrap());
        cb.dispatch(n.div_ceil(256), 1, 1);
        cb.barrier_all();
        cb.copy_buffer(out.gpu_va, c, bytes);
        assert_eq!((cb.len(), cb.error()), (7, None));

        let before = tx.with_hw(|hw, _| hw.stats);
        let f = dev.submit_cmd_buffer(&cb).unwrap();
        dev.wait_fence(f, 2000).unwrap();
        let after = tx.with_hw(|hw, _| hw.stats);
        assert_eq!(after.doorbells - before.doorbells, 1, "the whole pipeline behind one doorbell");
        assert_eq!(after.gp_entries - before.gp_entries, 1, "in one GPFIFO entry");
        assert_eq!(after.launches - before.launches, 3, "three grids ran");
        let mut word = [0u8; 8];
        dev.pinned_read(sem.id, 0, &mut word).unwrap();
        assert_eq!(u64::from_le_bytes(word), 0xCAFE_0001, "silu_mul's QMD released its semaphore");
        let mut got = vec![0u8; bytes as usize];
        dev.pinned_read(out.id, 0, &mut got).unwrap();
        let err = max_err(&got, &ml.reference());
        assert!(err <= 1e-5, "rms_norm -> silu_mul -> vec_add against the CPU: max error {err}");

        // A second submission reuses the rings (and the rising barrier value).
        let f = dev.submit_cmd_buffer(&cb).unwrap();
        dev.wait_fence(f, 2000).unwrap();
        assert_eq!(dev.mock().unwrap().barrier_seq, 4);

        // Fail-loud: a graphics call, an unknown pipeline, an empty buffer; nothing submitted.
        let doorbells = tx.with_hw(|hw, _| hw.stats.doorbells);
        let mut bad = NvCmdBuffer::new();
        bad.draw(3, 1, 0, 0);
        assert_eq!(dev.submit_cmd_buffer(&bad).err(), Some(NvError::InvalidArg("graphics/indirect cmd not supported on NVCEC0 compute encoder")));
        let mut bad = NvCmdBuffer::new();
        bad.dispatch_params(PipelineId(999), [1, 1, 1], &[]);
        assert!(dev.submit_cmd_buffer(&bad).is_err());
        let mut bad = NvCmdBuffer::new();
        bad.dispatch(1, 1, 1);
        assert!(bad.error().is_some(), "a dispatch before set_pipeline");
        assert!(dev.submit_cmd_buffer(&NvCmdBuffer::new()).is_err());
        assert_eq!(tx.with_hw(|hw, _| hw.stats.doorbells), doorbells, "a refused buffer rang nothing");

        for p in [x, w, up, y, s, c] {
            dev.free_vram(p).unwrap();
        }
        for p in [bias.id, out.id, sem.id] {
            dev.free_pinned(p).unwrap();
        }
        assert!(dev.free_pinned(sem.id).is_err(), "a double free");
        for p in [k.rms, k.silu, k.add] {
            dev.unregister_kernel(p).unwrap();
        }
        assert_eq!((dev.vram_live_allocs(), dev.pinned_live_count()), (0, 0));
        dev.shutdown().unwrap();
        assert_eq!(tx.live_dma_allocs(), 0);
        assert_eq!(tx.with_hw(|hw, _| hw.rm_object_count()), 0);
    }

    #[test]
    fn nv_graph_vram_capture_single_doorbell_replay_and_pipeline_refcount() {
        let tx = SimNvTransport::default();
        let mut dev = NvDevice::probe_and_boot_with(&tx, None, NvConfig::mock()).unwrap();
        let k = register(&mut dev);
        let ml = Ml::new(2, 96, 1);
        let n = ml.rows * ml.dim;
        let bytes = 4 * u64::from(n);
        let [x, w, up, y, s, bias, c] = [bytes, 4 * u64::from(ml.dim), bytes, bytes, bytes, bytes, bytes].map(|b| dev.alloc_vram(b, 256).unwrap());
        dev.dma_h2d(w, &f32_bytes(&ml.w)).unwrap();
        dev.dma_h2d(up, &f32_bytes(&ml.up)).unwrap();
        dev.dma_h2d(bias, &f32_bytes(&ml.bias)).unwrap();

        let mut cb = NvCmdBuffer::new();
        cb.dispatch_params(k.rms, [ml.rows, 1, 1], &rms_norm_params(&k.rms_l, x, w, y, ml.dim, 1e-5).unwrap());
        cb.barrier_all();
        cb.dispatch_params(k.silu, [n.div_ceil(64), 1, 1], &silu_mul_params(&k.silu_l, y, up, s, n).unwrap());
        cb.barrier_all();
        cb.dispatch_params(k.add, [n.div_ceil(256), 1, 1], &vec_add_params(&k.add_l, c, s, bias, n).unwrap());
        let vram_before = dev.vram_live_allocs();
        let graph = dev.instantiate_graph(&cb).unwrap();
        assert_eq!((graph.dispatch_count(), graph.copy_count()), (3, 0));
        assert_eq!(dev.vram_live_allocs(), vram_before + 3, "banks, QMDs and the pushbuffer in VRAM");
        assert!(crate::pushbuf::decode_gpfifo_entry(graph.entries[0]).0 >= crate::GPU_VA_VRAM && crate::pushbuf::decode_gpfifo_entry(graph.entries[0]).0 < 1 << 40, "the pushbuffer is in VRAM below 2^40");
        assert_eq!(dev.pipeline_graph_refs(k.rms), Some(1));
        assert_eq!(dev.unregister_kernel(k.silu).err(), Some(NvError::InvalidArg("pipeline still referenced by a live NvGraph")));

        for replay in 0..3u32 {
            let ml = Ml { x: Ml::new(ml.rows, ml.dim, 10 + replay).x, ..Ml::new(ml.rows, ml.dim, 1) };
            dev.dma_h2d(x, &f32_bytes(&ml.x)).unwrap();
            let before = tx.with_hw(|hw, _| hw.stats);
            let f = dev.launch_graph(&graph).unwrap();
            dev.wait_fence(f, 2000).unwrap();
            let after = tx.with_hw(|hw, _| hw.stats);
            assert_eq!(after.doorbells - before.doorbells, 1, "replay {replay}: one doorbell");
            assert_eq!(after.launches - before.launches, 3, "replay {replay}: three grids");
            let mut got = vec![0u8; bytes as usize];
            dev.dma_d2h(&mut got, c).unwrap();
            let err = max_err(&got, &ml.reference());
            assert!(err <= 1e-5, "replay {replay}: max error {err}");
        }
        dev.free_graph(graph).unwrap();
        assert_eq!(dev.pipeline_graph_refs(k.rms), Some(0));
        for p in [k.rms, k.silu, k.add] {
            dev.unregister_kernel(p).unwrap();
        }
        for p in [x, w, up, y, s, bias, c] {
            dev.free_vram(p).unwrap();
        }
        assert_eq!(dev.vram_live_allocs(), 0);
        dev.shutdown().unwrap();
        assert_eq!(tx.live_dma_allocs(), 0);
    }

    #[test]
    fn spill_graph_timeout_keeps_program_and_writable_scratch_until_recovery() {
        use crate::transport::tap::TapTransport;
        let sim = SimNvTransport::new(crate::mock_hw::MockConfig { sm_count: 2, ..Default::default() });
        let tx = TapTransport::new(&sim, false);
        let mut dev = NvDevice::probe_and_boot_with(&tx, None, NvConfig::mock()).unwrap();
        let initial = dev.free_vram_bytes();
        let id = dev.create_domain_channel().unwrap();
        let out = dev.alloc_vram(4096, 4096).unwrap();
        dev.map_domain_vram(id, out, 4096, true).unwrap();
        let mut kernel = dev.upload_sass(&canary_sass(0x5a5a).unwrap()).unwrap();
        kernel.desc.local_mem_bytes = 16;
        dev.map_domain_vram(id, kernel.program_va, 4096, false).unwrap();
        let pipe = dev.register_kernel(kernel.clone());
        let mut cmd = NvCmdBuffer::new();
        cmd.dispatch_params(pipe, [1; 3], &out.0.to_le_bytes());
        let graph = dev.create_domain_graph(id, &cmd).unwrap();
        let scratch: Vec<_> = graph.slabs.iter().filter(|s| dev.domain_va_walk(id, s.ptr.0).unwrap().3).collect();
        assert_eq!(scratch.len(), 1);
        assert_eq!(scratch[0].mapped, 16 * 1536 * 2);
        let va = scratch[0].ptr;
        kernel.desc.local_mem_bytes = 64;
        let f = dev.try_launch_kernel_on(id, &kernel, [1; 3], &out.0.to_le_bytes()).unwrap().unwrap();
        dev.wait_domain_fence(id, f, 100).unwrap();
        let store = dev.domain_local(id).unwrap().unwrap();
        assert_ne!(store.ptr, va);
        assert_eq!(store.layout.bytes, 64 * 1536 * 2);
        tx.hold_work.store(true, Ordering::Release);
        let f = dev.launch_domain_graph(id, &graph).unwrap();
        assert!(matches!(dev.free_graph(graph), Err(NvError::GspTimeout(_))));
        assert_eq!(dev.pipeline_graph_refs(pipe), Some(1));
        assert!(dev.domain_va_walk(id, va.0).unwrap().3);
        assert!(dev.release_domain_channel(id).is_err());
        tx.hold_work.store(false, Ordering::Release);
        let chan = &dev.domain(id).unwrap().chan;
        tx.bar0_write32(chan.doorbell_offset(), chan.token);
        assert_eq!(dev.domain_completed_fence(id), Ok(f));
        dev.reclaim_graphs().unwrap();
        assert_eq!(dev.pipeline_graph_refs(pipe), Some(0));
        assert!(dev.domain_va_walk(id, va.0).is_none());
        let mut result = [0; 4];
        dev.dma_d2h(&mut result, out).unwrap();
        assert_eq!(result, 0x5a5au32.to_le_bytes());
        dev.destroy_domain_channel(id).unwrap();
        dev.unregister_kernel(pipe).unwrap();
        dev.free_vram(out).unwrap();
        assert_eq!(dev.free_vram_bytes(), initial);
        dev.shutdown().unwrap();
        assert_eq!(sim.live_dma_allocs(), 0);
    }

    #[test]
    fn domain_graph_replays_three_thousand_resident_qmds_with_step_metadata() {
        let tx = SimNvTransport::default();
        let mut dev = NvDevice::probe_and_boot_with(&tx, None, NvConfig::mock()).unwrap();
        let id = dev.create_domain_channel().unwrap();
        let output = dev.alloc_vram_virtual(3000 * 4).unwrap();
        let result = output.gpu_ptr();
        dev.map_domain_vram(id, result, output.mapped_bytes(), true).unwrap();
        let slot = dev.alloc_pinned(4096, 0).unwrap();
        let metadata = dev.map_domain_pinned(id, slot.id).unwrap();
        let canary = dev.upload_sass(&canary_sass(0xc0ffee).unwrap()).unwrap();
        let add = dev.upload_sass(&vec_add_sass().unwrap()).unwrap();
        let (_, _, layout) = vec_add_ir().unwrap();
        for k in [&canary, &add] {
            dev.map_domain_vram(id, k.program_va, (k.code_len as u64).next_multiple_of(4096), false).unwrap();
        }
        let (canary, add) = (dev.register_kernel(canary), dev.register_kernel(add));
        let mut cmd = NvCmdBuffer::new();
        for i in 0..2999 {
            cmd.dispatch_params(canary, [1; 3], &(result.0 + 4 * i).to_le_bytes());
        }
        cmd.dispatch_params(add, [1; 3], &vec_add_params(&layout, GpuPtr(result.0 + 2999 * 4), metadata, metadata, 1).unwrap());
        let before = (dev.vram_live_allocs(), dev.free_vram_bytes());
        let graph = dev.create_domain_graph(id, &cmd).unwrap();
        assert_eq!(graph.dispatch_count(), 3000);
        assert!(graph.pushbuf_entries() > 1);
        for slab in &graph.slabs {
            assert!(matches!(dev.domain_va_walk(id, slab.ptr.0), Some((crate::GmmuAperture::VidMem, _, _, false))));
        }
        assert!(dev.launch_graph(&graph).is_err());
        assert!(dev.launch_domain_graph(DomainChannelId(id.0 + 1), &graph).is_err());
        assert!(dev.release_domain_channel(id).is_err());
        assert_eq!(dev.pipeline_graph_refs(canary), Some(1));
        for step in [4.5f32, 7.25] {
            let stats = tx.with_hw(|hw, _| hw.stats);
            dev.patch_domain_graph_metadata(&graph, slot.id, 0, &step.to_le_bytes()).unwrap();
            let last = dev.domain_last_fence(id).unwrap();
            let f = dev.launch_domain_graph(id, &graph).unwrap();
            assert_eq!(f, last + 1);
            dev.wait_domain_fence(id, f, 2000).unwrap();
            let after = tx.with_hw(|hw, _| hw.stats);
            assert_eq!(after.doorbells - stats.doorbells, 1);
            assert_eq!(after.launches - stats.launches, 3000);
            assert_eq!(after.gp_entries - stats.gp_entries, graph.pushbuf_entries() as u32 + 1);
            let d = dev.domain(id).unwrap();
            assert_eq!((d.qmd_put, d.cbuf0_put), (0, 0));
            let mut out = vec![0; 3000 * 4];
            dev.dma_d2h(&mut out, result).unwrap();
            assert!(out[..2999 * 4].chunks_exact(4).all(|b| b == 0xc0ffeeu32.to_le_bytes()));
            assert_eq!(out[2999 * 4..], (2.0 * step).to_le_bytes());
        }
        dev.free_graph(graph).unwrap();
        assert_eq!((dev.vram_live_allocs(), dev.free_vram_bytes()), before);
        dev.destroy_domain_channel(id).unwrap();
        for p in [canary, add] { dev.unregister_kernel(p).unwrap(); }
        dev.free_pinned(slot.id).unwrap();
        dev.free_vram_virtual(output).unwrap();
        assert_eq!(dev.vram_live_allocs(), 0);
        dev.shutdown().unwrap();
        assert_eq!(tx.live_dma_allocs(), 0);
    }

    #[test]
    fn nv_graph_self_resetting_barrier_and_root_data_bounds_and_word_count() {
        use crate::pushbuf::*;
        let tx = SimNvTransport::default();
        let mut dev = NvDevice::probe_and_boot_with(&tx, None, NvConfig::mock()).unwrap();
        let (_, _, layout) = vec_add_ir().unwrap();
        let add = dev.upload_sass(&vec_add_sass().unwrap()).unwrap();
        let add = dev.register_kernel(add);
        let n = 300u32;
        let bytes = 4 * u64::from(n);
        let [a, b, c, d, e] = [bytes; 5].map(|x| dev.alloc_vram(x, 256).unwrap());
        let (va, vb) = vec_add_inputs(n);
        dev.dma_h2d(a, &f32_bytes(&va)).unwrap();
        dev.dma_h2d(b, &f32_bytes(&vb)).unwrap();

        // c = a + b; then c -> d (linear), c -> e (2D), a memset over the head of e, and a
        // second add c = d + b: three barriers in one graph.
        let mut cb = NvCmdBuffer::new();
        cb.dispatch_params(add, [n.div_ceil(256), 1, 1], &vec_add_params(&layout, c, a, b, n).unwrap());
        cb.barrier_all();
        cb.copy_buffer(d, c, bytes);
        cb.copy_2d(c, 400, e, 400, 400, 3);
        cb.barrier_all();
        cb.memset32(e, 0x1234_5678, 4);
        cb.barrier_all();
        cb.dispatch_params(add, [n.div_ceil(256), 1, 1], &vec_add_params(&layout, c, d, b, n).unwrap());
        let graph = dev.instantiate_graph(&cb).unwrap();
        assert_eq!(graph.pushbuf_dwords() as usize, encoded_pushbuf_words(&cb, true), "the counted graph words are the encoded ones");

        // The graph's own pushbuffer, read back from VRAM: each barrier is the 0 -> 1 -> 0 pair.
        let mut raw = vec![0u8; 4 * graph.pushbuf_dwords() as usize];
        dev.dma_d2h(&mut raw, GpuPtr(crate::pushbuf::decode_gpfifo_entry(graph.entries[0]).0)).unwrap();
        let words: Vec<u32> = raw.chunks(4).map(|w| u32::from_le_bytes(w.try_into().unwrap())).collect();
        let m = decode_methods(&words).unwrap();
        let sem_va = dev.mock().unwrap().chan.sem.va + SEM_OFF_GRAPH_BARRIER;
        let ops: Vec<(u64, u32)> = (4..m.len())
            .filter(|&i| m[i].1 == NVC96F_SEM_EXECUTE)
            .map(|i| {
                assert_eq!(m[i - 4].2 as u64 | (m[i - 3].2 as u64) << 32, sem_va, "every graph semaphore is the graph barrier word");
                (m[i - 2].2 as u64 | (m[i - 1].2 as u64) << 32, m[i].2)
            })
            .collect();
        let rel = SEM_EXECUTE_OPERATION_RELEASE | SEM_EXECUTE_PAYLOAD_SIZE_64BIT | SEM_EXECUTE_RELEASE_WFI_EN;
        let acq = SEM_EXECUTE_OPERATION_ACQUIRE | SEM_EXECUTE_PAYLOAD_SIZE_64BIT;
        let one_barrier = [(1, rel), (1, acq), (0, rel), (0, acq)];
        assert_eq!(ops, one_barrier.repeat(3), "three self-resetting barriers, nothing else on the host semaphore");

        for replay in 0..3 {
            let f = dev.launch_graph(&graph).unwrap();
            dev.wait_fence(f, 2000).unwrap();
            assert_eq!(dev.mock().unwrap().chan.sem.buf.read_u64(SEM_OFF_GRAPH_BARRIER as usize).unwrap(), 0, "replay {replay}: the barrier word is back to 0");
            let mut got = vec![0u8; bytes as usize];
            dev.dma_d2h(&mut got, c).unwrap();
            for i in 0..n as usize {
                let v = f32::from_le_bytes(got[4 * i..4 * i + 4].try_into().unwrap());
                assert_eq!(v.to_bits(), (va[i] + vb[i] + vb[i]).to_bits(), "replay {replay}: c[{i}]");
            }
        }
        dev.free_graph(graph).unwrap();

        // Root data past its 128 bytes is refused at record time; nothing dispatches.
        let mut bad = NvCmdBuffer::new();
        bad.set_pipeline(add);
        bad.set_root_data(&RootData { bytes: [0; 128], len: 200 });
        bad.dispatch(1, 1, 1);
        assert_eq!(bad.error(), Some(&NvError::InvalidArg("root data length past RootData::MAX_BYTES")));
        // And a root whose length went past 128 by another path is refused at dispatch.
        let mut forged = NvCmdBuffer::new();
        forged.set_pipeline(add);
        forged.current_root.len = 129;
        forged.dispatch(1, 1, 1);
        assert!(forged.is_empty() && forged.error().is_some(), "no dispatch slices past the root block");
        assert!(dev.submit_cmd_buffer(&forged).is_err());
        let doorbells = tx.with_hw(|hw, _| hw.stats.doorbells);
        assert!(dev.submit_cmd_buffer(&bad).is_err());
        assert_eq!(tx.with_hw(|hw, _| hw.stats.doorbells), doorbells);

        // The count matches the encoding for all seven commands, both barrier kinds, and a
        // linear copy past one engine line.
        let mut all = NvCmdBuffer::new();
        all.dispatch_params(add, [1, 1, 1], &vec_add_params(&layout, c, a, b, n).unwrap());
        all.copy_buffer(d, c, bytes);
        all.copy_buffer(GpuPtr(crate::GPU_VA_VRAM), GpuPtr(crate::GPU_VA_VRAM), u64::from(CE_MAX_LINE) * 2 + 1);
        all.copy_2d(c, 400, e, 400, 400, 3);
        all.memset32(e, 0, 4);
        all.sem_release(GpuPtr(sem_va), 5, true);
        all.sem_acquire_geq(GpuPtr(sem_va), 5);
        all.barrier_all();
        assert_eq!(all.len(), 8);
        let (prepared, _) = dev.prepare(&all, None).unwrap();
        for (graph, barrier) in [(false, Barrier::Rising(0x1000)), (true, Barrier::SelfReset(0x1000))] {
            let seq = dev.mock().unwrap().barrier_seq;
            let (pb, _, _) = dev.encode(&all, &prepared, &Placement { qmd_va: 0, cbuf0_va: 0, barrier }, &mut Vec::new()).unwrap();
            dev.mock_mut().unwrap().barrier_seq = seq;
            assert_eq!(encoded_pushbuf_words(&all, graph), pb.words.len(), "graph {graph}");
        }
        assert_eq!(ce_copy_words(u64::from(CE_MAX_LINE) * 2 + 1), 27);

        dev.unregister_kernel(add).unwrap();
        for p in [a, b, c, d, e] {
            dev.free_vram(p).unwrap();
        }
        assert_eq!(dev.vram_live_allocs(), 0);
        dev.shutdown().unwrap();
        assert_eq!(tx.live_dma_allocs(), 0);
    }
}
