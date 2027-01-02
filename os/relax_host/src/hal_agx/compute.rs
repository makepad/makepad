// SPDX-License-Identifier: MIT OR Apache-2.0
//! Apple9 direct compute. Only entry blocks belong in the 23-bit window.
//! Shader bodies and their entry blocks persist for the VM lifetime. Launch
//! records and stubs are recycled once their work retires, rewritten in place
//! for the next binding, as render passes rewrite theirs between works.
#![forbid(unsafe_code)]

use super::*;
use apple_agx::apple9::{
    desc::*, isa::{Apple9Program, APPLE9_PREFETCH_PAD_BYTES},
    payload::{apple9_compute_fill_parts, build_apple9_compute_launch},
    validate_apple9_compute_stage,
};
use std::collections::HashMap;

const COMPUTE_PAYLOAD: u64 = CONTEXT_BASE + 0x2000_0000;
const COMPUTE_SCRATCH: u64 = 0x70_0600_0000;
const COMPUTE_WORK: u64 = WORK_BASE + 0x10_0000;
const TIER_BYTES: usize = 1 << 21;
const BODIES: u64 = EXEC + 4 * TIER_BYTES as u64;

const fn arena_offset(tier: usize) -> usize {
    assert!(tier < 4);
    let at = tier * TIER_BYTES + UAT_PAGE_SIZE as usize;
    assert!(at + APPLE9_ENTRY_CODE_OFFSET <= APPLE9_ENTRY_MAX_OFFSET as usize);
    at
}

const _: () = {
    assert!(APPLE9_ENTRY_MAX_OFFSET == 0x007f_ffea);
    assert!(APPLE9_ENTRY_HEADER_SIZE <= UAT_PAGE_SIZE as usize);
    let mut tier = 0;
    while tier < 4 {
        assert!(arena_offset(tier) % UAT_PAGE_SIZE as usize == 0);
        assert!(arena_offset(tier) + APPLE9_ENTRY_BLOCK_SIZE <= (tier + 1) * TIER_BYTES);
        tier += 1;
    }
};

/// Validated direct-buffer kernel. The caller establishes index bounds for
/// the chosen grid, as required by the Apple9 compute ISA contract.
pub struct ComputeKernel {
    program: Apple9Program,
    resources: usize,
}

impl ComputeKernel {
    pub fn new(program: Apple9Program, resources: usize) -> Result<Self, &'static str> {
        validate_apple9_compute_stage(&program.bytes, resources)?;
        if program.publication_count > 1022 { return Err("invalid Apple9 publication count"); }
        Ok(Self { program, resources })
    }
}

/// One direct launch. Set depends_on_prior for a hazard against any earlier
/// launch since the last barrier. Across slices the previous work must retire.
#[derive(Clone, Copy)]
pub struct ComputeDispatch<'a> {
    pub kernel: &'a ComputeKernel,
    pub buffers: &'a [&'a UnifiedPages],
    pub global: [u32; 3],
    pub local: [u32; 3],
    pub depends_on_prior: bool,
    pub estimated_ns: u64,
}

/// Re-evaluate on each admission. Supply the arbiter's recommended slice
/// and the remaining time less its compositor guard and admitted work.
#[derive(Clone, Copy)]
pub struct ComputeBudget {
    pub recommended_ns: u64,
    pub slack_ns: u64,
}

impl ComputeBudget {
    pub fn before_deadline(recommended_ns: u64, remaining_ns: u64, guard_ns: u64, admitted_ns: u64) -> Self {
        Self { recommended_ns, slack_ns: remaining_ns.saturating_sub(guard_ns).saturating_sub(admitted_ns) }
    }

    fn prefix(self, class: WorkClass, batch: &[ComputeDispatch<'_>]) -> Result<(usize, u64), FwError> {
        let ceiling = match class {
            WorkClass::Background => 750_000,
            WorkClass::InteractiveAi => 1_500_000,
            _ => u64::MAX,
        };
        let limit = ceiling.min(self.recommended_ns).min(self.slack_ns);
        let mut left = limit;
        if batch.is_empty() { return Err(FwError::InvalidState); }
        let mut count = 0;
        for d in batch {
            if d.estimated_ns == 0 || d.estimated_ns > ceiling {
                if count == 0 { return Err(FwError::InvalidState); }
                break;
            }
            let Some(rest) = left.checked_sub(d.estimated_ns) else { break; };
            left = rest;
            count += 1;
        }
        Ok((count, self.slack_ns - (limit - left)))
    }
}

#[derive(Default)]
pub(super) struct ComputeArena {
    pool: Option<OperandPool>,
    used: u64,
    mapped: u64,
}

#[derive(Hash, Eq, PartialEq)]
struct LaunchKey {
    entry: u32,
    publications: u16,
    roots: Vec<u64>,
}

#[derive(Clone, Copy)]
struct Launch {
    shader: u64,
    stub: u64,
    record: u64,
    groups: [u32; 3],
}

/// One work slot per CL. Each launch stub embeds its root addresses as
/// instructions: a retired slot keeps them for the same bindings, or is
/// rewritten for others. Every stub has room for the largest root set.
#[derive(Default)]
pub(super) struct ComputeLane {
    pub(super) pending: Option<PendingWork>,
    kick: Option<PublishedWork>,
    kick_error: Option<FwError>,
    submissions: u64,
    scratch_mapped: u64,
    stream_mapped: u64,
    entries_mapped: u64,
    shaders: HashMap<Vec<u8>, (u32, u64)>,
    available: HashMap<LaunchKey, VecDeque<Launch>>,
    launches: Vec<(LaunchKey, Launch)>,
}

impl ComputeLane {
    fn recycle(&mut self) {
        for (key, launch) in self.launches.drain(..) {
            self.available.entry(key).or_default().push_back(launch);
        }
    }
}

fn grow(uat: &mut UatTableManager, ram: &mut impl UatMemory, base: u64,
    mapped: &mut u64, size: u64, flags: UatMapFlags) -> Result<(), FwError>
{
    while *mapped < size {
        uat.allocate_buffer(ram, Some(COMPUTE_ASID), base + *mapped, UAT_PAGE_SIZE, flags)?;
        *mapped += UAT_PAGE_SIZE;
    }
    Ok(())
}

impl ComputeArena {
    fn append(&mut self, uat: &mut UatTableManager, ram: &mut impl UatMemory,
        bytes: &[u8], guard: u64) -> Result<u64, FwError>
    {
        let end = self.used.checked_add(bytes.len() as u64).and_then(|n| n.checked_add(guard))
            .filter(|&n| n <= EXEC + (1 << 32) - BODIES).ok_or(apple_agx::AgxMemError::OutOfMemory)?;
        grow(uat, ram, BODIES, &mut self.mapped, end, UatMapFlags::GPU_SHARED_RO)?;
        let at = BODIES + self.used;
        uat.write_virtual(ram, Some(COMPUTE_ASID), at, bytes)?;
        self.used = end.next_multiple_of(64);
        Ok(at)
    }
}

impl<M: AgxMmio, R: UatMemory, T: GfxRtkitTransport> AgxDevice<M, R, T> {
    /// Offline G1a placement. The HAL relocates the validated body and roots
    /// into persistent storage so changing a fill never patches executable code.
    pub fn compute_arena(class: WorkClass) -> (u64, u64, usize) {
        (COMPUTE_PAYLOAD, EXEC, arena_offset(usize::from(class.compute_priority())))
    }

    pub fn compute_retired(&mut self, class: WorkClass) -> Result<bool, FwError> {
        self.ready()?;
        Ok(self.compute[usize::from(class.compute_priority())].pending.is_none())
    }

    pub(super) fn poll_compute(&mut self) -> Result<(), FwError> {
        for i in 0..self.compute.len() {
            let lane = &mut self.compute[i];
            if let Some(err) = lane.kick_error.take() { return Err(err); }
            if let Some(kick) = &mut lane.kick {
                match kick.kick(&mut self.transport) {
                    Err(FwError::Memory(apple_agx::AgxMemError::Busy)) => continue,
                    result => result?,
                }
                lane.kick = None;
            }
            let Some(p) = lane.pending else { continue };
            if p.lane.retired(&self.ram, &self.mmio, &self.uat, p.driver_stamp, p.target,
                p.notifier, p.shared_notifier, p.total, p.render)? {
                lane.pending = None;
                lane.recycle();
                self.retired(1 << i)?;
            }
        }
        Ok(())
    }

    /// Submit a trusted offline G1a fill to a live data allocation. The
    /// caller owns the target and establishes its extent and stride.
    pub fn submit_compute(&mut self, class: WorkClass, cdm: &ComputeFillPayload) -> Result<(), FwError> {
        let (low, exec, offset) = Self::compute_arena(class);
        let (program, target) = apple9_compute_fill_parts(cdm, low, exec, offset).map_err(|_| FwError::InvalidState)?;
        let kernel = ComputeKernel::new(program, 1).map_err(|_| FwError::InvalidState)?;
        let tier = self.begin_compute(class)?;
        if target >= EXEC || !self.allocations.contains_key(&target) || self.deferred.iter().any(|d| d.0 == target) {
            return Err(FwError::InvalidGpuVa(target));
        }
        let mut stream = AgxCdmEncoder::new();
        let launch = self.launch(tier, &kernel, vec![target], cdm.global_size, cdm.local_size)?;
        stream.push(launch.stub, cdm.global_size, cdm.local_size, false).map_err(|_| FwError::InvalidState)?;
        self.publish_compute(tier, stream, cdm.global_size, cdm.local_size, u64::MAX).map(|_| ())
    }

    /// Submit one admitted prefix, returning the number accepted. Zero means
    /// yield without publishing. Retain the suffix and renew the budget after
    /// retirement. A kernel larger than the CL ceiling must be tiled upstream.
    pub fn submit_compute_slice(&mut self, class: WorkClass, batch: &[ComputeDispatch<'_>],
        budget: ComputeBudget) -> Result<usize, FwError>
    {
        let start = clock_ns();
        let (count, setup_ns) = budget.prefix(class, batch)?;
        if count == 0 {
            self.ready()?;
            return Ok(0);
        }
        let tier = self.begin_compute(class)?;
        let slice = &batch[..count];
        for d in slice {
            if d.buffers.len() != d.kernel.resources { return Err(FwError::InvalidState); }
            apple9_compute_groups(d.global, d.local).map_err(|_| FwError::InvalidState)?;
            for pages in d.buffers { self.backing(pages)?; }
        }
        let mut stream = AgxCdmEncoder::new();
        for d in slice {
            let roots = d.buffers.iter().map(|p| p.agx_va()).collect();
            let launch = self.launch(tier, d.kernel, roots, d.global, d.local)?;
            stream.push(launch.stub, d.global, d.local, d.depends_on_prior).map_err(|_| FwError::InvalidState)?;
        }
        let accepted = self.publish_compute(tier, stream, slice[0].global, slice[0].local,
            start.saturating_add(setup_ns))?;
        Ok(if accepted { count } else { 0 })
    }

    fn begin_compute(&mut self, class: WorkClass) -> Result<usize, FwError> {
        self.ready()?;
        let tier = usize::from(class.compute_priority());
        if self.compute[tier].pending.is_some() || !self.channels_available(class.compute_priority(), &[2])? {
            return Err(FwError::WorkStillPending);
        }
        let lane = &mut self.compute[tier];
        // A pre-publication rejection may have reserved some launch slots.
        lane.recycle();
        Ok(tier)
    }

    fn launch(&mut self, tier: usize, kernel: &ComputeKernel, roots: Vec<u64>,
        global: [u32; 3], local: [u32; 3]) -> Result<Launch, FwError>
    {
        let groups = apple9_compute_groups(global, local).map_err(|_| FwError::InvalidState)?;
        let program = &kernel.program;
        let lane = &mut self.compute[tier];
        let (uat, ram, arena) = (&mut self.uat, &mut self.ram, &mut self.compute_arena);
        let (entry, shader) = if let Some(&cached) = lane.shaders.get(&program.bytes) {
            cached
        } else {
            let start = arena_offset(tier);
            let block = start + lane.shaders.len() * APPLE9_ENTRY_BLOCK_SIZE;
            let entry = block + APPLE9_ENTRY_CODE_OFFSET;
            if entry > APPLE9_ENTRY_MAX_OFFSET as usize || block + APPLE9_ENTRY_BLOCK_SIZE > (tier + 1) * TIER_BYTES {
                return Err(apple_agx::AgxMemError::OutOfMemory.into());
            }
            grow(uat, ram, EXEC + start as u64, &mut lane.entries_mapped,
                (block + APPLE9_ENTRY_BLOCK_SIZE - start) as u64, UatMapFlags::GPU_SHARED_RO)?;
            let shader = arena.append(uat, ram, &program.finish_with_prefetch_pad(), 0)?;
            let mut bytes = [0; APPLE9_ENTRY_BLOCK_SIZE];
            write_apple9_entry_block(&mut bytes, EXEC + entry as u64, shader, true).map_err(|_| FwError::InvalidState)?;
            uat.write_virtual(ram, Some(COMPUTE_ASID), EXEC + block as u64, &bytes)?;
            lane.shaders.insert(program.bytes.clone(), (entry as u32, shader));
            (entry as u32, shader)
        };
        let key = LaunchKey { entry, publications: program.publication_count, roots };
        let build = |record, roots: &[u64]| build_apple9_compute_launch(EXEC, entry, key.publications, record,
            roots, groups).map_err(|_| FwError::InvalidState);
        let launch = if let Some(mut slot) = lane.available.get_mut(&key).and_then(VecDeque::pop_front) {
            if groups != slot.groups {
                let at = slot.record + APPLE9_COMPUTE_GEOMETRY_GROUPS_OFFSET as u64;
                for (i, n) in groups.into_iter().enumerate() {
                    uat.write_virtual(ram, Some(COMPUTE_ASID), at + i as u64 * 4, &n.to_le_bytes())?;
                }
                slot.groups = groups;
            }
            slot
        } else if let Some(slot) = lane.available.values_mut().find_map(VecDeque::pop_front) {
            // Another binding's retired slot: rewrite its record and stub for this one.
            lane.available.retain(|_, q| !q.is_empty());
            let (bytes, stub) = build(slot.record, &key.roots)?;
            uat.write_virtual(ram, Some(COMPUTE_ASID), slot.record, &bytes)?;
            uat.write_virtual(ram, Some(COMPUTE_ASID), slot.stub, &stub)?;
            Launch { shader, stub: slot.stub, record: slot.record, groups }
        } else {
            let record = BODIES + arena.used;
            let (bytes, mut stub) = build(record, &key.roots)?;
            let room = build(record, &[record; APPLE9_COMPUTE_DIRECT_MAX_RESOURCES])?.1.len();
            stub.resize(room.max(stub.len()), 0);
            arena.append(uat, ram, &bytes, 0)?;
            let stub = arena.append(uat, ram, &stub, APPLE9_PREFETCH_PAD_BYTES as u64)?;
            Launch { shader, stub, record, groups }
        };
        lane.launches.push((key, launch));
        Ok(launch)
    }

    fn publish_compute(&mut self, tier: usize, stream: AgxCdmEncoder,
        global_size: [u32; 3], local_size: [u32; 3], latest_start: u64) -> Result<bool, FwError>
    {
        if self.compute_arena.pool.is_none() {
            // One FList per compute VM (§4.1), distinct from the render VM's.
            self.compute_arena.pool = Some(OperandPool::install(&mut self.uat, &mut self.ram, COMPUTE_ASID,
                OperandLayout::Compute, 0, 16)?);
        }
        let priority = tier as u8;
        let (index, queue, uuids) = tier_queue(QUEUE, priority)?;
        let scratch = COMPUTE_SCRATCH + tier as u64 * 0x4_0000;
        let slot_va = COMPUTE_WORK + tier as u64 * 0x1_0000;
        let base = COMPUTE_PAYLOAD + ((tier as u64) << 32);
        let lane = &mut self.compute[tier];
        let bytes = stream.finish().map_err(|_| FwError::InvalidState)?;
        grow(&mut self.uat, &mut self.ram, base, &mut lane.stream_mapped, bytes.len() as u64, UatMapFlags::GPU_SHARED_RO)?;
        self.uat.write_virtual(&mut self.ram, Some(COMPUTE_ASID), base, &bytes)?;
        // UatMemory allocates zeroed pages. On reuse §4.1 requires a fresh
        // marker page, and ComputeWork::upload clears the aliased save area.
        if lane.scratch_mapped < 0x24000 {
            grow(&mut self.uat, &mut self.ram, scratch, &mut lane.scratch_mapped, 0x24000, UatMapFlags::GPU_SHARED_RW)?;
        } else {
            static ZERO: [u8; UAT_PAGE_SIZE as usize] = [0; UAT_PAGE_SIZE as usize];
            self.uat.write_virtual(&mut self.ram, Some(COMPUTE_ASID), scratch + 0x20000, &ZERO)?;
        }
        // Cold FList installation or new code can consume the deadline
        // allowance. Yield before advancing the pool or publishing a tail.
        if clock_ns() > latest_start { return Ok(false); }
        let pool = self.compute_arena.pool.as_ref().ok_or(FwError::InvalidState)?;
        let sequence = lane.submissions.wrapping_add(1);
        let counter = sequence as u32;
        let work_lane = WorkLane { queue: queue + 2 * 0xc000, counter, stamp: counter.wrapping_mul(0x100),
            event: queue_event(index, 2)?, uuid: uuids[2] };
        let work = ComputeWork { va: slot_va, context: COMPUTE_ASID, lane: work_lane, support: pool.support, scratch,
            event_gen: counter, ordinal: counter, sampler_heap: 0, sampler_count: 0 };
        // The firmware consumes the stream VA and byte count. The other
        // fields describe the first launch, whose code lives separately.
        let first = &lane.launches[0].1;
        let cdm = ComputeFillPayload { cdm_stream_va: base, cdm_stream_size: bytes.len() as u32,
            base_va: base, bytes, usc_va: first.stub, shader_va: first.shader, uniform_va: first.record,
            global_size, local_size };
        work.upload(&self.uat, &mut self.ram, pool, &cdm)?;
        let mut published = publish_work(&mut self.ram, &self.mmio, &self.uat, priority, [None, None, Some(LaneSubmission {
            queue: work_lane.queue, tag: sequence, event: work_lane.event, first_use: lane.submissions == 0,
            items: &[slot_va] })])?;
        lane.pending = Some(PendingWork { lane: published.lanes[2].ok_or(FwError::InvalidState)?,
            driver_stamp: slot_va + 0x4000, target: work_lane.stamp, notifier: slot_va + 0x1400,
            shared_notifier: slot_va + 0x1400, total: 1, render: false });
        lane.submissions = sequence;
        // Publication is the acceptance point. Report subsequent transport
        // failures on the completion path so the caller won't submit twice.
        if let Err(e) = published.kick(&mut self.transport) {
            lane.kick = Some(published);
            if e != FwError::Memory(apple_agx::AgxMemError::Busy) { lane.kick_error = Some(e); }
        }
        Ok(true)
    }
}

pub(super) fn install(uat: &mut UatTableManager, ram: &mut impl UatMemory) -> Result<(), FwError> {
    uat.allocate_buffer(ram, None, COMPUTE_STATS, UAT_PAGE_SIZE, UatMapFlags::FW_PRIV_RW)?;
    uat.allocate_buffer(ram, Some(COMPUTE_ASID), EXEC, UAT_PAGE_SIZE, UatMapFlags::GPU_SHARED_RO)?;
    let mut header = [0; APPLE9_ENTRY_HEADER_SIZE];
    write_apple9_entry_arena_header(&mut header);
    uat.write_virtual(ram, Some(COMPUTE_ASID), EXEC, &header)?;
    for tier in WorkClass::PRIORITIES {
        let va = COMPUTE_WORK + u64::from(tier) * 0x1_0000;
        allocate_work_slot(uat, ram, COMPUTE_ASID, va, false)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{mock::{Peer, TT}, pass, Resources};
    use apple_agx::{apple9::{build_apple9_compute_fill_cdm_at, compute_isa::*, Apple9Float2Op},
        AgxMemError, LinearSurfaceTarget, PixelFormat};
    use makepad_hal::{buffers::CmdView, session::World, types::{pass_load, Pass}};
    use WorkClass::{Background, InteractiveAi, RealtimeAi};

    struct Transport {
        peer: Peer,
        kicks: Vec<u8>,
        blocked: bool,
        sleep_fails: bool,
    }

    impl GfxRtkitTransport for Transport {
        fn start_endpoint(&mut self, ep: u8) -> Result<(), FwError> { self.peer.start_endpoint(ep) }
        fn stop_endpoint(&mut self, ep: u8) -> Result<(), FwError> { self.peer.stop_endpoint(ep) }
        fn set_ap_power(&mut self, state: u16) -> Result<(), FwError> { self.peer.set_ap_power(state) }
        fn set_iop_power(&mut self, state: u16) -> Result<(), FwError> {
            if self.sleep_fails { return Err(FwError::Timeout); }
            self.peer.set_iop_power(state)
        }
        fn recv_ep(&mut self, ep: u8) -> Result<Option<u64>, FwError> { self.peer.recv_ep(ep) }
        fn delay_ms(&mut self, _: u32) {}
        fn send_ep(&mut self, ep: u8, msg: u64) -> Result<(), FwError> {
            for priority in WorkClass::PRIORITIES {
                if ep == EP_DOORBELL && msg == encode_dm_kick(priority, DataMaster::Compute, false) {
                    if self.blocked { return Err(AgxMemError::Busy.into()); }
                    self.kicks.push(priority);
                    return Ok(());
                }
            }
            self.peer.send_ep(ep, msg)
        }
    }

    type Device = AgxDevice<Peer, Peer, Transport>;

    fn boot(peer: &Peer) -> Device {
        let levels = [PerfLevel::default(), PerfLevel { freq_a_mhz:338, freq_b_mhz:618, core_mv:640, sram_mv:700,
            relative_a:35, relative_b:60, index_a:1, index_b:2 }];
        let cfg = BootConfig { revision:0x11, period_ms:4, max_power_mw:10000, base_pstate:1, levels:&levels,
            meta_sw_interrupt:0x3_8101_4248, active_mcc:3, entropy:7, policy:ThermalPolicy::g16_default(4, None) };
        let transport = Transport { peer:peer.clone(), kicks:Vec::new(), blocked:false, sleep_fails:false };
        Device::boot(peer.clone(), peer.clone(), transport, TT, TT + UAT_PAGE_SIZE, &cfg, 2).unwrap()
    }

    fn surface(va: u64) -> LinearSurfaceTarget {
        LinearSurfaceTarget::new(va, 64, 64, 256, PixelFormat::B8G8R8A8Unorm).unwrap()
    }

    fn fill(va: u64, class: WorkClass, color: u32) -> ComputeFillPayload {
        let (low, exec, offset) = Device::compute_arena(class);
        build_apple9_compute_fill_cdm_at(&surface(va), ComputeFillPattern::Solid(color), low, exec, offset).unwrap()
    }

    fn read64(peer: &Peer, va: u64) -> u64 { u64::from_le_bytes(peer.bytes(va, 8).try_into().unwrap()) }
    fn read32(peer: &Peer, va: u64) -> u32 { u32::from_le_bytes(peer.bytes(va, 4).try_into().unwrap()) }

    fn physical(d: &Device, va: u64) -> u64 { d.uat.resolve(&d.ram, Some(COMPUTE_ASID), va).unwrap() }

    // Follow the outer DM entry and the inner queue, independently of pending.
    fn work(p: &Peer, priority: u8) -> u64 {
        let ch = TxChannel::work(priority, 2).unwrap();
        let msg = ch.ring + 24 * u64::from((p.r32(ch.tail) + 255) % 256);
        assert_eq!(read32(p, msg + 16), 2);
        let queue = read64(p, msg + 8);
        let (index, base, _) = tier_queue(QUEUE, priority).unwrap();
        assert_eq!(queue, base + 0x18000);
        assert_eq!(read32(p, queue + 0x30), u32::from(priority));
        let head = read32(p, msg + 20) & 0xffff;
        assert_eq!(read32(p, read64(p, queue) + 0x40), head);
        let item = read64(p, read64(p, queue + 8) + 8 * u64::from((head + LANE_CAPACITY - 1) % LANE_CAPACITY));
        assert_eq!(read32(p, item), 3);
        assert_eq!(read32(p, item + 12), 3);
        assert_eq!(read32(p, item + 0x814), u32::from(queue_event(index, 2).unwrap()));
        assert_eq!(read64(p, item + 0x1024), queue);
        assert_eq!(read32(p, item + 0x1a00), 0x600f_ffff);
        item
    }

    fn retire(p: &mut Peer, priority: u8) {
        let item = work(p, priority);
        let ch = TxChannel::work(priority, 2).unwrap();
        let ptr = read64(p, read64(p, item + 0x1024));
        let head = read32(p, ptr + 0x40);
        let stamp = read32(p, item + 0x810);
        for at in [0x800, 0x808] { p.put(read64(p, item + at), stamp); }
        p.put(read64(p, item + 0x10) + 12, 1);
        p.put(ptr, head);
        p.put(ptr + 0x30, head);
        p.w32(ch.read, p.r32(ch.tail));
        p.w32(ch.done, p.r32(ch.tail));
    }

    fn render(d: &mut Device, va: u64) {
        let mut world = World::new();
        let session = world.open(1);
        let view = CmdView { session, cmds:&[], arena:&[], uniforms:&[], frames:&[], passes:&[], draws:&[], layers:&[] };
        let pass = Pass { load: [pass_load::CLEAR; 5], ..Default::default() };
        let mut recorded = pass::record(&Resources::default(), d, world.session_mut(session).unwrap(),
            &view, &[], &pass, &surface(va), va, false, &mut Vec::new(), 0, 0, None).unwrap();
        assert!(matches!(d.submit(&mut recorded, None, session, 0).unwrap(), Submitted::Stamp(_)));
    }

    #[test]
    fn a_pass_reuses_the_work_slot_and_the_storage_of_the_one_before() {
        let second = |stale: u8| {
            let p = Peer::new();
            let mut d = boot(&p);
            let pages = d.alloc_unified_pages(UAT_PAGE_SIZE).unwrap();
            let storage = |d: &Device| (d.slot_bytes.as_ptr(), d.pass_scratch.storage());
            render(&mut d, pages.agx_va());
            let warm = storage(&d);
            d.slot_bytes.fill(stale);
            render(&mut d, pages.agx_va());
            assert_eq!(storage(&d), warm);
            p.bytes(RENDER_WORK + RENDER_SLOT_BYTES as u64, RENDER_SLOT_BYTES)
        };
        assert!(second(0) == second(0xee), "what the buffer held before reached the GPU");
    }

    #[test]
    fn four_disjoint_entry_windows_fit_the_apple9_target() {
        for tier in 0..4 {
            let at = arena_offset(tier);
            let payload = build_apple9_compute_fill_cdm_at(&surface(DATA), ComputeFillPattern::XyGradient,
                COMPUTE_PAYLOAD, EXEC, at).unwrap();
            assert!(at >= tier * TIER_BYTES + APPLE9_ENTRY_HEADER_SIZE);
            assert!(at + payload.bytes.len() <= (tier + 1) * TIER_BYTES);
            assert!(at + APPLE9_ENTRY_CODE_OFFSET <= 0x007f_ffea);
            assert_eq!(apple9_compute_fill_parts(&payload, COMPUTE_PAYLOAD, EXEC, at).unwrap().1, DATA);
        }
    }

    #[test]
    fn fill_retries_doorbell_and_reuses_only_retired_storage() {
        let mut p = Peer::new();
        let mut d = boot(&p);
        let pages = d.alloc_unified_pages(UAT_PAGE_SIZE).unwrap();
        let cdm = fill(pages.agx_va(), Background, 42);
        let mut bad = cdm.clone();
        bad.cdm_stream_va += 4;
        assert_eq!(d.submit_compute(Background, &bad), Err(FwError::InvalidState));
        d.transport.blocked = true;
        d.submit_compute(Background, &cdm).unwrap();
        assert!(d.transport.kicks.is_empty());
        assert_eq!(d.submit_compute(InteractiveAi, &cdm), Err(FwError::WorkStillPending));
        d.transport.blocked = false;
        assert!(!d.compute_retired(Background).unwrap());
        assert_eq!(d.transport.kicks, [3]);
        let item = work(&p, 3);
        let alias = read64(&p, item + 0x798);
        assert_eq!(physical(&d, alias), d.uat.resolve(&p, Some(0), alias).unwrap());
        let scratch = read64(&p, item + 0x1188);
        let marker = read64(&p, item + 0x1178);
        for va in [scratch, marker, alias] { p.write_u32(physical(&d, va), 123).unwrap(); }
        let slot = d.compute[3].launches[0].1;
        assert_eq!(p.read_u64(physical(&d, slot.record + 8)).unwrap(), pages.agx_va());
        // Six literals, then allocation, then the 24-bit target in the stub.
        let mut target = [0; 10];
        p.read_bytes(physical(&d, slot.stub + 56), &mut target).unwrap();
        assert_eq!(&target[..2], &[0x77, 1]);
        let encoded = u32::from_le_bytes([target[2], target[3], target[4], 0]);
        let entry = arena_offset(3) + APPLE9_ENTRY_CODE_OFFSET;
        assert_eq!(encoded, 2 * entry as u32 + 0x2a);
        let mut branch = [0; 10];
        p.read_bytes(physical(&d, EXEC + entry as u64), &mut branch).unwrap();
        let displacement = (slot.shader - EXEC - entry as u64) as i64;
        assert_eq!(branch, apple_agx::apple9::isa::encode_branch(true, displacement, 0).unwrap());
        physical(&d, slot.stub + 2047);
        let used = d.compute_arena.used;
        retire(&mut p, 3);
        assert!(d.compute_retired(Background).unwrap());
        d.submit_compute(Background, &cdm).unwrap();
        assert_eq!(used, d.compute_arena.used);
        assert_eq!(p.read_u32(physical(&d, scratch)).unwrap(), 123);
        for va in [marker, alias] { assert_eq!(p.read_u32(physical(&d, va)).unwrap(), 0); }
        retire(&mut p, 3);
        d.submit_compute(Background, &fill(pages.agx_va(), Background, 43)).unwrap();
        assert!(d.compute_arena.used > used);
        drop(pages);
        assert_eq!(d.shutdown(), Err(FwError::WorkStillPending));
        retire(&mut p, 3);
        d.shutdown().unwrap();
        assert_eq!(p.live_pages(), 0);
    }

    fn vector_add() -> ComputeKernel {
        use ComputeInstruction::*;
        let addr = |i| DeviceAddress { base: DeviceBase::Uniform(i), index: 0, index_shift: 2, byte_offset: 0 };
        let format = DeviceFormat::new(32, 1).unwrap();
        let last = |reg| Source { reg, live: false };
        let mut bytes = Vec::new();
        for op in [
            ReadId { dst: 0, id: ComputeId::GlobalX, slot: 1 },
            Load { dst: 1, address: addr(1), format, index_live: true, slot: 1, has_next: true, wait_mask: 1 },
            Load { dst: 2, address: addr(2), format, index_live: true, slot: 1, has_next: false, wait_mask: 0 },
            Float { op: Apple9Float2Op::Fadd, dst: 3, a: last(1), b: last(2), wait_slot: 1 },
            Store { data: 3, address: addr(3), format, release_index: true, wait_mask: 0 },
            DeviceFence { wait_mask: 0 }, Stop,
        ] { op.push(&mut bytes).unwrap(); }
        ComputeKernel::new(Apple9Program { bytes, publication_count: 0 }, 3).unwrap()
    }

    #[test]
    fn a_thousand_unique_bindings_reuse_retired_launch_slots() {
        let mut p = Peer::new();
        let mut d = boot(&p);
        let buffers: Vec<_> = (0..40).map(|_| d.alloc_unified_pages(1024).unwrap()).collect();
        let kernel = vector_add();
        let budget = ComputeBudget { recommended_ns: 2_000_000, slack_ns: u64::MAX };
        let pairs = (0..40).flat_map(|i| (0..40).filter(move |&j| j != i).map(move |j| (i, j))).take(1000);
        let mut warm = None;
        for (n, (i, j)) in pairs.enumerate() {
            let bound = [&buffers[i], &buffers[j], &buffers[i]];
            let dispatch = ComputeDispatch { kernel:&kernel, buffers:&bound, global:[256,1,1], local:[32,1,1],
                depends_on_prior:false, estimated_ns:40_000 };
            assert_eq!(d.submit_compute_slice(Background, &[dispatch], budget), Ok(1));
            let slot = d.compute[3].launches[0].1;
            assert_eq!(p.read_u64(physical(&d, slot.record + 16)).unwrap(), buffers[j].agx_va(), "binding {n}");
            retire(&mut p, 3);
            d.ready().unwrap();
            let footprint = (d.compute_arena.used, d.compute_arena.mapped, p.live_pages());
            assert_eq!(*warm.get_or_insert(footprint), footprint, "growth after {n} unique bindings");
        }
        drop(buffers);
        d.shutdown().unwrap();
        assert_eq!(p.live_pages(), 0);
    }

    #[test]
    fn one_kick_for_sixteen_launches_then_readmit_each_low_slice() {
        let mut p = Peer::new();
        let mut d = boot(&p);
        let a = d.alloc_unified_pages(1024).unwrap();
        let b = d.alloc_unified_pages(1024).unwrap();
        let kernel = vector_add();
        let dispatch = ComputeDispatch { kernel:&kernel, buffers:&[&a, &b, &a],
            global:[256,1,1], local:[32,1,1], depends_on_prior:true, estimated_ns:40_000 };
        let batch = [dispatch; 16];
        let guarded = ComputeBudget::before_deadline(2_000_000, 1_660_000, 1_500_000, 70_000);
        assert_eq!(guarded.prefix(InteractiveAi, &batch), Ok((2, 10_000)));
        let expired = ComputeBudget::before_deadline(2_000_000, 1_500_000, 1_500_000, 1);
        assert_eq!(expired.prefix(InteractiveAi, &batch), Ok((0, 0)));
        let budget = ComputeBudget { recommended_ns: 2_000_000, slack_ns: u64::MAX };
        assert_eq!(d.submit_compute_slice(Background, &batch, budget), Ok(16));
        assert_eq!(d.transport.kicks, [3]);
        let item = work(&p, 3);
        let start = (u64::from(read32(&p, item + 0x1a04) & 0xff) << 32) | u64::from(read32(&p, item + 0x1a08));
        assert_eq!(read64(&p, item + 0x7a0), start + 16 * 40 + 15 * 4 + 4);
        let word = |at| p.read_u32(physical(&d, at)).unwrap();
        for i in 0..16 {
            let at = start + i * 44;
            assert_eq!(word(at), 0x0088_0000);
            let launch = (u64::from(word(at + 12) & 0xff) << 40) | (u64::from(word(at + 8)) << 6);
            let slot = d.compute[3].launches[i as usize].1;
            assert_eq!(launch, slot.stub);
            for (j, root) in [a.agx_va(), b.agx_va(), a.agx_va()].into_iter().enumerate() {
                assert_eq!(p.read_u64(physical(&d, slot.record + 8 + 8 * j as u64)).unwrap(), root);
            }
            assert_eq!(word(slot.record + 0xc0), 8);
            assert_eq!(word(at + 40), if i < 15 { 0x600f_ffff } else { 0x4000_0000 });
        }
        assert_eq!(word(start + 16 * 44), 0);
        assert_eq!(d.compute[3].shaders.len(), 1);
        let (_, &(_, body)) = d.compute[3].shaders.iter().next().unwrap();
        let mut code = vec![0; kernel.program.bytes.len()];
        p.read_bytes(physical(&d, body), &mut code).unwrap();
        assert_eq!(code, kernel.program.bytes);
        let used = d.compute_arena.used;
        retire(&mut p, 3);
        let limited = [ComputeDispatch { estimated_ns: 250_000, ..dispatch }; 8];
        assert_eq!(d.submit_compute_slice(Background, &limited, ComputeBudget { slack_ns:1, ..budget }), Ok(0));
        assert_eq!(d.submit_compute_slice(Background, &limited, budget), Ok(3));
        assert_eq!(d.submit_compute_slice(Background, &limited[3..], budget), Err(FwError::WorkStillPending));
        retire(&mut p, 3);
        assert_eq!(d.submit_compute_slice(Background, &limited[3..], ComputeBudget { recommended_ns:500_000, ..budget }), Ok(2));
        retire(&mut p, 3);
        assert_eq!(d.submit_compute_slice(Background, &limited[5..], budget), Ok(3));
        retire(&mut p, 3);
        assert_eq!(used, d.compute_arena.used);
        assert_eq!(d.transport.kicks.len(), 4);
        d.shutdown().unwrap();
        assert_eq!(p.live_pages(), 0);
    }

    #[test]
    fn client_roots_share_frames_but_isolate_render_and_compute_work() {
        let mut p = Peer::new();
        let mut d = boot(&p);
        assert_ne!(p.read_u64(TT + 32).unwrap() & UAT_PA_ADDR_MASK, p.read_u64(TT + 48).unwrap() & UAT_PA_ADDR_MASK);
        let pages = d.alloc_unified_pages(UAT_PAGE_SIZE + 1).unwrap();
        let va = pages.agx_va();
        let clone = pages.clone();
        let frames = d.with_unified_pages(&pages, |export| {
            assert_eq!(export.agx_va, va);
            assert_eq!(export.phys_pages.len(), 2);
            assert_eq!(export.bytes, UAT_PAGE_SIZE + 1);
            export.phys_pages.to_vec()
        }).unwrap();
        for (i, &pa) in frames.iter().enumerate() {
            let at = va + i as u64 * UAT_PAGE_SIZE;
            for slot in [2,3] {
                assert_eq!(d.uat.translate(&p, slot, at).unwrap().pte,
                    encode_l3_pte(pa, VaSpace::Ttbr0, UatMapFlags::GPU_SHARED_RW).unwrap());
            }
        }
        let color = d.reserve(UAT_PAGE_SIZE, Space::Data).unwrap();
        let other = d.reserve(UAT_PAGE_SIZE, Space::Data).unwrap();
        render(&mut d, color.va);
        d.submit_compute(Background, &fill(va, Background, 42)).unwrap();
        d.submit_compute(RealtimeAi, &fill(other.va, RealtimeAi, 24)).unwrap();
        assert_eq!(d.transport.kicks, [3, 2]);
        assert_eq!(p.kicks(), 1);
        assert_eq!(d.with_unified_pages(&pages, |_| ()), Err(FwError::WorkStillPending));
        assert!(d.uat.resolve(&p, Some(3), COMMANDS).is_err());
        assert!(d.uat.resolve(&p, Some(2), COMPUTE_DIRECTORY).is_err());
        assert_ne!(d.uat.resolve(&p, Some(2), EXEC).unwrap(), physical(&d, EXEC));
        assert_eq!(p.read_u32(physical(&d, EXEC)).unwrap(), APPLE9_ENTRY_HEADER_SIZE as u32);
        let support = read64(&p, work(&p, 3) + 0x86a);
        assert_ne!(support, d.pool.support);
        assert_ne!(read64(&p, work(&p, 2) + 0x798), read64(&p, work(&p, 3) + 0x798));
        drop(pages);
        d.release_resource(color.va).unwrap();
        d.ready().unwrap();
        assert_eq!(d.deferred.len(), 1);
        drop(clone);
        d.ready().unwrap();
        assert_eq!(d.deferred.len(), 2);
        let later = d.reserve(UAT_PAGE_SIZE, Space::Data).unwrap();
        assert!(later.va >= other.va + other.size);
        p.retire(1);
        assert!(d.ready().unwrap());
        retire(&mut p, 2);
        assert!(d.compute_retired(RealtimeAi).unwrap());
        assert_eq!(physical(&d, va), frames[0]);
        d.submit_compute(RealtimeAi, &fill(later.va, RealtimeAi, 88)).unwrap();
        retire(&mut p, 3);
        let driver = read64(&p, work(&p, 3) + 0x800);
        p.put(driver, 0);
        assert!(!d.compute_retired(Background).unwrap());
        assert_eq!(physical(&d, va), frames[0]);
        p.put(driver, 0x100);
        assert!(d.compute_retired(Background).unwrap());
        assert!(!d.compute_retired(RealtimeAi).unwrap());
        for slot in [2, 3] {
            for at in [va, va + UAT_PAGE_SIZE, color.va] {
                assert_eq!(d.uat.resolve(&p, Some(slot), at), Err(UatError::NotMapped(at)));
            }
        }
        assert!(p.read_u32(frames[0]).is_err());
        assert_eq!(d.reserve(UAT_PAGE_SIZE, Space::Data).unwrap().va, va);
        retire(&mut p, 2);
        d.shutdown().unwrap();
        assert_eq!(p.live_pages(), 0);
    }

    #[test]
    fn failed_second_root_rolls_back_the_whole_data_allocation() {
        let p = Peer::new();
        let mut d = boot(&p);
        let conflict = DATA + UAT_PAGE_SIZE;
        let existing = d.ram.alloc_page_16k().unwrap();
        d.uat.map_range(&mut d.ram, COMPUTE_ASID, conflict, existing, UAT_PAGE_SIZE,
            UatMapFlags::GPU_SHARED_RW).unwrap();
        assert!(d.alloc_unified_pages(2 * UAT_PAGE_SIZE).is_err());
        assert_eq!(physical(&d, conflict), existing);
        assert!(d.allocations.is_empty());
        for at in [DATA, conflict] { assert!(d.uat.resolve(&p, Some(ASID), at).is_err()); }
        assert!(d.uat.resolve(&p, Some(COMPUTE_ASID), DATA).is_err());
        d.uat.unmap_range(&mut d.ram, COMPUTE_ASID, conflict, UAT_PAGE_SIZE).unwrap();
        d.ram.free_page_16k(existing).unwrap();
        assert_eq!(d.alloc_unified_pages(2 * UAT_PAGE_SIZE).unwrap().agx_va(), DATA);
        d.shutdown().unwrap();
        assert_eq!(p.live_pages(), 0);
    }

    #[test]
    fn worker_free_during_compute_keeps_the_va_and_the_device_alive() {
        use crate::{AgxScanoutTarget, Command, Core};
        struct Display([AgxFramebuffer; 2]);
        impl AgxScanoutTarget for Display {
            fn buffers(&self) -> &[AgxFramebuffer] { &self.0 }
            fn acquire(&mut self) -> Result<Option<usize>, String> { Ok(None) }
            fn present(&mut self, _: usize) -> Result<(), String> { unreachable!() }
            fn release(&mut self, _: usize) { unreachable!() }
        }
        let display = Display(std::array::from_fn(|i| AgxFramebuffer {
            pa: 0x8000_0000 + i as u64 * UAT_PAGE_SIZE, gpu_va: DATA + i as u64 * UAT_PAGE_SIZE,
            width: 64, height: 64, stride: 256, format: PixelFormat::B8G8R8A8Unorm,
        }));
        let mut p = Peer::new();
        let mut core = Core::new(boot(&p), display).unwrap();
        let a = core.reserve(UAT_PAGE_SIZE, Space::Data).unwrap();
        assert_eq!(a.va, DATA + 2 * UAT_PAGE_SIZE);
        core.device.submit_compute(Background, &fill(a.va, Background, 7)).unwrap();
        let pa = physical(&core.device, a.va);
        core.commands.push(false, Command::Free(a));
        core.service();
        assert!(core.fault.is_none() && core.done.is_empty());
        assert_eq!(physical(&core.device, a.va), pa);
        assert_ne!(core.reserve(UAT_PAGE_SIZE, Space::Data).unwrap().va, a.va);
        retire(&mut p, 3);
        core.service();
        assert!(core.fault.is_none() && core.done.is_empty());
        assert_eq!(core.reserve(UAT_PAGE_SIZE, Space::Data).unwrap().va, a.va);
        assert_ne!(physical(&core.device, a.va), pa);
        core.before_exit();
        assert_eq!(p.live_pages(), 0);
    }

    #[test]
    fn rejected_slice_leaves_no_tail_and_multi_page_stream_reuses_its_slots() {
        let mut p = Peer::new();
        let mut d = boot(&p);
        let kernel = vector_add();
        let pages = d.alloc_unified_pages(1024).unwrap();
        let dispatch = ComputeDispatch { kernel:&kernel, buffers:&[&pages, &pages, &pages],
            global:[256,1,1], local:[32,1,1], depends_on_prior:true, estimated_ns:1_000 };
        let budget = ComputeBudget { recommended_ns:2_000_000, slack_ns:u64::MAX };
        let bad = ComputeDispatch { local:[1025,1,1], ..dispatch };
        assert_eq!(d.submit_compute_slice(InteractiveAi, &[dispatch, bad], budget), Err(FwError::InvalidState));
        let oversized = ComputeDispatch { estimated_ns:1_500_001, ..dispatch };
        assert_eq!(d.submit_compute_slice(InteractiveAi, &[oversized], budget), Err(FwError::InvalidState));
        let ch = TxChannel::work(3, 2).unwrap();
        assert_eq!(p.r32(ch.tail), 0);
        assert_eq!(d.compute_arena.used, 0);
        assert!(d.transport.kicks.is_empty());
        let batch = [dispatch; 500];
        assert_eq!(d.submit_compute_slice(InteractiveAi, &batch, budget), Ok(500));
        assert_eq!(d.transport.kicks, [3]);
        assert_eq!(d.compute[3].stream_mapped, 2 * UAT_PAGE_SIZE);
        let last = read64(&p, work(&p, 3) + 0x7a0);
        assert_eq!(p.read_u32(physical(&d, last - 4)).unwrap(), 0x4000_0000);
        assert_eq!(p.read_u32(physical(&d, last)).unwrap(), 0);
        let used = d.compute_arena.used;
        retire(&mut p, 3);
        let smaller = ComputeDispatch { global:[128,1,1], ..dispatch };
        assert_eq!(d.submit_compute_slice(InteractiveAi, &[smaller], budget), Ok(1));
        assert_eq!(d.compute_arena.used, used);
        let record = d.compute[3].launches[0].1.record;
        assert_eq!(p.read_u32(physical(&d, record + 0xc0)).unwrap(), 4);
        retire(&mut p, 3);
        d.shutdown().unwrap();
        assert_eq!(p.live_pages(), 0);
    }

    #[test]
    fn fault_and_timeout_quarantine_until_power_ack_then_reboot_cleanly() {
        for kind in [0, 4] {
            let mut p = Peer::new();
            let mut d = boot(&p);
            let pages = d.alloc_unified_pages(UAT_PAGE_SIZE).unwrap();
            let va = pages.agx_va();
            let fill = fill(va, Background, 19);
            d.submit_compute(Background, &fill).unwrap();
            let pa = physical(&d, va);
            p.put(EVENT_RING, kind);
            p.put(EVENT_STATE + 0x20, 1);
            let err = d.compute_retired(Background).unwrap_err();
            if kind == 4 { assert_eq!(err, FwError::GpuTimeout); }
            else { assert!(matches!(err, FwError::GpuFault(_))); }
            assert_eq!(d.submit_compute(Background, &fill), Err(FwError::InvalidState));
            d.transport.sleep_fails = true;
            assert_eq!(d.shutdown(), Err(FwError::Timeout));
            assert_eq!(physical(&d, va), pa);
            d.transport.sleep_fails = false;
            d.shutdown().unwrap();
            assert_eq!(p.live_pages(), 0);
            let mut next = boot(&p);
            let replacement = next.alloc_unified_pages(UAT_PAGE_SIZE).unwrap();
            assert_eq!(replacement.agx_va(), va);
            assert_eq!(next.with_unified_pages(&pages, |_| ()), Err(FwError::InvalidGpuVa(va)));
            next.submit_compute(Background, &fill).unwrap();
            retire(&mut p, 3);
            assert!(next.compute_retired(Background).unwrap());
            drop(replacement);
            next.ready().unwrap();
            assert_eq!(next.uat.resolve(&p, Some(3), va), Err(UatError::NotMapped(va)));
            next.shutdown().unwrap();
            assert_eq!(p.live_pages(), 0);
        }
    }
}
