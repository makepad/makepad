//! Batched submission: an `NvCmdBuffer` records dispatches, copies, memsets, semaphores and
//! barriers (it is the HAL's `GpuCmdEncoder` for compute), and `NvDevice::submit_cmd_buffer`
//! sends all of it as one pushbuffer segment: one GPFIFO entry, one doorbell, one fence.
//!
//! `NvDevice::instantiate_graph` goes further: the constant banks, the QMDs and the pushbuffer
//! itself are written once into VRAM, and `launch_graph` replays the whole graph with two GPFIFO
//! entries (the graph, then a small fence tail) behind one doorbell, with no QMD built, no bank
//! copied and nothing allocated per replay.
//!
//! The channel's semaphore page: `+0x00` the fence timeline, `+0x10` `submit_cmd_buffer`'s
//! barrier word (a rising value), `+0x20` the graphs' barrier word: every graph barrier takes it
//! `0 -> 1 -> 0` (each step a wait-for-idle release and an equality acquire), so it is 0 between
//! barriers and between replays, and no later barrier or replay can pass on a stale 1.

use crate::ce::{ce_copy, ce_copy_2d, ce_memset32, CE_MAX_LINE};
use crate::launch::build_cbuf0;
use crate::pushbuf::{Channel, PushBuf};
use crate::qmd::QmdV5;
use crate::{GpuPtr, NvDevice, NvError, NvTransport, PipelineId, Ring};
use makepad_os_core::gpu_types::{GpuCmdEncoder, RenderPassDesc, RootData, TexId};
use makepad_os_nv_sass::QmdKernelDesc;
use std::sync::atomic::{fence, Ordering};

/// Offsets in the channel's semaphore page.
pub const SEM_OFF_BARRIER: u64 = 0x10;
pub const SEM_OFF_GRAPH_BARRIER: u64 = 0x20;
/// Words the fence tail (a 64-bit release with wait-for-idle and the non-stall interrupt)
/// takes.
const FENCE_TAIL_WORDS: usize = 8;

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

/// A command graph in VRAM: replayed by `NvDevice::launch_graph`, freed by `free_graph`.
#[derive(Debug)]
pub struct NvGraph {
    pub(crate) pb_va: GpuPtr,
    pub(crate) pb_dwords: u32,
    pub(crate) qmd_va: Option<GpuPtr>,
    pub(crate) cbuf0_va: Option<GpuPtr>,
    pub(crate) pipelines: Vec<PipelineId>,
    pub(crate) dispatch_count: u32,
    pub(crate) copy_count: u32,
}

impl NvGraph {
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
    fn prepare(&self, cmd: &NvCmdBuffer) -> Result<(Vec<Prepared>, u32), NvError> {
        if self.faulted.is_some() {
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
                    let cbuf0 = build_cbuf0(&k.desc, *grid, params)?;
                    // The QMD's own checks, at a stand-in bank address.
                    QmdV5::from_desc(k.program_va, &k.desc, *grid, GpuPtr(0), k.desc.cbuf0_size, *inline_sem)?;
                    local = local.max(k.desc.local_mem_bytes);
                    out.push(Prepared { program_va: k.program_va, desc: k.desc.clone(), grid: *grid, cbuf0, inline_sem: *inline_sem });
                }
                NvCmd::Copy2D { src, src_pitch, dst, dst_pitch, width_bytes, height_lines } => {
                    ce_copy_2d(&mut PushBuf::new(), src.0, *src_pitch, dst.0, *dst_pitch, *width_bytes, *height_lines)?;
                }
                NvCmd::CopyBuffer { bytes: 0, .. } | NvCmd::Memset32 { count: 0, .. } => return Err(NvError::InvalidArg("a copy or memset of nothing")),
                NvCmd::SemRelease { addr, .. } | NvCmd::SemAcquireGeq { addr, .. } if addr.0 % 8 != 0 => return Err(NvError::InvalidArg("a semaphore not 8-byte aligned")),
                _ => {}
            }
        }
        Ok((out, local))
    }

    /// Pass 2: the pushbuffer, with the QMDs at `place.qmd_va` (256 bytes each) and the banks
    /// from `place.cbuf0_va` (each rounded to 256), in order. Returns the pushbuffer and each
    /// dispatch's `(QMD, bank)` bytes and offsets.
    fn encode(&mut self, cmd: &NvCmdBuffer, prepared: &[Prepared], place: &Placement) -> Result<(PushBuf, Vec<(usize, [u8; 256], usize)>), NvError> {
        let mut pb = PushBuf::new();
        let mut images = Vec::new();
        let (mut qmd_off, mut cb_off, mut k) = (0usize, 0usize, 0usize);
        for c in &cmd.cmds {
            match c {
                NvCmd::Dispatch { .. } => {
                    let p = &prepared[k];
                    k += 1;
                    let cbuf0_va = GpuPtr(place.cbuf0_va + cb_off as u64);
                    let qmd = QmdV5::from_desc(p.program_va, &p.desc, p.grid, cbuf0_va, p.desc.cbuf0_size, p.inline_sem)?;
                    images.push((qmd_off, qmd.to_bytes(), cb_off));
                    pb.launch_qmd(place.qmd_va + qmd_off as u64);
                    qmd_off += 256;
                    cb_off += p.cbuf0.len().next_multiple_of(256);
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
                        self.barrier_seq += 1;
                        pb.sem_release(va, self.barrier_seq, true).sem_acquire_geq(va, self.barrier_seq);
                    }
                    Barrier::SelfReset(va) => {
                        pb.sem_release(va, 1, true).sem_acquire_eq(va, 1).sem_release(va, 0, true).sem_acquire_eq(va, 0);
                    }
                },
            }
        }
        Ok((pb, images))
    }

    fn bank_bytes(prepared: &[Prepared]) -> (usize, usize) {
        (256 * prepared.len(), prepared.iter().map(|p| p.cbuf0.len().next_multiple_of(256)).sum())
    }

    /// Sends everything `cmd` recorded as ONE pushbuffer segment: one GPFIFO entry, one
    /// doorbell, one fence (returned). Nothing is written to the rings unless every command
    /// checked out.
    pub fn submit_cmd_buffer(&mut self, cmd: &NvCmdBuffer) -> Result<u64, NvError> {
        let (prepared, local) = self.prepare(cmd)?;
        let (qmd_bytes, cb_bytes) = Self::bank_bytes(&prepared);
        if qmd_bytes > self.qmd_ring.buf.len() || cb_bytes > self.cbuf0_ring.buf.len() {
            return Err(NvError::InvalidArg("a command buffer with more dispatches than its rings hold"));
        }
        // The size check, counted (method counts do not depend on addresses).
        let words = encoded_pushbuf_words(cmd, false).saturating_add(FENCE_TAIL_WORDS);
        if words.checked_mul(4).is_none_or(|b| b > self.chan.pb.buf.len()) {
            return Err(NvError::InvalidArg("a command buffer larger than the pushbuffer"));
        }
        if local > 0 {
            self.ensure_local_mem(local)?;
        }
        // Both spans contiguous: a span that would wrap waits for the GPU once and starts over.
        let qmd_wraps = self.qmd_put + qmd_bytes > self.qmd_ring.buf.len();
        let cb_wraps = self.cbuf0_put + cb_bytes > self.cbuf0_ring.buf.len();
        if qmd_wraps || cb_wraps {
            self.drain()?;
            if qmd_wraps {
                self.qmd_put = 0;
            }
            if cb_wraps {
                self.cbuf0_put = 0;
            }
        }
        let (qmd_at, cb_at) = (self.qmd_put, self.cbuf0_put);
        let place = Placement { qmd_va: self.qmd_ring.va + qmd_at as u64, cbuf0_va: self.cbuf0_ring.va + cb_at as u64, barrier: Barrier::Rising(self.chan.sem.va + SEM_OFF_BARRIER) };
        let (pb, images) = self.encode(cmd, &prepared, &place)?;
        for ((qoff, qmd, coff), p) in images.iter().zip(&prepared) {
            self.cbuf0_ring.buf.write(cb_at + coff, &p.cbuf0)?;
            self.qmd_ring.buf.write(qmd_at + qoff, qmd)?;
        }
        self.qmd_put = qmd_at + qmd_bytes;
        self.cbuf0_put = cb_at + cb_bytes;
        self.submit(pb)
    }

    /// Captures `cmd` into VRAM (banks, QMDs and the pushbuffer, which addresses them there)
    /// for replay by `launch_graph`. The pipelines it uses cannot be unregistered while it
    /// lives.
    pub fn instantiate_graph(&mut self, cmd: &NvCmdBuffer) -> Result<NvGraph, NvError> {
        let (prepared, local) = self.prepare(cmd)?;
        if local > 0 {
            self.ensure_local_mem(local)?;
        }
        let (qmd_bytes, cb_bytes) = Self::bank_bytes(&prepared);
        let mut allocs: Vec<GpuPtr> = Vec::new();
        let r = (|| -> Result<NvGraph, NvError> {
            let mut slab = |dev: &mut Self, bytes: usize| -> Result<Option<GpuPtr>, NvError> {
                if bytes == 0 {
                    return Ok(None);
                }
                let p = dev.alloc_vram(bytes as u64, 256)?;
                allocs.push(p);
                Ok(Some(p))
            };
            let qmd_va = slab(self, qmd_bytes)?;
            let cbuf0_va = slab(self, cb_bytes)?;
            let place = Placement {
                qmd_va: qmd_va.map_or(0, |p| p.0),
                cbuf0_va: cbuf0_va.map_or(0, |p| p.0),
                barrier: Barrier::SelfReset(self.chan.sem.va + SEM_OFF_GRAPH_BARRIER),
            };
            let (pb, images) = self.encode(cmd, &prepared, &place)?;
            if pb.words.is_empty() {
                return Err(NvError::InvalidArg("a graph with no methods"));
            }
            let pb_va = slab(self, 4 * pb.words.len())?.ok_or(NvError::InvalidArg("a graph with no methods"))?;
            // Every slab below 2^40: a GPFIFO entry can point at it.
            crate::pushbuf::gpfifo_entry(pb_va.0, pb.words.len() as u32)?;
            if let (Some(q), Some(c)) = (qmd_va, cbuf0_va) {
                let mut qmds = vec![0u8; qmd_bytes];
                let mut banks = vec![0u8; cb_bytes];
                for ((qoff, qmd, coff), p) in images.iter().zip(&prepared) {
                    qmds[*qoff..qoff + 256].copy_from_slice(qmd);
                    banks[*coff..coff + p.cbuf0.len()].copy_from_slice(&p.cbuf0);
                }
                self.dma_h2d(q, &qmds)?;
                self.dma_h2d(c, &banks)?;
            }
            self.dma_h2d(pb_va, &pb.bytes())?;
            let mut pipelines: Vec<PipelineId> = Vec::new();
            let mut copies = 0;
            for c in &cmd.cmds {
                match c {
                    NvCmd::Dispatch { pipeline, .. } if !pipelines.contains(pipeline) => pipelines.push(*pipeline),
                    NvCmd::CopyBuffer { .. } | NvCmd::Copy2D { .. } | NvCmd::Memset32 { .. } => copies += 1,
                    _ => {}
                }
            }
            Ok(NvGraph { pb_va, pb_dwords: pb.words.len() as u32, qmd_va, cbuf0_va, pipelines, dispatch_count: prepared.len() as u32, copy_count: copies })
        })();
        match r {
            Ok(g) => {
                for p in &g.pipelines {
                    if let Some(e) = self.pipelines.get_mut(&p.0) {
                        e.graph_refs += 1;
                    }
                }
                Ok(g)
            }
            Err(e) => {
                // The uploads that ran were waited for; nothing of the graph is left in VRAM.
                for p in allocs {
                    let _ = self.free_vram(p);
                }
                Err(e)
            }
        }
    }

    /// Replays `graph`: two GPFIFO entries (the graph's pushbuffer in VRAM, then a fence tail)
    /// behind ONE doorbell. Returns the fence.
    pub fn launch_graph(&mut self, graph: &NvGraph) -> Result<u64, NvError> {
        if self.faulted.is_some() {
            return Err(NvError::Mmu("the channel stopped on a GPU MMU fault"));
        }
        let value = self.next_fence;
        let mut tail = PushBuf::new();
        tail.sem_release(self.chan.sem.va, value, true).non_stall_interrupt();
        let at = self.ring_room(Ring::Push, tail.words.len() * 4)?;
        self.chan.pb.buf.write(at, &tail.bytes())?;
        if gpfifo_free_entries(&self.chan) < 2 {
            self.drain()?;
        }
        self.chan.push_entry(graph.pb_va.0, graph.pb_dwords)?;
        self.chan.push_entry(self.chan.pb.va + at as u64, tail.words.len() as u32)?;
        fence(Ordering::Release);
        self.chan.write_gp_put()?;
        fence(Ordering::SeqCst);
        self.tx.bar0_write32(self.chan.doorbell_offset(), self.chan.token);
        self.next_fence += 1;
        self.last_fence = value;
        Ok(value)
    }

    /// Waits for the GPU, drops the graph's hold on its pipelines and frees its VRAM.
    pub fn free_graph(&mut self, graph: NvGraph) -> Result<(), NvError> {
        let idle = self.drain();
        for p in &graph.pipelines {
            if let Some(e) = self.pipelines.get_mut(&p.0) {
                e.graph_refs = e.graph_refs.saturating_sub(1);
            }
        }
        let mut r = idle;
        for p in [Some(graph.pb_va), graph.qmd_va, graph.cbuf0_va].into_iter().flatten() {
            let f = self.free_vram(p);
            r = r.and(f);
        }
        r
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
        assert_eq!(dev.barrier_seq, 4);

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
        assert!(graph.pb_va.0 >= crate::GPU_VA_VRAM && graph.pb_va.0 < 1 << 40, "the pushbuffer is in VRAM below 2^40");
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
        dev.dma_d2h(&mut raw, graph.pb_va).unwrap();
        let words: Vec<u32> = raw.chunks(4).map(|w| u32::from_le_bytes(w.try_into().unwrap())).collect();
        let m = decode_methods(&words).unwrap();
        let sem_va = dev.chan.sem.va + SEM_OFF_GRAPH_BARRIER;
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
            assert_eq!(dev.chan.sem.buf.read_u64(SEM_OFF_GRAPH_BARRIER as usize).unwrap(), 0, "replay {replay}: the barrier word is back to 0");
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
        let (prepared, _) = dev.prepare(&all).unwrap();
        for (graph, barrier) in [(false, Barrier::Rising(0x1000)), (true, Barrier::SelfReset(0x1000))] {
            let seq = dev.barrier_seq;
            let (pb, _) = dev.encode(&all, &prepared, &Placement { qmd_va: 0, cbuf0_va: 0, barrier }).unwrap();
            dev.barrier_seq = seq;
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
