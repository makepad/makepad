// SPDX-License-Identifier: MIT OR Apache-2.0
//! G16G shared queues, MMIO cursor banks and event protocol (§3.5).
use crate::fw::{FwError, GfxRtkitTransport, BUNDLE_ADDRESS, EP_DOORBELL, FW_BASE, MSG_DM_KICK_PRIMARY};
use crate::regs::{AgxMmio, UatMemory, SGX_FW_READ_DONE, SGX_HOST_TAIL};
use crate::uat::{UatMapFlags, UatTableManager};
use alloc::vec;
use crate::wire::{put32, put64, quad, word};
use super::{is_stamp_reached, DataMasterEntry, DeviceControlEntry, RingError};

pub const CHANNEL_RING_OFFSETS: [u32; 12] = [
    0x10240, 0x16240, 0x1c240, 0xea40, 0x14a40, 0x1aa40,
    0xd240, 0x13240, 0x19240, 0xba40, 0x11a40, 0x17a40,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TxChannel {
    pub ring: u64,
    pub read: u32,
    pub done: u32,
    pub tail: u32,
}

impl TxChannel {
    pub fn work(priority: u8, stage: u8) -> Result<Self, RingError> {
        if stage > 2 || priority > 3 { return Err(RingError::InvalidAddress); }
        let bank = u32::from(stage) * 4 + u32::from(priority);
        Ok(Self {
            ring: BUNDLE_ADDRESS + u64::from(CHANNEL_RING_OFFSETS[usize::from(priority * 3 + stage)]),
            read: SGX_FW_READ_DONE + bank * 16, done: SGX_FW_READ_DONE + bank * 16 + 8,
            tail: SGX_HOST_TAIL + bank * 8,
        })
    }

    pub const DEVICE_CONTROL: Self = Self {
        ring: BUNDLE_ADDRESS + 0x1df00, read: SGX_FW_READ_DONE + 0xc0,
        done: SGX_FW_READ_DONE + 0xc8, tail: SGX_HOST_TAIL + 0x60,
    };

    pub fn cursors(self, mmio: &impl AgxMmio) -> [u32; 3] {
        [mmio.r32(self.read), mmio.r32(self.done), mmio.r32(self.tail)]
    }

    pub(crate) fn descriptor(self) -> [u64; 4] {
        [FW_BASE + 0x28000 + u64::from(self.read - SGX_FW_READ_DONE),
         FW_BASE + 0x28000 + u64::from(self.done - SGX_FW_READ_DONE),
         FW_BASE + 0x20000 + u64::from(self.tail - SGX_HOST_TAIL), self.ring]
    }
}

pub const EVENT_STATE: u64 = FW_BASE + 0x3f1c0;
pub const EVENT_RING: u64 = FW_BASE + 0x3f440;
const STATS_STATE_OFFSET: u64 = 0x3f400;
const STATS_RING: u64 = FW_BASE + 0xeec40;
const STATS_ENTRIES: u32 = 256;
const STATS_ENTRY_BYTES: u64 = 0x48;
pub const WORK_QUEUE_BYTES: usize = 0x24000;
pub const LANE_CAPACITY: u32 = 0x500;

pub fn main_channels() -> [[u64; 4]; 17] {
    let mut channels = [[0; 4]; 17];
    for i in 0..12u8 {
        channels[usize::from(i)] = TxChannel::work(i / 3, i % 3).unwrap().descriptor();
    }
    channels[12] = TxChannel::DEVICE_CONTROL.descriptor();
    channels[13] = [EVENT_STATE, EVENT_RING, FW_BASE + 0x3f200, FW_BASE + 0x43c40];
    channels[14] = [FW_BASE + 0x3f3c0, FW_BASE + 0xe5c40, FW_BASE + STATS_STATE_OFFSET, STATS_RING];
    channels[15][0] = FW_BASE + 0x6c440;
    channels
}

impl DataMasterEntry {
    pub fn work(tag: u64, queue: u64, stage: u8, head: u16, event: u8, first: bool) -> Self {
        let mut bytes = [0; 0x18];
        put64(&mut bytes, 0, tag);
        put64(&mut bytes, 8, queue);
        put32(&mut bytes, 0x10, u32::from(stage));
        put32(&mut bytes, 0x14, u32::from(head) | (u32::from(event) << 16) | (u32::from(first) << 24));
        Self(bytes)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum G16Event {
    Fault, Completion, Timeout, OpeningAck,
    Grow { context: u32, slot: u32, counter: u32, subpipe: u32, halt_count: u64 },
    MemoryLimit { event: u32, stamp: u32 },
}

impl G16Event {
    pub fn decode(bytes: &[u8; 0x48]) -> Result<Self, RingError> {
        Ok(match word(bytes, 0) {
            0 => Self::Fault, 1 => Self::Completion, 4 => Self::Timeout,
            6 => Self::Grow { context: word(bytes, 4), slot: word(bytes, 8), counter: word(bytes, 12),
                subpipe: word(bytes, 16), halt_count: quad(bytes, 20) },
            7 if word(bytes, 4) == 0 && word(bytes, 8) == 1 =>
                Self::MemoryLimit { event: word(bytes, 12), stamp: word(bytes, 16) },
            13 => Self::OpeningAck,
            kind => return Err(RingError::UnknownMsgType(kind)),
        })
    }

    pub fn growth_reply(self, grown: bool) -> Option<DeviceControlEntry> {
        let Self::Grow { context, slot, counter, subpipe, halt_count } = self else { return None };
        let mut bytes = [0; 64];
        for (off, value) in [(0, 8), (4, u32::from(grown)), (8, slot), (12, context),
            (16, counter), (20, subpipe)] { put32(&mut bytes, off, value); }
        put64(&mut bytes, 24, halt_count);
        Some(DeviceControlEntry(bytes))
    }

    pub fn partial_reply(self, queue: u64) -> Option<DeviceControlEntry> {
        let Self::MemoryLimit { stamp, .. } = self else { return None };
        let mut bytes = [0; 64];
        put32(&mut bytes, 0, 9);
        put32(&mut bytes, 4, 1);
        put64(&mut bytes, 8, queue);
        put32(&mut bytes, 16, stamp);
        Some(DeviceControlEntry(bytes))
    }
}

pub fn drain_rx(mem: &mut impl UatMemory, uat: &UatTableManager,
    handle: impl FnMut(G16Event) -> Result<(), FwError>) -> Result<(), FwError>
{
    drain_rx_with_stats(mem, uat, None, handle)
}

// Sample only the first word of each published Stats entry (§3.5). Diagnostics
// must never hold up the mandatory auxiliary cursor acknowledgement.
fn observe_stats(mem: &mut impl UatMemory, uat: &UatTableManager, state_pa: u64,
    head: u32, observe: &mut dyn FnMut(u32))
{
    let Ok(mut rd) = mem.read_u32(state_pa) else { return };
    if rd >= STATS_ENTRIES || head >= STATS_ENTRIES || rd == head { return; }
    mem.dsb_sy();
    while rd != head {
        let va = STATS_RING + u64::from(rd) * STATS_ENTRY_BYTES;
        if let Ok(pa) = uat.resolve(mem, None, va) {
            if let Ok(kind) = mem.read_u32_coherent(pa) { observe(kind); }
        }
        rd = (rd + 1) % STATS_ENTRIES;
    }
    mem.dsb_sy();
}

pub(crate) fn drain_rx_with_stats(mem: &mut impl UatMemory, uat: &UatTableManager,
    mut stats: Option<&mut dyn FnMut(u32)>,
    mut handle: impl FnMut(G16Event) -> Result<(), FwError>) -> Result<(), FwError>
{
    for state in [0x3f3c0, STATS_STATE_OFFSET, 0x3f200, 0x3f230, 0x3f260, 0x3f290, 0x3f2c0, 0x3f2f0] {
        let pa = uat.resolve(mem, None, FW_BASE + state)?;
        let head = mem.read_u32(pa + 0x20)?;
        if state == STATS_STATE_OFFSET {
            if let Some(observe) = stats.take() { observe_stats(mem, uat, pa, head, observe); }
        }
        mem.write_u32(pa, head)?;
    }
    let pa = uat.resolve(mem, None, EVENT_STATE)?;
    let mut rd = mem.read_u32(pa)?;
    let wr = mem.read_u32(pa + 0x20)?;
    if rd >= 256 || wr >= 256 { return Err(RingError::CorruptIndices.into()); }
    mem.dsb_sy();
    while rd != wr {
        let mut bytes = [0; 0x48];
        let va = EVENT_RING + u64::from(rd) * 0x48;
        let first = bytes.len().min(0x4000 - (va as usize & 0x3fff));
        mem.read_bytes(uat.resolve(mem, None, va)?, &mut bytes[..first])?;
        if first < bytes.len() {
            mem.read_bytes(uat.resolve(mem, None, va + first as u64)?, &mut bytes[first..])?;
        }
        let event = G16Event::decode(&bytes)?;
        rd = (rd + 1) & 255;
        mem.dsb_sy();
        mem.write_u32(pa, rd)?;
        handle(event)?;
    }
    mem.dsb_sy();
    Ok(())
}

pub fn dependency(stamp_va: u64, wait: u32, event: u32, stamp: u32, uuid: u32, dynamic: bool) -> [u8; 64] {
    let mut item = [0; 64];
    put64(&mut item, 4, stamp_va);
    put64(&mut item, 12, stamp_va);
    for (off, value) in [(0, 4), (0x14, wait), (0x20, event), (0x24, stamp), (0x28, uuid),
        (0x30, u32::from(dynamic))] { put32(&mut item, off, value); }
    item
}

pub fn queue_header(pointers: u64, ring: u64, jobs: u64, private: u64, context: u64,
    priority: u8, uuid: u32, nonpreempt_compute: bool) -> Result<[u8; 0xb0], RingError>
{
    let (mask, first, last) = match priority {
        0 => (0xffff_ffff_ffff_0000, 1, 1), 1 => (0xffff_ffff_0000_0000, 0, 0),
        2 => (0xffff_0000_0000_0000, 0, 2), 3 => (0, 0, 3),
        _ => return Err(RingError::InvalidAddress),
    };
    let mut bytes = [0; 0xb0];
    for (off, v) in [(0, pointers), (8, ring), (16, jobs), (24, private), (0x38, mask), (0xa4, context)] {
        put64(&mut bytes, off, v);
    }
    for (off, v) in [(0x2c, u32::MAX), (0x30, if nonpreempt_compute { 0 } else { u32::from(priority) }),
        (0x34, u32::from(priority)), (0x40, first), (0x48, if nonpreempt_compute { 1 } else { last }),
        (0x4c, u32::MAX), (0x50, uuid)] { put32(&mut bytes, off, v); }
    Ok(bytes)
}

pub fn initialize_queue(buf: &mut [u8; WORK_QUEUE_BYTES], base: u64, priority: u8,
    uuids: [u32; 3], nonpreempt_compute: bool) -> Result<(), RingError>
{
    if base & 0x3fff != 0 || base.checked_add(WORK_QUEUE_BYTES as u64).is_none() || priority > 3 {
        return Err(RingError::InvalidAddress);
    }
    buf.fill(0);
    for (stage, &uuid) in uuids.iter().enumerate() {
        let off = stage * 0xc000;
        let lane = base + off as u64;
        let header = queue_header(lane + 0x4000, lane + 0x8000, base + 0x4100, lane + 0xb0,
            base + 0x4140, priority, uuid, nonpreempt_compute && stage == 2)?;
        buf[off..off + 0xb0].copy_from_slice(&header);
        put32(buf, off + 0x4050, LANE_CAPACITY);
        put32(buf, off + 0x5040, if stage == 0 { 0xb00 } else { 0 });
    }
    put64(buf, 0x4108, base + 0x4100);
    for (off, v) in [(0, 0xff), (1, 0xff), (5, 1), (0x26, 2), (0x33, 0xff)] { buf[0x4140 + off] = v; }
    Ok(())
}

pub fn allocate_queue(mem: &mut impl UatMemory, uat: &mut UatTableManager, base: u64,
    priority: u8, uuids: [u32; 3], nonpreempt_compute: bool) -> Result<(),FwError>
{
    let mut bytes = vec![0; WORK_QUEUE_BYTES];
    initialize_queue(bytes.as_mut_slice().try_into().unwrap(),base,priority,uuids,nonpreempt_compute)?;
    for stage in 0..3 {
        let lane = base+stage*0xc000;
        uat.allocate_buffer(mem,None,lane,0x4000,UatMapFlags::FW_PRIV_RW)?;
        uat.allocate_buffer(mem,None,lane+0x4000,0x8000,UatMapFlags::FW_SHARED_RW)?;
    }
    uat.write_virtual(mem,None,base,&bytes)?;
    Ok(())
}

/// VA distance between the tiered work queues.
pub const WORK_QUEUE_STRIDE: u64 = 0x40000;

/// Class of GPU work, and through it the firmware priority tier it runs on. Each tier owns one
/// work queue (TA, 3D and preemptible CL lanes).
///
/// Per `docs/hw-specs/apple-m4-agx-g16g.md` §3.5, firmware priorities run `0` (Realtime/highest)
/// down to `3` (Low), with user queues using `2` (Normal) or `3` (Low). Compositor stays on the
/// hardware-verified Normal (`2`) tier while lower-priority AI/background compute runs on Low (`3`).
/// HARDWARE VERIFY: whether user queues can also use tiers `0`/`1` on M4 firmware.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkClass {
    Compositor,
    InteractiveUi,
    RealtimeAi,
    InteractiveAi,
    Background,
}

impl WorkClass {
    /// All four hardware priority tiers (`2` Normal first so the compositor keeps queue slot 0).
    pub const PRIORITIES: [u8; 4] = [2, 3, 1, 0];

    /// Priority of TA and 3D work (`0` = highest, `3` = lowest; `2` = verified Normal).
    pub const fn priority(self) -> u8 {
        match self {
            Self::Compositor | Self::InteractiveUi | Self::RealtimeAi => 2,
            Self::InteractiveAi | Self::Background => 3,
        }
    }

    /// Priority of compute work (`2` = Normal for realtime/compositor, `3` = Low for background).
    pub const fn compute_priority(self) -> u8 {
        self.priority()
    }
}

/// The queue of one priority tier: its index, VA, UUID triplet and event slots.
/// Priority `2` (Normal, verified compositor) stays at slot `0` (`base`, UUIDs `41..=43`,
/// events `32..=34`) so existing single-queue boot paths keep identical queue addresses.
pub fn tier_queue(base: u64, priority: u8) -> Result<(u8, u64, [u32; 3]), RingError> {
    let index = match priority {
        2 => 0,
        3 => 1,
        1 => 2,
        0 => 3,
        _ => return Err(RingError::InvalidAddress),
    };
    let first = 41 + u32::from(index) * 3;
    Ok((index, base + u64::from(index) * WORK_QUEUE_STRIDE, [first, first + 1, first + 2]))
}

/// All four tiered queues, every compute lane preemptible.
pub fn allocate_tier_queues(mem: &mut impl UatMemory, uat: &mut UatTableManager, base: u64) -> Result<(), FwError> {
    for priority in WorkClass::PRIORITIES {
        let (_, va, uuids) = tier_queue(base, priority)?;
        allocate_queue(mem, uat, va, priority, uuids, false)?;
    }
    Ok(())
}

pub fn queue_event(index: u8, stage: u8) -> Result<u8,RingError> {
    if index >= 32 || stage > 2 { return Err(RingError::InvalidAddress); }
    Ok(32+index*3+stage)
}

pub struct LaneSubmission<'a> {
    pub queue: u64,
    pub tag: u64,
    pub event: u8,
    pub first_use: bool,
    pub items: &'a [u64],
}

#[derive(Clone, Copy, Debug)]
pub struct SubmittedLane {
    pub channel: TxChannel,
    pub head: u32,
    pub outer_head: u32,
    pub pointers: u64,
}

/// Published tails remain owned by this batch while its doorbells are retried.
pub struct PublishedWork {
    pub lanes: [Option<SubmittedLane>; 3],
    pending: [bool; 2],
    priority: u8,
}

impl PublishedWork {
    pub fn kick(&mut self, transport: &mut impl GfxRtkitTransport) -> Result<(),FwError> {
        for (i, engine) in [0,2].into_iter().enumerate() {
            if self.pending[i] {
                transport.send_ep(EP_DOORBELL,MSG_DM_KICK_PRIMARY | (u64::from(self.priority)<<2) | engine)?;
                self.pending[i] = false;
            }
        }
        Ok(())
    }
}

pub fn publish_work(mem: &mut impl UatMemory, mmio: &impl AgxMmio, uat: &UatTableManager,
    priority: u8, stages: [Option<LaneSubmission<'_>>; 3]) -> Result<PublishedWork, FwError>
{
    if stages.iter().all(Option::is_none) { return Err(FwError::InvalidState); }
    let mut receipts = [None; 3];
    let mut old_heads = [None; 3];
    for stage in [1, 0, 2] {
        let Some(work) = &stages[stage] else { continue };
        let channel = TxChannel::work(priority, stage as u8)?;
        let [rd, done, tail] = channel.cursors(mmio);
        if work.queue & 0x3fff != 0 || work.queue.checked_add(0xc000).is_none() {
            return Err(RingError::InvalidAddress.into());
        }
        let pointers = work.queue + 0x4000;
        let pa = uat.resolve(mem, None, pointers)?;
        let head = mem.read_u32(pa + 0x40)?;
        let complete = mem.read_u32(pa)?;
        if rd > 255 || done > 255 || tail > 255 || head >= LANE_CAPACITY || complete >= LANE_CAPACITY {
            return Err(RingError::CorruptIndices.into());
        }
        let used = (head + LANE_CAPACITY - complete) % LANE_CAPACITY;
        let count = u32::try_from(work.items.len()).map_err(|_| FwError::WorkStillPending)?;
        if count == 0 || count > LANE_CAPACITY - 1 - used || (tail + 256 - done) % 256 >= 64 {
            return Err(FwError::WorkStillPending);
        }
        let new_head = (head + count) % LANE_CAPACITY;
        for (i, &item) in work.items.iter().enumerate() {
            let idx = (head + i as u32) % LANE_CAPACITY;
            let addr = pointers + 0x4000 + u64::from(idx) * 8;
            uat.write_virtual(mem, None, addr, &item.to_le_bytes())?;
        }
        old_heads[stage] = Some((pa,head));
        receipts[stage] = Some(SubmittedLane { channel, head: new_head, outer_head: (tail + 1) & 255, pointers });
    }
    let publish_entries = (|| -> Result<(),FwError> {
        for (lane, previous) in receipts.iter().zip(old_heads) {
            if let (Some(lane), Some((pa,_))) = (lane,previous) { mem.write_u32(pa+0x40,lane.head)?; }
        }
        for stage in [1, 0, 2] {
            let (Some(work), Some(lane)) = (&stages[stage], receipts[stage]) else { continue };
            let entry = DataMasterEntry::work(work.tag, work.queue, stage as u8, lane.head as u16,
                work.event, work.first_use);
            let index = (lane.outer_head + 255) & 255;
            uat.write_virtual(mem, None, lane.channel.ring + u64::from(index) * 24, &entry.0)?;
        }
        Ok(())
    })();
    if let Err(err) = publish_entries {
        for (pa,head) in old_heads.into_iter().flatten() { mem.write_u32(pa + 0x40,head)?; }
        mem.dsb_sy();
        return Err(err);
    }
    uat.flush_stale(mem);
    mem.dsb_sy();
    for stage in [1, 0, 2] {
        if let Some(lane) = receipts[stage] { mmio.w32(lane.channel.tail, lane.outer_head); }
    }
    mem.dsb_sy();
    Ok(PublishedWork {
        pending: [receipts[1].is_some() || receipts[0].is_some(), receipts[2].is_some()],
        lanes: receipts, priority,
    })
}

impl SubmittedLane {
    /// The firmware wrote the work's stamp: the GPU is done with it. The rest of
    /// [`Self::retired`] follows.
    pub fn stamped(&self, mem: &impl UatMemory, uat: &UatTableManager, target: u32) -> Result<bool, FwError> {
        Ok(is_stamp_reached(mem.read_u32(uat.resolve(mem, None, self.pointers + 0x1040)?)?, target))
    }

    pub fn retired(&self, mem: &impl UatMemory, mmio: &impl AgxMmio, uat: &UatTableManager,
        driver_stamp: u64, target: u32, notifier: u64, shared_notifier: u64, total: u32, render: bool) -> Result<bool, FwError>
    {
        let read = |va| -> Result<u32, FwError> { Ok(mem.read_u32(uat.resolve(mem, None, va)?)?) };
        let reached = |value, head, cap| value < cap && (value + cap - head) % cap < cap / 2;
        let [rd, done, _] = self.channel.cursors(mmio);
        let [cr, cd, ct] = TxChannel::DEVICE_CONTROL.cursors(mmio);
        Ok(is_stamp_reached(read(self.pointers + 0x1040)?, target) && is_stamp_reached(read(driver_stamp)?, target)
            && read(notifier + 0x94)? == 0 && is_stamp_reached(read(shared_notifier + 12)?, total)
            && reached(read(self.pointers)?, self.head, LANE_CAPACITY)
            && reached(read(self.pointers + 0x30)?, self.head, LANE_CAPACITY)
            && reached(rd, self.outer_head, 256) && reached(done, self.outer_head, 256)
            && (!render || (cr == cd && cd == ct)))
    }
}

impl DeviceControlEntry {
    pub fn destroy_context(context_va: u64, context: &[u8; 64]) -> Self {
        let mut bytes = [0; 64];
        put32(&mut bytes, 0, 0x14);
        bytes[8..12].copy_from_slice(&[context[0x26],context[0],context[1],context[4]]);
        put64(&mut bytes, 0x0c, context_va);
        Self(bytes)
    }

    /// Post a reply, then kick EP 0x21 with MSG_DEVICE_CONTROL_KICK.
    pub fn publish(&self, uat: &UatTableManager, mem: &mut impl UatMemory, mmio: &impl AgxMmio)
        -> Result<(),FwError>
    {
        let channel = TxChannel::DEVICE_CONTROL;
        let [rd,done,tail] = channel.cursors(mmio);
        if rd > 255 || done > 255 || tail > 255 { return Err(RingError::CorruptIndices.into()); }
        let next = (tail+1)&255;
        if next == done || next == rd { return Err(RingError::Full.into()); }
        uat.write_virtual(mem,None,channel.ring+u64::from(tail)*64,&self.0)?;
        uat.flush_stale(mem);
        mem.dsb_sy();
        mmio.w32(channel.tail,next);
        mem.dsb_sy();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn four_priority_queues_route_to_distinct_tx_channels_and_preemptible_cl() {
        use WorkClass::*;
        assert_eq!([Compositor, InteractiveUi, RealtimeAi, InteractiveAi, Background].map(WorkClass::priority), [2, 2, 2, 3, 3]);
        assert_eq!([Compositor, InteractiveUi, RealtimeAi, InteractiveAi, Background].map(WorkClass::compute_priority), [2, 2, 2, 3, 3]);
        let base = 0xffff_fc23_0200_0000;
        let (mut rings, mut tails, mut events, mut uuids) = (vec![], vec![], vec![], vec![]);
        let mut image = vec![0; WORK_QUEUE_BYTES];
        let mut end = base;
        for priority in WorkClass::PRIORITIES {
            let (index, va, ids) = tier_queue(base, priority).unwrap();
            assert!(va >= end, "queues do not overlap");
            end = va + WORK_QUEUE_BYTES as u64;
            for stage in 0..3 {
                let channel = TxChannel::work(priority, stage).unwrap();
                rings.push(channel.ring);
                tails.push(channel.tail);
                events.push(queue_event(index, stage).unwrap());
                uuids.push(ids[usize::from(stage)]);
            }
            let buf: &mut [u8; WORK_QUEUE_BYTES] = image.as_mut_slice().try_into().unwrap();
            initialize_queue(buf, va, priority, ids, false).unwrap();
            let compute = 2 * 0xc000;
            let preemptible = queue_header(0, 0, 0, 0, 0, priority, ids[2], false).unwrap();
            assert_eq!(buf[compute + 0x30..compute + 0x4c], preemptible[0x30..0x4c]);
            assert_eq!(word(buf, compute + 0x30), u32::from(priority));
        }
        assert_eq!(events[..2], [32, 33], "the compositor keeps the first event slots");
        rings.sort_unstable();
        rings.dedup();
        tails.sort_unstable();
        tails.dedup();
        assert_eq!((rings.len(), tails.len()), (12, 12));
        events.dedup();
        uuids.dedup();
        assert_eq!((events.len(), uuids.len()), (12, 12));
    }
}
