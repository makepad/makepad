//! xHCI transfer engines: Control IN/OUT, Bulk IN/OUT (64 KiB boundary split, ZLP, two-event
//! short packet, STALL recovery), Interrupt IN/OUT, Isochronous IN/OUT streaming rings, and
//! `Configure Endpoint` Drop+Add alternate-setting switching.

use super::client::{IsochDone, PipeId, UsbHostClient};
use super::trb::{
    self, endpoint_context, slot_context, Ring, Trb, CC_CONTEXT_STATE, CC_DATA_BUFFER, CC_ISOCH_OVERRUN, CC_MISSED_SERVICE, CC_RING_OVERRUN, CC_RING_UNDERRUN, CC_SHORT_PACKET, CC_STALL, CC_SUCCESS,
    PAGE, RING_TRBS, TRB_CHAIN, TRB_DIR_IN, TRB_IDT, TRB_IOC, TRB_ISP, TRB_SIA,
};
use super::{grab, put_words, Await, Controller, Env, Fault, CONTROL_NS};
use crate::drv::{Clock, DmaAlloc, DmaMem, Mmio};
use crate::safe_hw::{IsochPacketMeta, IsochStatus, IsochStreamConfig, IsochStreamId};
use crate::usb::{EndpointDesc, SetupPacket, SsEpCompanionDesc, TransferType, UsbSpeed};
use crate::virtio::VirtioInputEvent;

/// Maximum client-configured endpoints across all slots on one host controller.
pub const MAX_CLIENT_PIPES: usize = 48;

/// Default Bulk DMA buffer size per pipe (16 KiB).
const BULK_BUF_BYTES: usize = 16 * 1024;
/// Default Interrupt DMA buffer size per pipe (4 KiB).
const INT_BUF_BYTES: usize = PAGE;
/// Per-slot metadata stride appended inside an Isoch DMA slab (8 bytes per packet slot).
const ISOCH_META_BYTES: usize = 8;
/// Stack scratch size for Isoch IN/OUT callback transfers.
const ISOCH_SCRATCH_BYTES: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PipeState {
    Running,
    Halted,
    /// One polled transfer, in or out, is owned by the controller at this ring index.
    InterruptPending(u16),
    /// The data stays in the pipe's DMA buffer until its caller consumes it.
    InterruptReady { code: u8, residual: u16 },
}

/// One client-configured endpoint pipe (Bulk IN/OUT, Interrupt IN/OUT, or Isoch IN/OUT).
pub(crate) struct Pipe<B: DmaMem> {
    pub(crate) slot: u8,
    pub(crate) dci: u8,
    pub(crate) address: u8,
    pub(crate) interface: u8,
    pub(crate) transfer_type: TransferType,
    pub(crate) state: PipeState,
    /// Bytes of the last read `poll_interrupt_in` armed.
    pub(crate) armed: u16,
    pub(crate) dir_in: bool,
    pub(crate) isoch_active: bool,
    /// `true` if `open_isoch_stream` itself added the endpoint to xHCI (so `close_isoch_stream` drops it).
    pub(crate) owned_by_stream: bool,
    pub(crate) ring_packets: u8,
    pub(crate) ioc_stride: u8,
    pub(crate) prime: u8,
    pub(crate) tail_slot: u8,
    pub(crate) head_slot: u8,
    pub(crate) in_flight: u8,
    pub(crate) ready_head: u8,
    pub(crate) ready_count: u8,
    pub(crate) ioc_counter: u8,
    pub(crate) max_packet: u16,
    pub(crate) max_esit: u16,
    pub(crate) slot_stride: u16,
    pub(crate) head_trb: u16,
    pub(crate) ring: Ring<B>,
    pub(crate) buf: B,
}

/// Queued Isoch transfer event captured during `drain()` and processed in FIFO order by `service()`.
#[derive(Clone, Copy, Default)]
pub(crate) struct IsochEvent {
    pub(crate) pipe_idx: u8,
    pub(crate) code: u8,
    pub(crate) mfindex: u16,
    pub(crate) residual: u32,
    pub(crate) trb_param: u64,
}

const fn isoch_status_from_code(code: u8) -> IsochStatus {
    match code {
        CC_SUCCESS => IsochStatus::Ok,
        CC_SHORT_PACKET => IsochStatus::ShortPacket,
        CC_MISSED_SERVICE | CC_ISOCH_OVERRUN => IsochStatus::MissedService,
        CC_RING_UNDERRUN => IsochStatus::Underrun,
        CC_RING_OVERRUN => IsochStatus::Overrun,
        other => IsochStatus::BusError(other),
    }
}

const fn encode_isoch_status(status: IsochStatus) -> (u8, u8) {
    match status {
        IsochStatus::Ok => (0, 0),
        IsochStatus::ShortPacket => (1, 0),
        IsochStatus::MissedService => (2, 0),
        IsochStatus::Underrun => (3, 0),
        IsochStatus::Overrun => (4, 0),
        IsochStatus::BusError(code) => (5, code),
    }
}

const fn decode_isoch_status(tag: u8, code: u8) -> IsochStatus {
    match tag {
        0 => IsochStatus::Ok,
        1 => IsochStatus::ShortPacket,
        2 => IsochStatus::MissedService,
        3 => IsochStatus::Underrun,
        4 => IsochStatus::Overrun,
        _ => IsochStatus::BusError(code),
    }
}

fn next_ring_idx(idx: u16) -> u16 {
    let n = idx + 1;
    if usize::from(n) >= RING_TRBS - 1 {
        0
    } else {
        n
    }
}

impl<B: DmaMem> Pipe<B> {
    fn meta_base(&self) -> usize {
        usize::from(self.ring_packets) * usize::from(self.slot_stride)
    }

    fn write_slot_meta(&self, slot_idx: u8, len: u16, mfindex: u16, status: IsochStatus) {
        let off = self.meta_base() + usize::from(slot_idx) * ISOCH_META_BYTES;
        if off + ISOCH_META_BYTES > self.buf.len() {
            return;
        }
        let (tag, code) = encode_isoch_status(status);
        let w0 = u32::from(len) | (u32::from(mfindex) << 16);
        let w1 = u32::from(tag) | (u32::from(code) << 8);
        self.buf.w32(off, w0);
        self.buf.w32(off + 4, w1);
    }

    fn read_slot_meta(&self, slot_idx: u8) -> IsochPacketMeta {
        let off = self.meta_base() + usize::from(slot_idx) * ISOCH_META_BYTES;
        if off + ISOCH_META_BYTES > self.buf.len() {
            return IsochPacketMeta { len: 0, mfindex: 0, status: IsochStatus::BusError(0) };
        }
        let w0 = self.buf.r32(off);
        let w1 = self.buf.r32(off + 4);
        IsochPacketMeta {
            len: w0 as u16,
            mfindex: (w0 >> 16) as u16,
            status: decode_isoch_status(w1 as u8, (w1 >> 8) as u8),
        }
    }

    /// Reads one Isoch TD starting at `start_trb` from the transfer ring buffer.
    /// Returns `(next_td_start_trb, total_td_len, matched_cum_end_opt)` where `matched_cum_end_opt`
    /// is `Some(cum_end_of_matched_trb)` if `needle_bus` matched one of this TD's TRBs.
    fn inspect_td(&self, start_trb: u16, needle_bus: u64) -> (u16, u32, Option<u32>) {
        let mut idx = start_trb;
        let mut total = 0u32;
        let mut matched = None;
        for _ in 0..8 {
            let bus = self.ring.trb_bus(usize::from(idx));
            let t = self.ring.read_trb(usize::from(idx));
            let len = t.status & 0x1_FFFF;
            total = total.saturating_add(len);
            if bus == needle_bus {
                matched = Some(total);
            }
            idx = next_ring_idx(idx);
            if t.control & TRB_CHAIN == 0 {
                break;
            }
        }
        (idx, total, matched)
    }

    /// Enqueues one Isoch packet TD for `slot_idx` (`len` bytes, `TRB_SIA` when `frame_id.is_none()`),
    /// splitting cleanly at 64 KiB physical boundaries when `len > 4096`.
    fn push_isoch_td(&mut self, slot_idx: u8, len: usize, frame_id: Option<u16>, ioc: bool) {
        let base_off = usize::from(slot_idx) * usize::from(self.slot_stride);
        let mps = u32::from(self.max_packet).max(1);
        let frame_ctrl = match frame_id {
            Some(fid) => u32::from(fid & 0x7FF) << 20,
            None => TRB_SIA,
        };
        let isp = if self.dir_in { TRB_ISP } else { 0 };
        if len == 0 {
            let ctrl = trb::ISOCH << 10 | frame_ctrl | isp | if ioc { TRB_IOC } else { 0 };
            self.ring.push(Trb { param: 0, status: 0, control: ctrl });
            return;
        }
        let mut cur = self.buf.bus() + base_off as u64;
        let mut rem = len;
        let mut first = true;
        while rem > 0 {
            let max_chunk = (0x1_0000u64 - (cur & 0xFFFF)) as usize;
            let chunk = rem.min(max_chunk).min(0x1_0000);
            let rem_after = rem - chunk;
            let last = rem_after == 0;
            let td_size = if last { 0 } else { (rem_after as u32).div_ceil(mps).min(31) << 17 };
            let kind = if first { trb::ISOCH } else { trb::NORMAL };
            let mut ctrl = kind << 10 | isp;
            if first {
                ctrl |= frame_ctrl;
            }
            if !last {
                ctrl |= TRB_CHAIN;
            } else if ioc {
                ctrl |= TRB_IOC;
            }
            self.ring.push(Trb { param: cur, status: (chunk as u32) | td_size, control: ctrl });
            cur += chunk as u64;
            rem = rem_after;
            first = false;
        }
    }
}

fn compute_isoch_max_esit(speed: UsbSpeed, cfg: &IsochStreamConfig) -> u16 {
    if cfg.bytes_per_interval > 0 {
        return cfg.bytes_per_interval;
    }
    let mps = u32::from(cfg.max_packet & 0x7FF).max(1);
    let burst = u32::from(cfg.max_burst) + 1;
    let mult = if speed.is_super() { u32::from(cfg.mult & 3) + 1 } else { 1 };
    mps.saturating_mul(burst).saturating_mul(mult).min(0xFFFF) as u16
}

fn compute_isoch_ioc_stride(speed: UsbSpeed, b_interval: u8) -> u8 {
    match speed {
        UsbSpeed::Full | UsbSpeed::Low => 1,
        _ => {
            let xhci_interval = u32::from(b_interval.clamp(1, 16)) - 1;
            8u32.checked_shr(xhci_interval).unwrap_or(0).clamp(1, 8) as u8
        }
    }
}

fn compute_isoch_slot_stride(max_esit: u16) -> u16 {
    let n = usize::from(max_esit).max(1);
    if n <= 4096 {
        n.next_power_of_two().clamp(64, 4096) as u16
    } else {
        n.next_multiple_of(64).min(u16::MAX as usize) as u16
    }
}

impl<M: Mmio, A: DmaAlloc> Controller<M, A> {
    // --- Control transfers (IN and OUT) ----------------------------------------------------------

    /// Internal control transfer using `self.xfer` directly (for enumeration, hubs, boot HID).
    pub(crate) fn control<C: Clock, F: FnMut(VirtioInputEvent), H: UsbHostClient>(
        &mut self,
        env: &mut Env<'_, A, C, F, H>,
        slot: u8,
        setup: SetupPacket,
    ) -> Result<usize, Fault> {
        self.control_raw(env, slot, setup, None, CONTROL_NS)
    }

    /// Class-driver Control IN or OUT transfer with caller-provided buffer and timeout.
    pub(crate) fn control_xfer<C: Clock, F: FnMut(VirtioInputEvent), H: UsbHostClient>(
        &mut self,
        env: &mut Env<'_, A, C, F, H>,
        slot: u8,
        setup: SetupPacket,
        data: &mut [u8],
        timeout_ns: u64,
    ) -> Result<usize, Fault> {
        if usize::from(setup.length) != data.len() || data.len() > self.xfer.len() {
            return Err(Fault::InvalidArg);
        }
        let out_slice = if !setup.device_to_host() && !data.is_empty() {
            Some(&data[..])
        } else {
            None
        };
        let got = self.control_raw(env, slot, setup, out_slice, timeout_ns)?;
        if setup.device_to_host() && got > 0 {
            let n = got.min(data.len());
            self.xfer.read(0, &mut data[..n]);
            return Ok(n);
        }
        Ok(got)
    }

    /// Executes one control transfer on EP0.
    ///
    /// Invariants:
    /// - Never sets `TRB_ISP` on Control OUT Data TRBs.
    /// - Splits the Data stage across 64 KiB physical boundaries if needed.
    /// - Recovers EP0 on STALL (`Reset Endpoint` + `Set TR Dequeue`) and Timeout (`Stop Endpoint` + `Set TR Dequeue`).
    fn control_raw<C: Clock, F: FnMut(VirtioInputEvent), H: UsbHostClient>(
        &mut self,
        env: &mut Env<'_, A, C, F, H>,
        slot: u8,
        setup: SetupPacket,
        out_payload: Option<&[u8]>,
        timeout_ns: u64,
    ) -> Result<usize, Fault> {
        if !self.running {
            return Err(Fault::Stopped);
        }
        let length = usize::from(setup.length).min(self.xfer.len());
        if let Some(src) = out_payload {
            self.xfer.write(0, &src[..length.min(src.len())]);
        }
        let buffer = self.xfer.bus();
        let Some(device) = self.devices.get_mut(usize::from(slot).wrapping_sub(1)).and_then(Option::as_mut) else {
            return Err(Fault::Disconnected);
        };
        let input = setup.device_to_host();
        // Transfer Type (TRT): 0 = No Data Stage, 2 = OUT Data Stage, 3 = IN Data Stage.
        let trt = match (length, input) {
            (0, _) => 0,
            (_, false) => 2,
            (_, true) => 3,
        };
        device.ep0.push(Trb {
            param: setup.to_u64(),
            status: 8,
            control: trb::SETUP << 10 | TRB_IDT | trt << 16,
        });
        let data_trb = if length == 0 {
            0
        } else {
            // Split across 64 KiB physical boundary if `xfer` straddles one (e.g. > 4 KiB transfer).
            let mut cur = buffer;
            let mut rem = length;
            let mut first = true;
            let mut last_addr = 0u64;
            let dir_isp = if input { TRB_DIR_IN | TRB_ISP } else { 0 };
            while rem > 0 {
                let max_chunk = (0x1_0000u64 - (cur & 0xFFFF)) as usize;
                let chunk = rem.min(max_chunk).min(0x1_0000);
                let rem_after = rem - chunk;
                let kind = if first { trb::DATA } else { trb::NORMAL };
                let chain = if rem_after > 0 { TRB_CHAIN } else { 0 };
                last_addr = device.ep0.push(Trb {
                    param: cur,
                    status: chunk as u32,
                    control: kind << 10 | dir_isp | chain,
                });
                cur += chunk as u64;
                rem = rem_after;
                first = false;
            }
            last_addr
        };
        let status_trb = device.ep0.push(Trb {
            param: 0,
            status: 0,
            control: trb::STATUS << 10 | TRB_IOC | if length == 0 || !input { TRB_DIR_IN } else { 0 },
        });
        self.awaiting = Await::Control { slot, data: data_trb, status: status_trb };
        self.done = None;
        self.residual = 0;
        self.mmio.w32(self.db + 4 * u32::from(slot), 1);
        match self.await_done(env, timeout_ns) {
            Ok(done) if done.code == CC_SUCCESS || done.code == CC_SHORT_PACKET => {
                Ok(length.saturating_sub(done.residual as usize))
            }
            Ok(done) => {
                self.recover_ep0(env, slot, trb::RESET_ENDPOINT);
                Err(if done.code == CC_STALL { Fault::Stall } else { Fault::Code(done.code) })
            }
            Err(Fault::Timeout) => {
                self.recover_ep0(env, slot, trb::STOP_ENDPOINT);
                Err(Fault::Timeout)
            }
            Err(e) => Err(e),
        }
    }

    /// Endpoint 0 after a failed transfer: out of its halt (or stopped), then its dequeue
    /// pointer set to where the next transfer will be queued.
    pub(crate) fn recover_ep0<C: Clock, F: FnMut(VirtioInputEvent), H: UsbHostClient>(
        &mut self,
        env: &mut Env<'_, A, C, F, H>,
        slot: u8,
        first: u32,
    ) {
        let target = u32::from(slot) << 24 | 1 << 16;
        let _ = self.command(env, 0, first << 10 | target);
        if let Some(at) = self.device(slot).map(|d| d.ep0.dequeue_ptr()) {
            let _ = self.command(env, at, trb::SET_TR_DEQUEUE << 10 | target);
        }
    }

    // --- Bulk IN/OUT and Interrupt IN/OUT transfers ----------------------------------------------

    fn find_pipe_index(&self, slot: u8, ep_addr: u8) -> Option<usize> {
        let dci = EndpointDesc { address: ep_addr, attributes: 0, max_packet: 0, interval: 0 }.dci();
        self.pipes
            .iter()
            .position(|p| p.as_ref().is_some_and(|p| p.slot == slot && p.dci == dci))
    }

    pub(crate) fn bulk_in_xfer<C: Clock, F: FnMut(VirtioInputEvent), H: UsbHostClient>(
        &mut self,
        env: &mut Env<'_, A, C, F, H>,
        slot: u8,
        ep: u8,
        buf: &mut [u8],
        timeout_ns: u64,
    ) -> Result<usize, Fault> {
        self.pipe_in_xfer(env, slot, ep, TransferType::Bulk, buf, timeout_ns)
    }

    pub(crate) fn bulk_out_xfer<C: Clock, F: FnMut(VirtioInputEvent), H: UsbHostClient>(
        &mut self,
        env: &mut Env<'_, A, C, F, H>,
        slot: u8,
        ep: u8,
        data: &[u8],
        timeout_ns: u64,
    ) -> Result<usize, Fault> {
        self.pipe_out_xfer(env, slot, ep, TransferType::Bulk, data, timeout_ns)
    }

    pub(crate) fn interrupt_in_xfer<C: Clock, F: FnMut(VirtioInputEvent), H: UsbHostClient>(
        &mut self,
        env: &mut Env<'_, A, C, F, H>,
        slot: u8,
        ep: u8,
        buf: &mut [u8],
        timeout_ns: u64,
    ) -> Result<usize, Fault> {
        self.pipe_in_xfer(env, slot, ep, TransferType::Interrupt, buf, timeout_ns)
    }

    /// Arms one read and answers at a later call, once it completed: one packet, or on a bulk
    /// pipe whose caller has room for several a whole transfer of as many packets, which a
    /// short packet or a full buffer ends. It takes one TRB, so it is refused where the pipe's
    /// buffer crosses a 64 KiB boundary.
    /// The controller pump collects the event even while another pipe is busy.
    pub(crate) fn poll_interrupt_in(&mut self, slot: u8, ep: u8, buf: &mut [u8]) -> Result<Option<usize>, Fault> {
        if !self.running {
            return Err(Fault::Stopped);
        }
        if self.device(slot).is_none() {
            return Err(Fault::Disconnected);
        }
        let idx = self.find_pipe_index(slot, ep).ok_or(Fault::InvalidArg)?;
        let pipe = self.pipes[idx].as_mut().ok_or(Fault::InvalidArg)?;
        let packet = usize::from(pipe.max_packet);
        let room = buf.len().min(pipe.buf.len()).min(0x8000);
        let len = if pipe.transfer_type == TransferType::Bulk { (room / packet).max(1) * packet } else { packet };
        if pipe.address != ep || !pipe.dir_in || !matches!(pipe.transfer_type, TransferType::Interrupt | TransferType::Bulk)
            || len > room || (pipe.buf.bus() & 0xFFFF) as usize + len > 0x1_0000
        {
            return Err(Fault::InvalidArg);
        }
        let done = match pipe.state {
            PipeState::Running => None,
            PipeState::Halted => return Err(Fault::Stall),
            PipeState::InterruptPending(_) => return Ok(None),
            PipeState::InterruptReady { code, residual } => {
                if code != CC_SUCCESS && code != CC_SHORT_PACKET {
                    pipe.state = PipeState::Halted;
                    return Err(if code == CC_STALL { Fault::Stall } else { Fault::Code(code) });
                }
                let Some(data) = pipe.armed.checked_sub(residual).and_then(|n| buf.get_mut(..usize::from(n))) else {
                    pipe.state = PipeState::Halted;
                    return Err(Fault::Code(CC_DATA_BUFFER));
                };
                pipe.buf.read(0, data);
                Some(data.len())
            }
        };
        pipe.armed = len as u16;
        pipe.state = PipeState::InterruptPending(pipe.ring.enqueue_index());
        pipe.ring.push(Trb { param: pipe.buf.bus(), status: len as u32, control: trb::NORMAL << 10 | TRB_IOC | TRB_ISP });
        self.mmio.w32(self.db + 4 * u32::from(slot), u32::from(pipe.dci));
        Ok(done)
    }

    /// The OUT counterpart: queues the packet at the first call, and answers at a later one,
    /// once the device took it.
    pub(crate) fn poll_out(&mut self, slot: u8, ep: u8, data: &[u8]) -> Result<Option<usize>, Fault> {
        if !self.running {
            return Err(Fault::Stopped);
        }
        if self.device(slot).is_none() {
            return Err(Fault::Disconnected);
        }
        let idx = self.find_pipe_index(slot, ep).ok_or(Fault::InvalidArg)?;
        let pipe = self.pipes[idx].as_mut().ok_or(Fault::InvalidArg)?;
        if pipe.address != ep || pipe.dir_in || !matches!(pipe.transfer_type, TransferType::Interrupt | TransferType::Bulk)
            || data.len() > usize::from(pipe.max_packet)
        {
            return Err(Fault::InvalidArg);
        }
        match pipe.state {
            PipeState::Halted => Err(Fault::Stall),
            PipeState::InterruptPending(_) => Ok(None),
            PipeState::InterruptReady { code: CC_SUCCESS, .. } => {
                pipe.state = PipeState::Running;
                Ok(Some(data.len()))
            }
            PipeState::InterruptReady { code, .. } => {
                pipe.state = PipeState::Halted;
                Err(if code == CC_STALL { Fault::Stall } else { Fault::Code(code) })
            }
            PipeState::Running => {
                pipe.buf.write(0, data);
                pipe.state = PipeState::InterruptPending(pipe.ring.enqueue_index());
                pipe.ring.push(Trb { param: pipe.buf.bus(), status: data.len() as u32, control: trb::NORMAL << 10 | TRB_IOC });
                self.mmio.w32(self.db + 4 * u32::from(slot), u32::from(pipe.dci));
                Ok(None)
            }
        }
    }

    /// Takes every endpoint but the control one of `slot` out of the controller: client pipes,
    /// and the boot keyboards and mice this driver serves itself.
    pub(crate) fn drop_endpoints<C: Clock, F: FnMut(VirtioInputEvent), H: UsbHostClient>(
        &mut self,
        env: &mut Env<'_, A, C, F, H>,
        slot: u8,
    ) -> Result<(), Fault> {
        if !self.running {
            return Err(Fault::Stopped);
        }
        let device = self.device(slot).ok_or(Fault::Disconnected)?;
        if device.hub.is_some() {
            return Err(Fault::InvalidArg);
        }
        let drop_mask = device.active_ep_mask & !3;
        if drop_mask == 0 {
            return Ok(());
        }
        for dci in (2..32u8).filter(|dci| drop_mask >> dci & 1 != 0) {
            let target = u32::from(slot) << 24 | u32::from(dci) << 16;
            match self.command(env, 0, trb::STOP_ENDPOINT << 10 | target) {
                Ok(_) | Err(Fault::Code(CC_CONTEXT_STATE)) => {}
                Err(e) => return Err(e),
            }
        }
        self.write_configure_input(slot, drop_mask, 0, 1, &[]);
        self.command(env, self.input_ctx.bus(), trb::CONFIGURE_ENDPOINT << 10 | u32::from(slot) << 24)?;
        if let Some(device) = self.devices[usize::from(slot) - 1].as_mut() {
            device.active_ep_mask &= !drop_mask;
        }
        self.owe_releases(Some(slot));
        for int in self.ints.iter_mut().filter_map(|i| i.take_if(|i| i.slot == slot)) {
            env.dma.free(int.ring.into_buf());
            env.dma.free(int.buf);
        }
        self.drop_slot_isoch_events(slot);
        for pipe in self.pipes.iter_mut().filter_map(|p| p.take_if(|p| p.slot == slot)) {
            Self::free_pipe(env.dma, pipe);
        }
        self.flush_debt(env);
        Ok(())
    }

    pub(crate) fn interrupt_out_xfer<C: Clock, F: FnMut(VirtioInputEvent), H: UsbHostClient>(
        &mut self,
        env: &mut Env<'_, A, C, F, H>,
        slot: u8,
        ep: u8,
        data: &[u8],
        timeout_ns: u64,
    ) -> Result<usize, Fault> {
        self.pipe_out_xfer(env, slot, ep, TransferType::Interrupt, data, timeout_ns)
    }

    fn pipe_in_xfer<C: Clock, F: FnMut(VirtioInputEvent), H: UsbHostClient>(
        &mut self,
        env: &mut Env<'_, A, C, F, H>,
        slot: u8,
        ep: u8,
        want_type: TransferType,
        buf: &mut [u8],
        timeout_ns: u64,
    ) -> Result<usize, Fault> {
        if !self.running {
            return Err(Fault::Stopped);
        }
        if self.device(slot).is_none() {
            return Err(Fault::Disconnected);
        }
        let Some(idx) = self.find_pipe_index(slot, ep) else {
            return Err(Fault::InvalidArg);
        };
        let buf_cap = {
            let pipe = self.pipes[idx].as_ref().ok_or(Fault::InvalidArg)?;
            if pipe.transfer_type != want_type || !pipe.dir_in {
                return Err(Fault::InvalidArg);
            }
            match pipe.state {
                PipeState::Running => {}
                PipeState::Halted => return Err(Fault::Stall),
                _ => return Err(Fault::InvalidArg),
            }
            pipe.buf.len().min(65536)
        };
        if buf.is_empty() {
            return self.pipe_td(env, idx, 0, true, timeout_ns);
        }
        let mut done_total = 0usize;
        while done_total < buf.len() {
            let chunk = (buf.len() - done_total).min(buf_cap);
            let got = self.pipe_td(env, idx, chunk, true, timeout_ns)?;
            if got > 0 {
                if let Some(pipe) = self.pipes[idx].as_ref() {
                    let copy_n = got.min(chunk);
                    pipe.buf.read(0, &mut buf[done_total..done_total + copy_n]);
                    done_total += copy_n;
                }
            }
            if got < chunk {
                break; // short packet terminates the USB transfer
            }
        }
        Ok(done_total)
    }

    fn pipe_out_xfer<C: Clock, F: FnMut(VirtioInputEvent), H: UsbHostClient>(
        &mut self,
        env: &mut Env<'_, A, C, F, H>,
        slot: u8,
        ep: u8,
        want_type: TransferType,
        data: &[u8],
        timeout_ns: u64,
    ) -> Result<usize, Fault> {
        if !self.running {
            return Err(Fault::Stopped);
        }
        if self.device(slot).is_none() {
            return Err(Fault::Disconnected);
        }
        let Some(idx) = self.find_pipe_index(slot, ep) else {
            return Err(Fault::InvalidArg);
        };
        let buf_cap = {
            let pipe = self.pipes[idx].as_ref().ok_or(Fault::InvalidArg)?;
            if pipe.transfer_type != want_type || pipe.dir_in {
                return Err(Fault::InvalidArg);
            }
            if pipe.state == PipeState::Halted {
                return Err(Fault::Stall);
            }
            pipe.buf.len().min(65536)
        };
        if data.is_empty() {
            // Explicit Zero-Length Packet (ZLP) for CDC-ECM/NCM/ACM.
            return self.pipe_td(env, idx, 0, false, timeout_ns);
        }
        let mut sent_total = 0usize;
        while sent_total < data.len() {
            let chunk = (data.len() - sent_total).min(buf_cap);
            if let Some(pipe) = self.pipes[idx].as_ref() {
                pipe.buf.write(0, &data[sent_total..sent_total + chunk]);
            }
            let got = self.pipe_td(env, idx, chunk, false, timeout_ns)?;
            sent_total += got;
            if got < chunk {
                break;
            }
        }
        Ok(sent_total)
    }

    /// Submits one Normal TD on `self.pipes[idx]` (splitting across 64 KiB physical boundaries
    /// with exact `TRB_CHAIN` and xHCI 1.0+ `TD Size`, or a single 0-byte ZLP TRB when `len == 0`)
    /// and awaits its completion through the two-event short-packet state machine.
    fn pipe_td<C: Clock, F: FnMut(VirtioInputEvent), H: UsbHostClient>(
        &mut self,
        env: &mut Env<'_, A, C, F, H>,
        idx: usize,
        len: usize,
        dir_in: bool,
        timeout_ns: u64,
    ) -> Result<usize, Fault> {
        let (slot, dci, trbs, trb_count) = {
            let pipe = self.pipes[idx].as_mut().ok_or(Fault::Disconnected)?;
            let slot = pipe.slot;
            let dci = pipe.dci;
            let mps = u32::from(pipe.max_packet).max(1);
            let isp = if dir_in { TRB_ISP } else { 0 };
            let mut trbs = [(0u64, 0u32); 4];
            let mut trb_count = 0u8;

            if len == 0 {
                let addr = pipe.ring.push(Trb {
                    param: 0,
                    status: 0,
                    control: trb::NORMAL << 10 | TRB_IOC | isp,
                });
                trbs[0] = (addr, 0);
                trb_count = 1;
            } else {
                let mut cur = pipe.buf.bus();
                let mut rem = len;
                let mut cum_end = 0u32;
                while rem > 0 {
                    if usize::from(trb_count) >= trbs.len() {
                        return Err(Fault::InvalidArg);
                    }
                    let max_chunk = (0x1_0000u64 - (cur & 0xFFFF)) as usize;
                    let chunk = rem.min(max_chunk).min(0x1_0000);
                    let rem_after = rem - chunk;
                    let last = rem_after == 0;
                    let td_size = if last { 0 } else { (rem_after as u32).div_ceil(mps).min(31) << 17 };
                    let ctrl = trb::NORMAL << 10 | isp | if last { TRB_IOC } else { TRB_CHAIN };
                    let addr = pipe.ring.push(Trb {
                        param: cur,
                        status: (chunk as u32) | td_size,
                        control: ctrl,
                    });
                    cum_end += chunk as u32;
                    trbs[usize::from(trb_count)] = (addr, cum_end);
                    trb_count += 1;
                    cur += chunk as u64;
                    rem = rem_after;
                }
            }
            (slot, dci, trbs, trb_count)
        };

        self.awaiting = Await::Transfer {
            slot,
            dci,
            total: len as u32,
            trb_count,
            trbs,
            short_got: None,
        };
        self.done = None;
        self.mmio.w32(self.db + 4 * u32::from(slot), u32::from(dci));
        match self.await_done(env, timeout_ns) {
            Ok(done) if done.code == CC_SUCCESS || done.code == CC_SHORT_PACKET => {
                Ok(len.saturating_sub(done.residual as usize))
            }
            Ok(done) => {
                if let Some(pipe) = self.pipes[idx].as_mut() {
                    pipe.state = PipeState::Halted;
                }
                Err(if done.code == CC_STALL { Fault::Stall } else { Fault::Code(done.code) })
            }
            Err(Fault::Timeout) => {
                let target = u32::from(slot) << 24 | u32::from(dci) << 16;
                let _ = self.command(env, 0, trb::STOP_ENDPOINT << 10 | target);
                if let Some(at) = self.pipes[idx].as_ref().map(|p| p.ring.dequeue_ptr()) {
                    let _ = self.command(env, at, trb::SET_TR_DEQUEUE << 10 | target);
                }
                if let Some(pipe) = self.pipes[idx].as_mut() {
                    pipe.state = PipeState::Running;
                }
                Err(Fault::Timeout)
            }
            Err(e) => Err(e),
        }
    }

    /// STALL recovery on a client pipe: `Reset Endpoint` -> `CLEAR_FEATURE(ENDPOINT_HALT)` ->
    /// `Set TR Dequeue Pointer` -> `PipeState::Running`.
    pub(crate) fn reset_client_pipe<C: Clock, F: FnMut(VirtioInputEvent), H: UsbHostClient>(
        &mut self,
        env: &mut Env<'_, A, C, F, H>,
        slot: u8,
        ep: u8,
    ) -> Result<(), Fault> {
        if !self.running {
            return Err(Fault::Stopped);
        }
        if self.device(slot).is_none() {
            return Err(Fault::Disconnected);
        }
        let Some(idx) = self.find_pipe_index(slot, ep) else {
            return Err(Fault::InvalidArg);
        };
        let (dci, address, polling) = {
            let pipe = self.pipes[idx].as_ref().ok_or(Fault::InvalidArg)?;
            (pipe.dci, pipe.address, matches!(pipe.state, PipeState::InterruptPending(_) | PipeState::InterruptReady { .. }))
        };
        let target = u32::from(slot) << 24 | u32::from(dci) << 16;
        if polling {
            // Cancel the outstanding packet before changing the dequeue pointer.
            match self.command(env, 0, trb::STOP_ENDPOINT << 10 | target) {
                Ok(_) | Err(Fault::Code(CC_CONTEXT_STATE)) => {}
                Err(e) => return Err(e),
            }
        }
        match self.command(env, 0, trb::RESET_ENDPOINT << 10 | target) {
            Ok(_) | Err(Fault::Code(CC_CONTEXT_STATE)) => {}
            Err(e) => return Err(e),
        }
        let _ = self.control(env, slot, SetupPacket::clear_endpoint_halt(address));
        let at = self.pipes[idx].as_ref().ok_or(Fault::Disconnected)?.ring.dequeue_ptr();
        match self.command(env, at, trb::SET_TR_DEQUEUE << 10 | target) {
            Ok(_) => {}
            Err(Fault::Code(CC_CONTEXT_STATE)) if !polling => {}
            Err(e) => return Err(e),
        }
        if let Some(pipe) = self.pipes[idx].as_mut() {
            pipe.state = PipeState::Running;
        }
        Ok(())
    }

    // --- Configure Endpoint & Alternate-Setting Reconfiguration ----------------------------------

    /// Writes Drop Flags (`DW0`), Add Flags (`DW1`), Slot Context (updated `Context Entries`),
    /// and Endpoint Contexts for all `(dci, ep, ss_comp, ring_ptr)` entries into `self.input_ctx`.
    fn write_configure_input(
        &mut self,
        slot: u8,
        drop_mask: u32,
        add_mask: u32,
        entries: u8,
        endpoints: &[(u8, EndpointDesc, Option<SsEpCompanionDesc>, u64)],
    ) {
        let Some(device) = self.devices[usize::from(slot) - 1].as_ref() else { return };
        let size = self.ctx_size;
        for off in (0..size * 33).step_by(8) {
            self.input_ctx.w64(off, 0);
        }
        self.input_ctx.w32(0, drop_mask);
        self.input_ctx.w32(4, 1 | add_mask);
        let hub = device.hub.as_ref().map(|h| &h.desc);
        put_words(&self.input_ctx, size, &slot_context(&device.route, device.speed, entries, hub, device.tt));
        for &(dci, ep, ss_comp, ring_ptr) in endpoints {
            put_words(
                &self.input_ctx,
                size * (usize::from(dci) + 1),
                &endpoint_context(device.speed, &ep, ss_comp.as_ref(), ring_ptr),
            );
        }
    }

    fn alloc_pipe(
        dma: &mut A,
        below_4g: bool,
        slot: u8,
        interface: u8,
        speed: UsbSpeed,
        ep: EndpointDesc,
        ss_comp: Option<SsEpCompanionDesc>,
        owned_by_stream: bool,
    ) -> Result<Pipe<A::Buf>, Fault> {
        let dci = ep.dci();
        if dci < 2 || dci > 31 {
            return Err(Fault::Descriptor);
        }
        let buf_bytes = match ep.transfer_type() {
            TransferType::Bulk => BULK_BUF_BYTES,
            TransferType::Interrupt => INT_BUF_BYTES,
            TransferType::Isochronous => PAGE,
            TransferType::Control => return Err(Fault::Descriptor),
        };
        let ring_buf = grab(dma, PAGE, below_4g).map_err(|_| Fault::Memory)?;
        let data_buf = match grab(dma, buf_bytes, below_4g) {
            Ok(b) => b,
            Err(_) => {
                dma.free(ring_buf);
                return Err(Fault::Memory);
            }
        };
        let mps = ep.max_packet_size().max(1);
        let max_esit = match ss_comp.filter(|_| speed.is_super()) {
            Some(c) if c.bytes_per_interval > 0 => c.bytes_per_interval,
            Some(c) => {
                let mbs = u32::from(c.max_burst) + 1;
                let mult = if ep.transfer_type() == TransferType::Isochronous { u32::from(c.attributes & 3) + 1 } else { 1 };
                u32::from(mps).saturating_mul(mbs).saturating_mul(mult).min(0xFFFF) as u16
            }
            None => {
                let mbs = if speed == UsbSpeed::High { u32::from(ep.hs_additional_tx()) + 1 } else { 1 };
                u32::from(mps).saturating_mul(mbs).min(0xFFFF) as u16
            }
        };
        Ok(Pipe {
            slot,
            dci,
            address: ep.address,
            interface,
            transfer_type: ep.transfer_type(),
            state: PipeState::Running,
            armed: 0,
            dir_in: ep.is_in(),
            isoch_active: false,
            owned_by_stream,
            ring_packets: 0,
            ioc_stride: 1,
            prime: 0,
            tail_slot: 0,
            head_slot: 0,
            in_flight: 0,
            ready_head: 0,
            ready_count: 0,
            ioc_counter: 0,
            max_packet: mps,
            max_esit,
            slot_stride: 0,
            head_trb: 0,
            ring: Ring::new(ring_buf),
            buf: data_buf,
        })
    }

    fn free_pipe(dma: &mut A, pipe: Pipe<A::Buf>) {
        dma.free(pipe.ring.into_buf());
        dma.free(pipe.buf);
    }

    /// Configures client endpoints for the active configuration (Alt 0 on attach, or adding
    /// endpoints for a composite interface without disturbing other interfaces).
    pub(crate) fn configure_client_endpoints<C: Clock, F: FnMut(VirtioInputEvent), H: UsbHostClient>(
        &mut self,
        env: &mut Env<'_, A, C, F, H>,
        slot: u8,
        eps: &[(u8, EndpointDesc, Option<SsEpCompanionDesc>)],
    ) -> Result<(), Fault> {
        if !self.running {
            return Err(Fault::Stopped);
        }
        let (speed, cur_mask) = {
            let dev = self.device(slot).ok_or(Fault::Disconnected)?;
            (dev.speed, dev.active_ep_mask)
        };
        if eps.is_empty() {
            return Ok(());
        }
        if eps.len() > 16 {
            return Err(Fault::InvalidArg);
        }

        // Validate DCIs and determine which existing pipes (if re-adding the same DCI) to drop.
        let mut add_mask = 0u32;
        let mut drop_mask = 0u32;
        for &(_, ep, _) in eps {
            let dci = ep.dci();
            if dci < 2 || dci > 31 || (add_mask >> dci) & 1 != 0 {
                return Err(Fault::Descriptor);
            }
            add_mask |= 1 << dci;
            if (cur_mask >> dci) & 1 != 0 {
                // Must be a client pipe (never overwrite a built-in hub/boot-HID endpoint).
                if !self.pipes.iter().flatten().any(|p| p.slot == slot && p.dci == dci) {
                    return Err(Fault::Descriptor);
                }
                drop_mask |= 1 << dci;
            }
        }

        // Stop any running pipes being replaced.
        for dci in 2..32u8 {
            if (drop_mask >> dci) & 1 != 0 {
                let target = u32::from(slot) << 24 | u32::from(dci) << 16;
                match self.command(env, 0, trb::STOP_ENDPOINT << 10 | target) {
                    Ok(_) | Err(Fault::Code(CC_CONTEXT_STATE)) => {}
                    Err(e) => return Err(e),
                }
            }
        }

        let dropped_count = drop_mask.count_ones() as usize;
        let free_slots = self.pipes.iter().filter(|p| p.is_none()).count();
        if free_slots + dropped_count < eps.len() {
            return Err(Fault::Memory);
        }

        let mut new_pipes: [Option<Pipe<A::Buf>>; 16] = core::array::from_fn(|_| None);
        let empty_ctx = (0u8, EndpointDesc { address: 0, attributes: 0, max_packet: 0, interval: 0 }, None, 0u64);
        let mut ctx_list = [empty_ctx; 16];
        for (i, &(iface, ep, ss_comp)) in eps.iter().enumerate() {
            match Self::alloc_pipe(env.dma, self.below_4g, slot, iface, speed, ep, ss_comp, false) {
                Ok(p) => {
                    ctx_list[i] = (p.dci, ep, ss_comp, p.ring.dequeue_ptr());
                    new_pipes[i] = Some(p);
                }
                Err(e) => {
                    for p in new_pipes.into_iter().flatten() {
                        Self::free_pipe(env.dma, p);
                    }
                    return Err(e);
                }
            }
        }

        let next_mask = (cur_mask & !drop_mask) | add_mask;
        let entries = 31u32.saturating_sub(next_mask.leading_zeros()).max(1) as u8;
        self.write_configure_input(slot, drop_mask, add_mask, entries, &ctx_list[..eps.len()]);
        if let Err(e) = self.command(env, self.input_ctx.bus(), trb::CONFIGURE_ENDPOINT << 10 | u32::from(slot) << 24) {
            for p in new_pipes.into_iter().flatten() {
                Self::free_pipe(env.dma, p);
            }
            return Err(e);
        }

        // Only after Configure Endpoint succeeds: update mask, free dropped pipes, install new pipes.
        if let Some(dev) = self.devices[usize::from(slot) - 1].as_mut() {
            dev.active_ep_mask = next_mask;
        }
        if drop_mask != 0 {
            for entry in self.pipes.iter_mut() {
                if entry.as_ref().is_some_and(|p| p.slot == slot && (drop_mask >> p.dci) & 1 != 0) {
                    if let Some(old) = entry.take() {
                        Self::free_pipe(env.dma, old);
                    }
                }
            }
        }
        for p in new_pipes.into_iter().flatten() {
            if let Some(slot_entry) = self.pipes.iter_mut().find(|e| e.is_none()) {
                *slot_entry = Some(p);
            } else {
                Self::free_pipe(env.dma, p);
            }
        }
        Ok(())
    }

    /// Switches `(slot, interface)` to alternate setting `alt` with `new_eps`:
    /// 1. Collect `drop_mask` of existing pipes on `(slot, interface)`; `Stop Endpoint` on each.
    /// 2. Send `SET_INTERFACE(interface, alt)` on EP0.
    /// 3. Allocate DMA TRB ring + data buffer for each `new_eps`; on OOM rollback & `SET_INTERFACE(interface, 0)`.
    /// 4. Compute `next_mask` and `entries`.
    /// 5. Write Input Context (`Drop Flags`, `Add Flags`, Slot Context, new Endpoint Contexts).
    /// 6. Issue `Configure Endpoint`; on failure free new buffers and return error.
    /// 7. Strictly after `CC_SUCCESS`, update `active_ep_mask`, remove & free dropped pipes, install new pipes.
    pub(crate) fn set_interface_and_reconfigure<C: Clock, F: FnMut(VirtioInputEvent), H: UsbHostClient>(
        &mut self,
        env: &mut Env<'_, A, C, F, H>,
        slot: u8,
        interface: u8,
        alt: u8,
        new_eps: &[(EndpointDesc, Option<SsEpCompanionDesc>)],
    ) -> Result<(), Fault> {
        if !self.running {
            return Err(Fault::Stopped);
        }
        let (speed, cur_mask) = {
            let dev = self.device(slot).ok_or(Fault::Disconnected)?;
            (dev.speed, dev.active_ep_mask)
        };
        if new_eps.len() > 16 {
            return Err(Fault::InvalidArg);
        }

        // Step 1: Collect existing pipes belonging to `(slot, interface)` and stop running ones.
        let mut drop_mask = 0u32;
        let mut drop_count = 0usize;
        for pipe in self.pipes.iter().flatten() {
            if pipe.slot == slot && pipe.interface == interface {
                drop_mask |= 1 << pipe.dci;
                drop_count += 1;
            }
        }
        // Validate `new_eps` DCIs do not collide with endpoints owned by OTHER interfaces.
        let kept_mask = cur_mask & !drop_mask;
        let mut add_mask = 0u32;
        for &(ep, _) in new_eps {
            let dci = ep.dci();
            if dci < 2 || dci > 31 || (add_mask >> dci) & 1 != 0 || (kept_mask >> dci) & 1 != 0 {
                return Err(Fault::Descriptor);
            }
            add_mask |= 1 << dci;
        }

        for dci in 2..32u8 {
            if (drop_mask >> dci) & 1 != 0 {
                let target = u32::from(slot) << 24 | u32::from(dci) << 16;
                match self.command(env, 0, trb::STOP_ENDPOINT << 10 | target) {
                    Ok(_) | Err(Fault::Code(CC_CONTEXT_STATE)) => {}
                    Err(e) => return Err(e),
                }
            }
        }

        // Step 2: Send `SET_INTERFACE(interface, alt)` on EP0.
        self.control(env, slot, SetupPacket::set_interface(interface, alt))?;

        // Step 3: Allocate DMA resources for all new endpoints; rollback on OOM.
        let free_slots = self.pipes.iter().filter(|p| p.is_none()).count();
        if free_slots + drop_count < new_eps.len() {
            if alt != 0 {
                let _ = self.control(env, slot, SetupPacket::set_interface(interface, 0));
            }
            return Err(Fault::Memory);
        }
        let mut new_pipes: [Option<Pipe<A::Buf>>; 16] = core::array::from_fn(|_| None);
        let empty_ctx = (0u8, EndpointDesc { address: 0, attributes: 0, max_packet: 0, interval: 0 }, None, 0u64);
        let mut ctx_list = [empty_ctx; 16];
        for (i, &(ep, ss_comp)) in new_eps.iter().enumerate() {
            match Self::alloc_pipe(env.dma, self.below_4g, slot, interface, speed, ep, ss_comp, false) {
                Ok(p) => {
                    ctx_list[i] = (p.dci, ep, ss_comp, p.ring.dequeue_ptr());
                    new_pipes[i] = Some(p);
                }
                Err(e) => {
                    for p in new_pipes.into_iter().flatten() {
                        Self::free_pipe(env.dma, p);
                    }
                    if alt != 0 {
                        let _ = self.control(env, slot, SetupPacket::set_interface(interface, 0));
                    }
                    return Err(e);
                }
            }
        }

        // Steps 4–6: Compute updated Context Entries, write Input Context, issue Configure Endpoint.
        let next_mask = kept_mask | add_mask;
        let entries = 31u32.saturating_sub(next_mask.leading_zeros()).max(1) as u8;
        if drop_mask != 0 || add_mask != 0 {
            self.write_configure_input(slot, drop_mask, add_mask, entries, &ctx_list[..new_eps.len()]);
            if let Err(e) = self.command(env, self.input_ctx.bus(), trb::CONFIGURE_ENDPOINT << 10 | u32::from(slot) << 24) {
                for p in new_pipes.into_iter().flatten() {
                    Self::free_pipe(env.dma, p);
                }
                return Err(e);
            }
        }

        // Step 7: Strictly after CC_SUCCESS, update active_ep_mask, drop & free old pipes, install new pipes.
        if let Some(dev) = self.devices[usize::from(slot) - 1].as_mut() {
            dev.active_ep_mask = next_mask;
        }
        if drop_mask != 0 {
            self.drop_slot_mask_isoch_events(slot, drop_mask);
            for entry in self.pipes.iter_mut() {
                if entry.as_ref().is_some_and(|p| p.slot == slot && (drop_mask >> p.dci) & 1 != 0) {
                    if let Some(old) = entry.take() {
                        Self::free_pipe(env.dma, old);
                    }
                }
            }
        }
        for p in new_pipes.into_iter().flatten() {
            if let Some(slot_entry) = self.pipes.iter_mut().find(|e| e.is_none()) {
                *slot_entry = Some(p);
            } else {
                Self::free_pipe(env.dma, p);
            }
        }
        Ok(())
    }

    // --- Isochronous IN/OUT Streaming Rings ------------------------------------------------------

    /// Opens and primes an isochronous IN or OUT streaming ring on `(slot, ep)`.
    pub(crate) fn open_isoch_stream<C: Clock, F: FnMut(VirtioInputEvent), H: UsbHostClient>(
        &mut self,
        env: &mut Env<'_, A, C, F, H>,
        slot: u8,
        interface: u8,
        ep: u8,
        cfg: IsochStreamConfig,
    ) -> Result<IsochStreamId, Fault> {
        if !self.running {
            return Err(Fault::Stopped);
        }
        let speed = self.device(slot).ok_or(Fault::Disconnected)?.speed;
        let ep_in = ep & 0x80 != 0;
        if ep_in != cfg.dir_in {
            return Err(Fault::InvalidArg);
        }
        let ring_packets = cfg.ring_packets.clamp(8, 64);
        if !ring_packets.is_power_of_two() {
            return Err(Fault::InvalidArg);
        }
        let max_esit = compute_isoch_max_esit(speed, &cfg);
        let slot_stride = compute_isoch_slot_stride(max_esit);
        let ioc_stride = compute_isoch_ioc_stride(speed, cfg.interval);
        let prime = (ring_packets / 2).clamp(4, 32).min(ring_packets);
        let slab_bytes = usize::from(ring_packets) * usize::from(slot_stride) + usize::from(ring_packets) * ISOCH_META_BYTES;

        // If the endpoint was already added via `set_interface`/`configure_endpoints`, reuse its pipe;
        // otherwise allocate and configure the Isoch endpoint directly.
        let pipe_idx = if let Some(idx) = self.find_pipe_index(slot, ep) {
            let pipe = self.pipes[idx].as_ref().ok_or(Fault::InvalidArg)?;
            if pipe.transfer_type != TransferType::Isochronous || pipe.isoch_active {
                return Err(Fault::InvalidArg);
            }
            // Swap in the properly sized contiguous DMA slab while no transfers are queued.
            let new_slab = grab(env.dma, slab_bytes, self.below_4g).map_err(|_| Fault::Memory)?;
            let pipe = self.pipes[idx].as_mut().ok_or(Fault::InvalidArg)?;
            let old_buf = core::mem::replace(&mut pipe.buf, new_slab);
            env.dma.free(old_buf);
            idx
        } else {
            let free_idx = self.pipes.iter().position(Option::is_none).ok_or(Fault::Memory)?;
            let mps_word = (cfg.max_packet & 0x7FF)
                | if speed == UsbSpeed::High { u16::from(cfg.max_burst.min(2)) << 11 } else { 0 };
            let ep_desc = EndpointDesc {
                address: ep,
                attributes: 0x01, // Isochronous
                max_packet: mps_word,
                interval: cfg.interval,
            };
            let ss_comp = if speed.is_super() {
                Some(SsEpCompanionDesc {
                    max_burst: cfg.max_burst,
                    attributes: cfg.mult & 3,
                    bytes_per_interval: max_esit,
                })
            } else {
                None
            };
            let dci = ep_desc.dci();
            if dci < 2 || dci > 31 {
                return Err(Fault::Descriptor);
            }
            let ring_buf = grab(env.dma, PAGE, self.below_4g).map_err(|_| Fault::Memory)?;
            let slab_buf = match grab(env.dma, slab_bytes, self.below_4g) {
                Ok(b) => b,
                Err(_) => {
                    env.dma.free(ring_buf);
                    return Err(Fault::Memory);
                }
            };
            let ring = Ring::new(ring_buf);
            let ring_ptr = ring.dequeue_ptr();
            let cur_mask = self.device(slot).ok_or(Fault::Disconnected)?.active_ep_mask;
            let next_mask = cur_mask | (1 << dci);
            let entries = 31u32.saturating_sub(next_mask.leading_zeros()).max(1) as u8;
            self.write_configure_input(slot, 0, 1 << dci, entries, &[(dci, ep_desc, ss_comp, ring_ptr)]);
            if let Err(e) = self.command(env, self.input_ctx.bus(), trb::CONFIGURE_ENDPOINT << 10 | u32::from(slot) << 24) {
                env.dma.free(ring.into_buf());
                env.dma.free(slab_buf);
                return Err(e);
            }
            if let Some(dev) = self.devices[usize::from(slot) - 1].as_mut() {
                dev.active_ep_mask = next_mask;
            }
            self.pipes[free_idx] = Some(Pipe {
                slot,
                dci,
                address: ep,
                interface,
                transfer_type: TransferType::Isochronous,
                state: PipeState::Running,
                armed: 0,
                dir_in: cfg.dir_in,
                isoch_active: false,
                owned_by_stream: true,
                ring_packets,
                ioc_stride,
                prime,
                tail_slot: 0,
                head_slot: 0,
                in_flight: 0,
                ready_head: 0,
                ready_count: 0,
                ioc_counter: 0,
                max_packet: (cfg.max_packet & 0x7FF).max(1),
                max_esit,
                slot_stride,
                head_trb: 0,
                ring,
                buf: slab_buf,
            });
            free_idx
        };

        // Initialize Isoch streaming state and prime `prime` packets with TRB_SIA.
        let dci = {
            let pipe = self.pipes[pipe_idx].as_mut().ok_or(Fault::Disconnected)?;
            pipe.isoch_active = true;
            pipe.max_packet = (cfg.max_packet & 0x7FF).max(1);
            pipe.max_esit = max_esit;
            pipe.slot_stride = slot_stride;
            pipe.ring_packets = ring_packets;
            pipe.ioc_stride = ioc_stride;
            pipe.prime = prime;
            pipe.tail_slot = 0;
            pipe.head_slot = 0;
            pipe.in_flight = 0;
            pipe.ready_head = 0;
            pipe.ready_count = 0;
            pipe.ioc_counter = 0;
            pipe.head_trb = pipe.ring.enqueue_index();
            pipe.dci
        };

        self.prime_isoch_pipe(env, pipe_idx);
        self.mmio.w32(self.db + 4 * u32::from(slot), u32::from(dci));
        Ok(PipeId::new(slot, pipe_idx as u8).as_isoch_stream_id())
    }

    fn prime_isoch_pipe<C: Clock, F: FnMut(VirtioInputEvent), H: UsbHostClient>(
        &mut self,
        env: &mut Env<'_, A, C, F, H>,
        pipe_idx: usize,
    ) {
        let Some((slot, dir_in, prime, max_esit)) = self.pipes[pipe_idx]
            .as_ref()
            .map(|p| (p.slot, p.dir_in, p.prime, p.max_esit))
        else {
            return;
        };
        let pipe_id = PipeId::new(slot, pipe_idx as u8);
        let mut scratch = [0u8; ISOCH_SCRATCH_BYTES];
        for _ in 0..prime {
            let (slot_idx, slot_stride, ioc) = {
                let Some(pipe) = self.pipes[pipe_idx].as_mut() else { return };
                if pipe.in_flight >= pipe.ring_packets {
                    break;
                }
                let s = pipe.tail_slot;
                pipe.ioc_counter = pipe.ioc_counter.wrapping_add(1);
                let ioc = pipe.ioc_counter >= pipe.ioc_stride;
                if ioc {
                    pipe.ioc_counter = 0;
                }
                (s, pipe.slot_stride, ioc)
            };
            let pkt_len = if dir_in {
                usize::from(max_esit)
            } else {
                let ask = usize::from(max_esit).min(scratch.len());
                if let Some(n) = env.host.on_isoch_out_refill(slot, pipe_id, &mut scratch[..ask]) {
                    let n = n.min(ask);
                    if let Some(pipe) = self.pipes[pipe_idx].as_ref() {
                        pipe.buf.write(usize::from(slot_idx) * usize::from(slot_stride), &scratch[..n]);
                    }
                    n
                } else {
                    // Prime silence (zeroed packet) so the Isoch OUT ring stays fed until caller submits.
                    let n = usize::from(max_esit).min(scratch.len());
                    scratch[..n].fill(0);
                    if let Some(pipe) = self.pipes[pipe_idx].as_ref() {
                        pipe.buf.write(usize::from(slot_idx) * usize::from(slot_stride), &scratch[..n]);
                    }
                    n
                }
            };
            if let Some(pipe) = self.pipes[pipe_idx].as_mut() {
                pipe.push_isoch_td(slot_idx, pkt_len, None, ioc);
                pipe.tail_slot = (pipe.tail_slot + 1) % pipe.ring_packets;
                pipe.in_flight += 1;
            }
        }
    }

    /// Stops and tears down an active isochronous stream.
    pub(crate) fn close_isoch_stream<C: Clock, F: FnMut(VirtioInputEvent), H: UsbHostClient>(
        &mut self,
        env: &mut Env<'_, A, C, F, H>,
        slot: u8,
        stream: IsochStreamId,
    ) -> Result<(), Fault> {
        let id = PipeId::from_isoch_stream_id(stream);
        if id.slot() != slot {
            return Err(Fault::InvalidArg);
        }
        let idx = usize::from(id.index());
        let (dci, owned) = {
            let pipe = self.pipes.get(idx).and_then(Option::as_ref).ok_or(Fault::InvalidArg)?;
            if pipe.slot != slot || !pipe.isoch_active {
                return Err(Fault::InvalidArg);
            }
            (pipe.dci, pipe.owned_by_stream)
        };
        let target = u32::from(slot) << 24 | u32::from(dci) << 16;
        let _ = self.command(env, 0, trb::STOP_ENDPOINT << 10 | target);
        self.drop_slot_mask_isoch_events(slot, 1 << dci);

        if owned {
            let cur_mask = self.device(slot).ok_or(Fault::Disconnected)?.active_ep_mask;
            let next_mask = cur_mask & !(1 << dci);
            let entries = 31u32.saturating_sub(next_mask.leading_zeros()).max(1) as u8;
            self.write_configure_input(slot, 1 << dci, 0, entries, &[]);
            self.command(env, self.input_ctx.bus(), trb::CONFIGURE_ENDPOINT << 10 | u32::from(slot) << 24)?;
            if let Some(dev) = self.devices[usize::from(slot) - 1].as_mut() {
                dev.active_ep_mask = next_mask;
            }
            if let Some(pipe) = self.pipes[idx].take() {
                Self::free_pipe(env.dma, pipe);
            }
        } else if let Some(pipe) = self.pipes[idx].as_mut() {
            let at = pipe.ring.dequeue_ptr();
            pipe.isoch_active = false;
            pipe.in_flight = 0;
            pipe.ready_count = 0;
            pipe.head_trb = pipe.ring.enqueue_index();
            let _ = self.command(env, at, trb::SET_TR_DEQUEUE << 10 | target);
        }
        Ok(())
    }

    /// Polls one completed Isochronous IN packet from the stream's ready ring and replenishes it.
    pub(crate) fn isoch_poll_in<C: Clock, F: FnMut(VirtioInputEvent), H: UsbHostClient>(
        &mut self,
        env: &mut Env<'_, A, C, F, H>,
        slot: u8,
        stream: IsochStreamId,
        dst: &mut [u8],
    ) -> Result<IsochPacketMeta, Fault> {
        if !self.running {
            return Err(Fault::Stopped);
        }
        self.poll(env);
        let id = PipeId::from_isoch_stream_id(stream);
        if id.slot() != slot {
            return Err(Fault::InvalidArg);
        }
        let idx = usize::from(id.index());
        let (meta, dci, need_requeue) = {
            let pipe = self.pipes.get_mut(idx).and_then(Option::as_mut).ok_or(Fault::InvalidArg)?;
            if pipe.slot != slot || !pipe.isoch_active || !pipe.dir_in {
                return Err(Fault::InvalidArg);
            }
            if pipe.ready_count == 0 {
                return Err(Fault::Timeout);
            }
            let s = pipe.ready_head;
            let mut meta = pipe.read_slot_meta(s);
            let copy_len = usize::from(meta.len).min(dst.len());
            if copy_len > 0 {
                pipe.buf.read(usize::from(s) * usize::from(pipe.slot_stride), &mut dst[..copy_len]);
            }
            meta.len = copy_len as u16;
            pipe.ready_head = (pipe.ready_head + 1) % pipe.ring_packets;
            pipe.ready_count -= 1;
            // Re-queue one fresh IN slot to keep the Isoch ring continuously primed.
            let requeue = pipe.in_flight < pipe.ring_packets.saturating_sub(pipe.ready_count);
            if requeue {
                let tail = pipe.tail_slot;
                pipe.ioc_counter = pipe.ioc_counter.wrapping_add(1);
                let ioc = pipe.ioc_counter >= pipe.ioc_stride;
                if ioc {
                    pipe.ioc_counter = 0;
                }
                let esit = usize::from(pipe.max_esit);
                pipe.push_isoch_td(tail, esit, None, ioc);
                pipe.tail_slot = (pipe.tail_slot + 1) % pipe.ring_packets;
                pipe.in_flight += 1;
            }
            (meta, pipe.dci, requeue)
        };
        if need_requeue {
            self.mmio.w32(self.db + 4 * u32::from(slot), u32::from(dci));
        }
        Ok(meta)
    }

    /// Submits one Isochronous OUT packet onto an open stream (`frame_id: None` => `TRB_SIA`).
    pub(crate) fn isoch_submit_out<C: Clock, F: FnMut(VirtioInputEvent), H: UsbHostClient>(
        &mut self,
        env: &mut Env<'_, A, C, F, H>,
        slot: u8,
        stream: IsochStreamId,
        src: &[u8],
        frame_id: Option<u16>,
    ) -> Result<(), Fault> {
        if !self.running {
            return Err(Fault::Stopped);
        }
        self.poll(env);
        let id = PipeId::from_isoch_stream_id(stream);
        if id.slot() != slot {
            return Err(Fault::InvalidArg);
        }
        let idx = usize::from(id.index());
        let dci = {
            let pipe = self.pipes.get_mut(idx).and_then(Option::as_mut).ok_or(Fault::InvalidArg)?;
            if pipe.slot != slot || !pipe.isoch_active || pipe.dir_in {
                return Err(Fault::InvalidArg);
            }
            if src.len() > usize::from(pipe.max_esit) {
                return Err(Fault::InvalidArg);
            }
            if pipe.in_flight >= pipe.ring_packets {
                return Err(Fault::Code(CC_DATA_BUFFER));
            }
            let s = pipe.tail_slot;
            if !src.is_empty() {
                pipe.buf.write(usize::from(s) * usize::from(pipe.slot_stride), src);
            }
            pipe.ioc_counter = pipe.ioc_counter.wrapping_add(1);
            let ioc = pipe.ioc_counter >= pipe.ioc_stride;
            if ioc {
                pipe.ioc_counter = 0;
            }
            pipe.push_isoch_td(s, src.len(), frame_id, ioc);
            pipe.tail_slot = (pipe.tail_slot + 1) % pipe.ring_packets;
            pipe.in_flight += 1;
            pipe.dci
        };
        self.mmio.w32(self.db + 4 * u32::from(slot), u32::from(dci));
        Ok(())
    }

    /// Services all queued Isochronous transfer events in FIFO order, delivering IN packets,
    /// refilling OUT packets, and recovering from `CC_RING_UNDERRUN` / `CC_RING_OVERRUN` /
    /// `CC_MISSED_SERVICE` without ever halting the Isoch endpoint.
    pub(crate) fn service_isoch<C: Clock, F: FnMut(VirtioInputEvent), H: UsbHostClient>(
        &mut self,
        env: &mut Env<'_, A, C, F, H>,
    ) {
        let mut scratch = [0u8; ISOCH_SCRATCH_BYTES];

        // First flush any Isoch IN packets buffered during an earlier `SlotCap` sync wait.
        for idx in 0..MAX_CLIENT_PIPES {
            loop {
                let (slot, dci, slot_idx, meta, slot_stride) = {
                    let Some(pipe) = self.pipes[idx].as_ref() else { break };
                    if !pipe.isoch_active || !pipe.dir_in || pipe.ready_count == 0 {
                        break;
                    }
                    let s = pipe.ready_head;
                    (pipe.slot, pipe.dci, s, pipe.read_slot_meta(s), pipe.slot_stride)
                };
                let copy_len = usize::from(meta.len).min(scratch.len());
                if copy_len > 0 {
                    if let Some(pipe) = self.pipes[idx].as_ref() {
                        pipe.buf.read(usize::from(slot_idx) * usize::from(slot_stride), &mut scratch[..copy_len]);
                    }
                }
                let consumed = env.host.on_isoch_in(IsochDone {
                    slot,
                    pipe: PipeId::new(slot, idx as u8),
                    mfindex: meta.mfindex,
                    status: meta.status,
                    data: &scratch[..copy_len],
                });
                if !consumed {
                    break;
                }
                let requeued = if let Some(pipe) = self.pipes[idx].as_mut() {
                    pipe.ready_head = (pipe.ready_head + 1) % pipe.ring_packets;
                    pipe.ready_count -= 1;
                    if pipe.in_flight < pipe.ring_packets.saturating_sub(pipe.ready_count) {
                        let tail = pipe.tail_slot;
                        pipe.ioc_counter = pipe.ioc_counter.wrapping_add(1);
                        let ioc = pipe.ioc_counter >= pipe.ioc_stride;
                        if ioc {
                            pipe.ioc_counter = 0;
                        }
                        let esit = usize::from(pipe.max_esit);
                        pipe.push_isoch_td(tail, esit, None, ioc);
                        pipe.tail_slot = (pipe.tail_slot + 1) % pipe.ring_packets;
                        pipe.in_flight += 1;
                        true
                    } else {
                        false
                    }
                } else {
                    false
                };
                if requeued {
                    self.mmio.w32(self.db + 4 * u32::from(slot), u32::from(dci));
                }
            }
        }

        // Now drain every newly received Isoch event in FIFO order.
        while let Some(ev) = self.pop_isoch_event() {
            let idx = usize::from(ev.pipe_idx);
            let Some((slot, dci, dir_in)) = self.pipes[idx]
                .as_ref()
                .filter(|p| p.isoch_active)
                .map(|p| (p.slot, p.dci, p.dir_in))
            else {
                continue;
            };
            let pipe_id = PipeId::new(slot, ev.pipe_idx);
            let ev_status = isoch_status_from_code(ev.code);

            // Ring Underrun (14) / Ring Overrun (15): endpoint stays Running; re-prime immediately!
            if ev.code == CC_RING_UNDERRUN || ev.code == CC_RING_OVERRUN {
                if dir_in {
                    let _ = env.host.on_isoch_in(IsochDone {
                        slot,
                        pipe: pipe_id,
                        mfindex: ev.mfindex,
                        status: ev_status,
                        data: &[],
                    });
                }
                if let Some(pipe) = self.pipes[idx].as_mut() {
                    pipe.in_flight = 0;
                    pipe.head_trb = pipe.ring.enqueue_index();
                    pipe.head_slot = pipe.tail_slot;
                    pipe.ioc_counter = 0;
                }
                self.prime_isoch_pipe(env, idx);
                self.mmio.w32(self.db + 4 * u32::from(slot), u32::from(dci));
                continue;
            }

            // Missed Service (23) / Isoch Buffer Overrun (31) with null TRB pointer:
            // emit status and ensure the ring stays primed without halting.
            if (ev.code == CC_MISSED_SERVICE || ev.code == CC_ISOCH_OVERRUN) && ev.trb_param == 0 {
                if dir_in {
                    let _ = env.host.on_isoch_in(IsochDone {
                        slot,
                        pipe: pipe_id,
                        mfindex: ev.mfindex,
                        status: IsochStatus::MissedService,
                        data: &[],
                    });
                }
                let need_topup = self.pipes[idx].as_ref().is_some_and(|p| p.in_flight < p.prime);
                if need_topup {
                    self.prime_isoch_pipe(env, idx);
                    self.mmio.w32(self.db + 4 * u32::from(slot), u32::from(dci));
                }
                continue;
            }

            // Locate the target TD in `[head_slot .. head_slot + in_flight)`.
            let completed_count = {
                let Some(pipe) = self.pipes[idx].as_ref() else { continue };
                let mut cur_trb = pipe.head_trb;
                let mut found = None;
                for step in 0..pipe.in_flight {
                    let (next_trb, _total, matched) = pipe.inspect_td(cur_trb, ev.trb_param);
                    if let Some(cum_end) = matched {
                        found = Some((step + 1, cum_end));
                        break;
                    }
                    cur_trb = next_trb;
                }
                found
            };

            let Some((steps, target_cum_end)) = completed_count else {
                // Unknown or already-advanced TRB pointer; if missed service, still notify host.
                if (ev.code == CC_MISSED_SERVICE || ev.code == CC_ISOCH_OVERRUN) && dir_in {
                    let _ = env.host.on_isoch_in(IsochDone {
                        slot,
                        pipe: pipe_id,
                        mfindex: ev.mfindex,
                        status: IsochStatus::MissedService,
                        data: &[],
                    });
                }
                continue;
            };

            let mut ring_bell = false;
            for step in 0..steps {
                let is_target = step + 1 == steps;
                let (slot_idx, slot_stride, max_esit, pkt_len, pkt_status) = {
                    let Some(pipe) = self.pipes[idx].as_mut() else { break };
                    let (next_trb, td_total, _) = pipe.inspect_td(pipe.head_trb, 0);
                    let s = pipe.head_slot;
                    pipe.head_trb = next_trb;
                    pipe.head_slot = (pipe.head_slot + 1) % pipe.ring_packets;
                    pipe.in_flight = pipe.in_flight.saturating_sub(1);

                    let (len, status) = if !is_target {
                        // Preceding non-IOC TRBs completed silently with full length!
                        (td_total as usize, IsochStatus::Ok)
                    } else if ev.code == CC_SUCCESS || ev.code == CC_SHORT_PACKET {
                        let got = target_cum_end.saturating_sub(ev.residual) as usize;
                        (got, ev_status)
                    } else {
                        (0usize, ev_status)
                    };
                    (s, pipe.slot_stride, pipe.max_esit, len, status)
                };

                if dir_in {
                    let copy_len = pkt_len.min(scratch.len());
                    if copy_len > 0 {
                        if let Some(pipe) = self.pipes[idx].as_ref() {
                            pipe.buf.read(usize::from(slot_idx) * usize::from(slot_stride), &mut scratch[..copy_len]);
                        }
                    }
                    let consumed = env.host.on_isoch_in(IsochDone {
                        slot,
                        pipe: pipe_id,
                        mfindex: ev.mfindex,
                        status: pkt_status,
                        data: &scratch[..copy_len],
                    });
                    if let Some(pipe) = self.pipes[idx].as_mut() {
                        if consumed {
                            if pipe.in_flight < pipe.ring_packets.saturating_sub(pipe.ready_count) {
                                let tail = pipe.tail_slot;
                                pipe.ioc_counter = pipe.ioc_counter.wrapping_add(1);
                                let ioc = pipe.ioc_counter >= pipe.ioc_stride;
                                if ioc {
                                    pipe.ioc_counter = 0;
                                }
                                let esit = usize::from(pipe.max_esit);
                                pipe.push_isoch_td(tail, esit, None, ioc);
                                pipe.tail_slot = (pipe.tail_slot + 1) % pipe.ring_packets;
                                pipe.in_flight += 1;
                                ring_bell = true;
                            }
                        } else {
                            // Retain packet in DMA ready ring for `isoch_poll_in`.
                            if pipe.ready_count == 0 {
                                pipe.ready_head = slot_idx;
                            } else if pipe.ready_count >= pipe.ring_packets {
                                pipe.ready_head = (pipe.ready_head + 1) % pipe.ring_packets;
                                pipe.ready_count -= 1;
                            }
                            pipe.write_slot_meta(slot_idx, copy_len as u16, ev.mfindex, pkt_status);
                            pipe.ready_count += 1;
                        }
                    }
                } else {
                    // Isoch OUT completed: ask host client for the next packet to replenish the ring.
                    let ask = usize::from(max_esit).min(scratch.len());
                    if let Some(n) = env.host.on_isoch_out_refill(slot, pipe_id, &mut scratch[..ask]) {
                        let n = n.min(ask);
                        if let Some(pipe) = self.pipes[idx].as_mut() {
                            if pipe.in_flight < pipe.ring_packets {
                                let tail = pipe.tail_slot;
                                if n > 0 {
                                    pipe.buf.write(usize::from(tail) * usize::from(pipe.slot_stride), &scratch[..n]);
                                }
                                pipe.ioc_counter = pipe.ioc_counter.wrapping_add(1);
                                let ioc = pipe.ioc_counter >= pipe.ioc_stride;
                                if ioc {
                                    pipe.ioc_counter = 0;
                                }
                                pipe.push_isoch_td(tail, n, None, ioc);
                                pipe.tail_slot = (pipe.tail_slot + 1) % pipe.ring_packets;
                                pipe.in_flight += 1;
                                ring_bell = true;
                            }
                        }
                    }
                }
            }
            if ring_bell {
                self.mmio.w32(self.db + 4 * u32::from(slot), u32::from(dci));
            }
        }
    }
}
