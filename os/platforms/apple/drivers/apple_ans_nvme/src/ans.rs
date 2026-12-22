//! ANS2/ANS3 controller, linear queues and independent Store and Home block devices.
//!
//! A linear submission queue has no order: a command goes into the entry of its tag, the
//! doorbell takes the tag, and completions name it (`cid`) in whatever order the device
//! finishes. A tag is used again only after its completion was taken, its TCB zeroed and the
//! NVMMU confirmed the invalidation.
//!
//! `NVMMU_TCB_INVAL` and its status name a tag but no queue, so admin and I/O commands are
//! never in flight together: admin commands run one at a time while the I/O queue is empty.

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::cell::Cell;
use makepad_os_core::drv::{Clock, DmaAlloc, DmaMem};
use makepad_os_core::gpt::{self, GptRefusal, LbaRead, NsGeometry, WriteWindow};
use makepad_os_core::hal::HalError;
use makepad_os_core::nvme::{self, reg, slots_of, Cap, IdentifyNamespace, Sqe, CC_EN, CC_IOCQES, CC_IOSQES, CQE_LEN, CSTS_RDY, PAGE_SIZE, SQE_LEN};
use makepad_os_core::safe_hw::poll_bounded;
use makepad_os_core::store::{BlockDevice, STORE_BLOCK_SIZE};

use crate::io::{alloc_pages, Cq, Io, IoPort, Op, Partition, Shared, Volume, SLOTS, SLOT_BYTES};
use crate::mmio::MmioBus;
use crate::regs::*;

/// How long the firmware may take to report it booted, and the controller to change state.
pub const BOOT_TIMEOUT_NS: u64 = 2_000_000_000;
/// Minimum LBA permitted for any verified MakepadOS store write (protects MBR + primary GPT).
pub const MIN_STORE_FIRST_LBA: u64 = gpt::MIN_STORE_FIRST_LBA;
/// Looks at a condition before the first pause: a TCB is usually invalidated by then.
const FAST_LOOKS: usize = 16;
const MIN_PAUSE_NS: u64 = 1_000;
const MAX_PAUSE_NS: u64 = 100_000;
/// How often a wait serves the coprocessor's mailbox and looks for a dead controller.
const PUMP_NS: u64 = 100_000;
/// How long the fatal path lets commands in flight finish before it resets the controller.
const FATAL_DRAIN_NS: u64 = 250_000_000;
/// Create I/O Completion Queue, dword 11: physically contiguous, interrupts enabled (vector 0).
const CQ_CONTIGUOUS: u32 = 1 << 0;
const CQ_INTERRUPTS: u32 = 1 << 1;
/// The probe reads the GPT in pieces of two pages, which need no PRP list.
const PROBE_BYTES: usize = 2 * PAGE_SIZE;
const NSID: u32 = 1;

/// Controller generation (M1/M2 ANS2 vs M4/t8132 ANS3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AnsGen {
    Ans2,
    Ans3,
}

/// Hardware-command-layer write policy enforced unconditionally inside [`AnsNvme::exec`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WritePolicy {
    /// Strict read-only mode: every `Write`, `Flush`, and mutating opcode is unconditionally
    /// rejected before any SQE, TCB, or doorbell is touched, even if a store partition exists.
    ReadOnly,
    /// Store commands require the verified Store window. The separate Home
    /// device also requires this policy and its own verified window.
    StorePartitionOnly,
}

/// Controller configuration for [`AnsNvme::start_with_config`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AnsConfig {
    pub gen: AnsGen,
    pub write_policy: WritePolicy,
    pub nvme_tl_wa: bool,
    /// The board has a handler for the completion interrupt.
    pub irq: bool,
}

impl AnsConfig {
    pub const fn ans2() -> Self {
        Self { gen: AnsGen::Ans2, write_policy: WritePolicy::StorePartitionOnly, nvme_tl_wa: false, irq: false }
    }

    pub const fn ans3(write_policy: WritePolicy) -> Self {
        Self { gen: AnsGen::Ans3, write_policy, nvme_tl_wa: false, irq: false }
    }
}

/// The ANS coprocessor's firmware. The kernel binds it to `apple_rtkit` (`Rtkit::boot` and
/// `quiesce`/`set_iop_power(PWR_SLEEP)`) on the ANS mailbox.
pub trait Coprocessor {
    fn boot(&mut self) -> Result<(), HalError>;
    fn shutdown(&mut self) -> Result<(), HalError>;
    /// Drains coprocessor system endpoints (syslog/ioreport) during controller waits so the I2A
    /// mailbox FIFO never stalls.
    fn poll(&mut self) {}
    /// Progress of a successful I/O command, including a chunk of a large transfer.
    fn io_completed(&mut self) {}
}

fn w64_lo_hi(mmio: &impl MmioBus, off: u32, v: u64) {
    mmio.w32(off, v as u32);
    mmio.w32(off + 4, (v >> 32) as u32);
}

/// Waits for `cond`: a few looks at once, then pauses of an eighth of the time already waited,
/// so a short wait ends within microseconds of the event and a long one costs little.
fn poll_coproc(
    clock: &impl Clock,
    timeout_ns: u64,
    coproc: &mut impl Coprocessor,
    cond: impl Fn() -> bool,
) -> Result<(), HalError> {
    for _ in 0..FAST_LOOKS {
        if cond() {
            return Ok(());
        }
        core::hint::spin_loop();
    }
    let start = clock.now_ns();
    let waited = || clock.now_ns().wrapping_sub(start);
    let pump_at = Cell::new(0);
    let iters = u32::try_from(timeout_ns.div_ceil(MIN_PAUSE_NS)).unwrap_or(u32::MAX);
    poll_bounded(
        || clock.now_ns(), timeout_ns, iters,
        || {
            if waited() >= pump_at.get() {
                coproc.poll();
                pump_at.set(waited() + PUMP_NS);
            }
            Ok(cond().then_some(()))
        },
        || clock.wait((waited() / 8).clamp(MIN_PAUSE_NS, MAX_PAUSE_NS)),
    ).map_err(|_| HalError::Io)
}

fn disable(mmio: &impl MmioBus, clock: &impl Clock, timeout_ns: u64, coproc: &mut impl Coprocessor) -> Result<(), HalError> {
    let cc = mmio.r32(reg::CC);
    if cc & CC_EN != 0 {
        mmio.w32(reg::CC, cc & !CC_EN);
    }
    poll_coproc(clock, timeout_ns, coproc, || mmio.r32(reg::CSTS) & CSTS_RDY == 0)
}

/// What the driver may do to the disk.
#[derive(Debug)]
pub enum Access {
    /// Blocks of the Store device are numbered inside this partition only.
    Store(WriteWindow),
    /// Not a MakepadOS disk (macOS / APFS, another GPT, no GPT): the whole namespace reads,
    /// nothing writes.
    ReadOnly(GptRefusal),
}

/// Hard command-layer allowlist and LBA-containment check enforced before any SQE, TCB, or
/// doorbell is written.
pub fn validate_exec_command(
    io_queue: bool,
    sqe: &Sqe,
    bytes: u32,
    to_device: bool,
    access: &Access,
    write_policy: WritePolicy,
) -> Result<(), HalError> {
    let window = match access { Access::Store(w) => Some(w), Access::ReadOnly(_) => None };
    validate_command(io_queue, sqe, bytes, to_device, window, write_policy)
}

fn validate_command(
    io_queue: bool, sqe: &Sqe, bytes: u32, to_device: bool,
    window: Option<&WriteWindow>, write_policy: WritePolicy,
) -> Result<(), HalError> {
    let opcode = sqe.opcode();
    if !io_queue {
        if to_device {
            return Err(HalError::Unsupported);
        }
        return match opcode {
            // Standard read-only & queue-setup Admin opcodes only.
            0x00 | 0x01 | 0x02 | 0x04 | 0x05 | 0x06 | 0x0a => Ok(()),
            _ => Err(HalError::Unsupported),
        };
    }

    match opcode {
        nvme::NVM_READ => {
            if to_device || sqe.nsid != NSID || bytes == 0 {
                return Err(HalError::Unsupported);
            }
            let slba = u64::from(sqe.cdw10[0]) | (u64::from(sqe.cdw10[1]) << 32);
            let nlb = (sqe.cdw10[2] & 0xffff) + 1;
            if slba.checked_add(u64::from(nlb)).is_none() {
                return Err(HalError::Unsupported);
            }
            if let Some(w) = window {
                if sqe.nsid != w.nsid() || !w.contains(slba, nlb) || u64::from(nlb) << w.lba_shift() != u64::from(bytes) {
                    return Err(HalError::Unsupported);
                }
            }
            Ok(())
        }
        nvme::NVM_WRITE => {
            if write_policy != WritePolicy::StorePartitionOnly || !to_device || bytes == 0 {
                return Err(HalError::Unsupported);
            }
            let Some(w) = window else {
                return Err(HalError::Unsupported);
            };
            if w.first_lba() < MIN_STORE_FIRST_LBA
                || w.nsid() == 0
                || w.nsid() == 0xffff_ffff
                || sqe.nsid != w.nsid()
            {
                return Err(HalError::Unsupported);
            }
            let slba = u64::from(sqe.cdw10[0]) | (u64::from(sqe.cdw10[1]) << 32);
            let nlb = (sqe.cdw10[2] & 0xffff) + 1;
            let Some(end_lba) = slba.checked_add(u64::from(nlb)) else {
                return Err(HalError::Unsupported);
            };
            if slba < w.first_lba() || end_lba - 1 > w.last_lba() || !w.contains(slba, nlb) {
                return Err(HalError::Unsupported);
            }
            let expected = u64::from(nlb).checked_shl(u32::from(w.lba_shift()));
            if expected != Some(u64::from(bytes)) {
                return Err(HalError::Unsupported);
            }
            Ok(())
        }
        nvme::NVM_FLUSH => {
            if write_policy != WritePolicy::StorePartitionOnly || to_device || bytes != 0 {
                return Err(HalError::Unsupported);
            }
            let Some(w) = window else {
                return Err(HalError::Unsupported);
            };
            if w.first_lba() < MIN_STORE_FIRST_LBA
                || w.nsid() == 0
                || w.nsid() == 0xffff_ffff
                || sqe.nsid != w.nsid()
            {
                return Err(HalError::Unsupported);
            }
            Ok(())
        }
        _ => Err(HalError::Unsupported),
    }
}

struct Queue<B: DmaMem> {
    qid: u16,
    sq: B,
    cq: Arc<Cq<B>>,
    tcb: B,
    doorbell: u32,
    /// Tags in flight. After a failure those whose TCB the reset has to invalidate.
    busy: u64,
}

impl<B: DmaMem> Queue<B> {
    fn new(qid: u16, sq: B, cq: Arc<Cq<B>>, tcb: B, doorbell: u32) -> Self {
        Self { qid, sq, cq, tcb, doorbell, busy: 0 }
    }

    /// The controller has acknowledged CC.EN=0. Discard even late completions from its old queues.
    fn reset(&mut self) {
        for slot in 0..usize::from(QUEUE_DEPTH) {
            self.sq.write(slot * SQE_LEN, &[0; SQE_LEN]);
            self.tcb.write(slot * TCB_LEN, &[0; TCB_LEN]);
        }
        self.cq.reset();
    }
}

fn sqe_bytes(sqe: &Sqe) -> [u8; SQE_LEN] {
    let mut out = [0; SQE_LEN];
    out[0..4].copy_from_slice(&sqe.cdw0.to_le_bytes());
    out[4..8].copy_from_slice(&sqe.nsid.to_le_bytes());
    for (field, v) in out[8..40].chunks_exact_mut(8).zip([sqe.rsvd, sqe.mptr, sqe.prp1, sqe.prp2]) {
        field.copy_from_slice(&v.to_le_bytes());
    }
    for (field, v) in out[40..].chunks_exact_mut(4).zip(sqe.cdw10) {
        field.copy_from_slice(&v.to_le_bytes());
    }
    out
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Prepared,
    Booting,
    Configuring,
    Online,
    /// A command got no valid answer. The controller may still reach the pages of every tag in
    /// `busy` and takes no command until it was reset.
    Lost,
    Stopping,
    Stopped,
}

pub struct AnsNvme<M: MmioBus, A: DmaAlloc, C: Clock, P: Coprocessor> {
    mmio: M,
    queue_bar: Option<M>,
    dma: A,
    clock: C,
    coproc: P,
    config: AnsConfig,
    state: State,
    admin: Queue<A::Buf>,
    io: Queue<A::Buf>,
    shared: Arc<Shared<A::Buf>>,
    /// Identify data and the GPT, read while no other command is in flight.
    probe: A::Buf,
    /// The GPT examiner's workspace: a reset on the fatal path must not allocate.
    scratch: Vec<u8>,
    /// When each I/O tag was submitted.
    sent_ns: [u64; SLOTS],
    pumped_ns: u64,
    interrupts: bool,
    dstrd: u8,
    timeout_ns: u64,
    controller_nn: u32,
    controller_mdts: u8,
    lba_count: u64,
    lba_shift: u8,
    xfer_bytes: usize,
    access: Access,
    home: Option<WriteWindow>,
    predecessor: Option<gpt::GptEntry>,
}

impl<M: MmioBus, A: DmaAlloc, C: Clock, P: Coprocessor> AnsNvme<M, A, C, P> {
    /// Boots an ANS2 coprocessor, brings the controller up with linear queues, identifies
    /// namespace 1 and examines its GPT to decide [`Access`].
    pub fn start(mmio: M, dma: A, clock: C, coproc: P) -> Result<Self, HalError> {
        Self::start_with_config(mmio, None, dma, clock, coproc, AnsConfig::ans2())
    }

    /// Boots an ANS2 or ANS3 controller with explicit generation, optional separate `queue_bar`
    /// (`nvme-secure-bar`), and hardware-command-layer [`WritePolicy`].
    pub fn start_with_config(
        mmio: M,
        queue_bar: Option<M>,
        dma: A,
        clock: C,
        coproc: P,
        config: AnsConfig,
    ) -> Result<Self, HalError> {
        let mut ans = Self::prepare(mmio, queue_bar, dma, clock, coproc, config)?;
        if let Err(e) = ans.initialize() {
            ans.release()?;
            return Err(e);
        }
        Ok(ans)
    }

    /// Reserve all queues before starting the coprocessor. A board that manages a separate DMA
    /// allowlist can keep the driver through an initialization failure for diagnostics and shutdown.
    pub fn prepare(
        mmio: M,
        queue_bar: Option<M>,
        mut dma: A,
        clock: C,
        coproc: P,
        config: AnsConfig,
    ) -> Result<Self, HalError> {
        let entries = usize::from(QUEUE_DEPTH);
        let (sq, cq, tcb) = (entries * SQE_LEN, entries * CQE_LEN, entries * TCB_LEN);
        let mut scratch = Vec::new();
        scratch.try_reserve_exact(2 * STORE_BLOCK_SIZE).map_err(|_| HalError::OutOfMemory)?;
        let sizes = [sq, cq, tcb, sq, cq, tcb, PROBE_BYTES];
        let mut buffers = [const { None }; 7];
        for (i, bytes) in sizes.into_iter().enumerate() {
            match alloc_pages(&mut dma, bytes) {
                Ok(buf) => buffers[i] = Some(buf),
                Err(e) => {
                    buffers.into_iter().flatten().for_each(|buf| dma.free(buf));
                    return Err(e);
                }
            }
        }
        let [asq, acq, atcb, iosq, iocq, iotcb, probe] = buffers.map(Option::unwrap);
        let iocq = Arc::new(Cq::new(iocq));
        let shared = match Shared::alloc(&mut dma, iocq.clone()) {
            Ok(shared) => Arc::new(shared),
            Err(e) => {
                let iocq = Arc::into_inner(iocq).map(|cq| cq.mem);
                [asq, acq, atcb, iosq, iotcb, probe].into_iter().chain(iocq).for_each(|buf| dma.free(buf));
                return Err(e);
            }
        };
        Ok(Self {
            mmio, queue_bar, dma, clock, coproc, config,
            state: State::Prepared,
            admin: Queue::new(0, asq, Arc::new(Cq::new(acq)), atcb, LINEAR_ASQ_DB),
            io: Queue::new(1, iosq, iocq, iotcb, LINEAR_IOSQ_DB),
            shared, probe, scratch,
            sent_ns: [0; SLOTS],
            pumped_ns: 0,
            interrupts: false,
            dstrd: 0,
            timeout_ns: BOOT_TIMEOUT_NS,
            controller_nn: 0,
            controller_mdts: 0,
            lba_count: 0,
            lba_shift: 12,
            xfer_bytes: SLOT_BYTES,
            access: Access::ReadOnly(GptRefusal::NoStorePartition),
            home: None,
            predecessor: None,
        })
    }

    pub fn coprocessor_mut(&mut self) -> &mut P {
        &mut self.coproc
    }

    pub fn initialize(&mut self) -> Result<(), HalError> {
        if self.state != State::Prepared {
            return Err(HalError::InvalidArg);
        }
        self.state = State::Booting;
        self.coproc.boot()?;
        poll_coproc(&self.clock, BOOT_TIMEOUT_NS, &mut self.coproc, || self.mmio.r32(BOOT_STATUS) == BOOT_STATUS_OK)?;
        let cap = Cap::decode(self.mmio.r64(reg::CAP));
        self.timeout_ns = cap.timeout_ns.max(BOOT_TIMEOUT_NS);
        self.dstrd = cap.dstrd;
        self.configure()?;
        (self.access, self.home, self.predecessor) = self.examine();
        if self.state != State::Online { return Err(HalError::Io); }
        Ok(())
    }

    fn configure(&mut self) -> Result<(), HalError> {
        self.state = State::Configuring;
        let depth = u32::from(QUEUE_DEPTH);
        let mmio = &self.mmio;
        let qbar = self.queue_bar.as_ref().unwrap_or(mmio);
        match self.config.gen {
            AnsGen::Ans2 => {
                // Disabled before its queues change.
                disable(mmio, &self.clock, self.timeout_ns, &mut self.coproc)?;

                mmio.w32(MAX_PEND_CMDS_CTRL, depth << 16 | depth);
                mmio.w32(UNKNOWN_CTRL, mmio.r32(UNKNOWN_CTRL) & !UNKNOWN_CTRL_PRP_NULL_CHECK);
                mmio.w32(LINEAR_SQ_CTRL, LINEAR_SQ_CTRL_EN);
                qbar.w32(reg::AQA, (depth - 1) << 16 | (depth - 1));
                w64_lo_hi(qbar, reg::ASQ, self.admin.sq.bus());
                w64_lo_hi(qbar, reg::ACQ, self.admin.cq.mem.bus());
                mmio.w32(NVMMU_NUM, depth - 1);
                w64_lo_hi(mmio, NVMMU_ASQ_TCB_BASE, self.admin.tcb.bus());
                w64_lo_hi(mmio, NVMMU_IOSQ_TCB_BASE, self.io.tcb.bus());
            }
            AnsGen::Ans3 => {
                // Spec §9.8.9: program linear SQ mode (only if not already enabled — writing
                // `LINEAR_SQ_CTRL` when bit 0 is already 1 on t8132 asserts an async SError),
                // zero-based IOQA (`0x003f_003f`), and NVMMU TCB bases BEFORE CC disable/enable;
                // program Admin queues on `queue_bar` (`reg[9]`) while disabled; mirror
                // `IOCQ`/`IOSQ` onto `queue_bar` strictly AFTER Admin `Create I/O CQ/SQ`.
                let lin = mmio.r32(LINEAR_SQ_CTRL);
                if lin & LINEAR_SQ_CTRL_EN == 0 {
                    mmio.w32(LINEAR_SQ_CTRL, lin | LINEAR_SQ_CTRL_EN);
                }
                qbar.w32(ANS3_IOQA, (depth - 1) << 16 | (depth - 1));
                mmio.w32(NVMMU_NUM, depth - 1);
                w64_lo_hi(mmio, NVMMU_ASQ_TCB_BASE, self.admin.tcb.bus());
                w64_lo_hi(mmio, NVMMU_IOSQ_TCB_BASE, self.io.tcb.bus());

                disable(mmio, &self.clock, self.timeout_ns, &mut self.coproc)?;

                qbar.w32(reg::AQA, (depth - 1) << 16 | (depth - 1));
                w64_lo_hi(qbar, reg::ASQ, self.admin.sq.bus());
                w64_lo_hi(qbar, reg::ACQ, self.admin.cq.mem.bus());
            }
        }
        mmio.w32(reg::CC, CC_EN | CC_IOSQES | CC_IOCQES);
        poll_coproc(&self.clock, self.timeout_ns, &mut self.coproc, || {
            mmio.r32(reg::CSTS) & (CSTS_RDY | nvme::CSTS_CFS) == CSTS_RDY
        })?;

        self.identify()?;
        self.create_io_queues()?;
        self.state = State::Online;
        Ok(())
    }

    /// Recovery never replays the failed request. Rebuild both queues from slot zero only after
    /// DMA has stopped and the old tags have been invalidated. A failed reset leaves them pinned.
    fn ensure_online(&mut self) -> Result<(), HalError> {
        match self.state {
            State::Online => return Ok(()),
            State::Lost | State::Configuring if self.lba_count != 0 => {}
            _ => return Err(HalError::Io),
        }
        disable(&self.mmio, &self.clock, self.timeout_ns, &mut self.coproc)?;
        if self.mmio.r32(BOOT_STATUS) != BOOT_STATUS_OK {
            return Err(HalError::Io);
        }
        self.admin.reset();
        self.io.reset();
        for tag in slots_of(self.admin.busy | self.io.busy) {
            self.retire_tcb(tag as u16)?;
        }
        (self.admin.busy, self.io.busy) = (0, 0);
        self.configure()?;
        // Never continue a mounted store against a changed partition after reset.
        if matches!(self.access, Access::Store(_)) {
            let (current, home, predecessor) = self.examine();
            if self.home != home || self.predecessor != predecessor || !matches!((&self.access, current),
                (Access::Store(old), Access::Store(new)) if old == &new)
            {
                if self.state == State::Online { self.state = State::Configuring; }
                return Err(HalError::Io);
            }
        }
        Ok(())
    }

    pub fn access(&self) -> &Access {
        &self.access
    }
    pub fn gen(&self) -> AnsGen {
        self.config.gen
    }
    pub fn write_policy(&self) -> WritePolicy {
        self.config.write_policy
    }
    pub fn is_writable(&self) -> bool {
        self.config.write_policy == WritePolicy::StorePartitionOnly
            && matches!(self.access, Access::Store(ref w) if w.first_lba() >= MIN_STORE_FIRST_LBA)
    }
    pub fn controller_nn(&self) -> u32 {
        self.controller_nn
    }
    pub fn controller_mdts(&self) -> u8 {
        self.controller_mdts
    }
    pub fn xfer_bytes(&self) -> usize {
        self.xfer_bytes
    }
    pub fn lba_count(&self) -> u64 {
        self.lba_count
    }
    pub fn lba_shift(&self) -> u8 {
        self.lba_shift
    }
    /// The I/O completion queue raises the controller's interrupt.
    pub fn interrupts(&self) -> bool {
        self.interrupts
    }
    pub fn mmio(&self) -> &M {
        &self.mmio
    }
    pub fn queue_bar(&self) -> Option<&M> {
        self.queue_bar.as_ref()
    }

    fn tcb_dma_flags(&self, bytes: u32, to_device: bool) -> u8 {
        if bytes == 0 {
            return 0;
        }
        if to_device {
            TCB_DMA_TO_DEVICE
        } else {
            TCB_DMA_FROM_DEVICE
        }
    }

    fn retire_tcb(&mut self, tag: u16) -> Result<(), HalError> {
        match self.config.gen {
            AnsGen::Ans2 => {
                self.mmio.w32(NVMMU_TCB_INVAL, u32::from(tag));
                if self.mmio.r32(NVMMU_TCB_STAT) != 0 {
                    return Err(HalError::Io);
                }
                Ok(())
            }
            AnsGen::Ans3 => {
                self.mmio.w32(NVMMU_TCB_INVAL, u32::from(tag));
                let reg_off = ANS3_NVMMU_TCB_STAT_BASE + (u32::from(tag) / 4) * 4;
                let shift = (u32::from(tag) % 4) * 5;
                let mmio = &self.mmio;
                poll_coproc(&self.clock, self.timeout_ns, &mut self.coproc, || {
                    ((mmio.r32(reg_off) >> shift) & 0xf) == 0
                })
            }
        }
    }

    fn window(&self, part: Partition) -> Option<&WriteWindow> {
        match part {
            Partition::Store => match &self.access { Access::Store(w) => Some(w), _ => None },
            Partition::Home => self.home.as_ref(),
            Partition::Installer => None, // Its reads never have a write grant.
        }
    }

    /// Writes the command and its TCB into the entries of `tag` and rings the doorbell. Nothing
    /// is touched for a command that `window` and the write policy do not allow. The caller has
    /// checked that the tag is free.
    fn issue(&mut self, io_queue: bool, tag: usize, mut sqe: Sqe, bytes: u32, to_device: bool, part: Option<Partition>) -> Result<(), HalError> {
        let window = part.and_then(|part| self.window(part));
        validate_command(io_queue, &sqe, bytes, to_device, window, self.config.write_policy)?;
        let flags = self.tcb_dma_flags(bytes, to_device);
        let tcb_len = if io_queue && bytes > 0 { sqe.cdw10[2] & 0xffff } else { 0 };
        let q = if io_queue { &mut self.io } else { &mut self.admin };
        sqe.cdw0 = (sqe.cdw0 & 0xffff) | (tag as u32) << 16;
        q.sq.write(tag * SQE_LEN, &sqe_bytes(&sqe));

        let mut tcb = [0u8; TCB_LEN];
        tcb[TCB_OPCODE] = sqe.opcode();
        tcb[TCB_DMA_FLAGS] = flags;
        tcb[TCB_COMMAND_ID..TCB_COMMAND_ID + 2].copy_from_slice(&(tag as u16).to_le_bytes());
        tcb[TCB_LENGTH..TCB_LENGTH + 4].copy_from_slice(&tcb_len.to_le_bytes());
        tcb[TCB_PRP1..TCB_PRP1 + 8].copy_from_slice(&sqe.prp1.to_le_bytes());
        tcb[TCB_PRP2..TCB_PRP2 + 8].copy_from_slice(&sqe.prp2.to_le_bytes());
        q.tcb.write(tag * TCB_LEN, &tcb);

        q.busy |= 1 << tag;
        self.mmio.w32(q.doorbell, tag as u32);
        Ok(())
    }

    /// Takes the completions there are: the tags answered, and those of them that failed. A
    /// tag is in the answer only once its TCB is retired and its queue entry given back. An
    /// error means the controller broke the protocol; the tags still in `busy` are then lost.
    fn drain(&mut self, io_queue: bool) -> (u64, u64, Result<(), HalError>) {
        let (mut answered, mut failed, mut head) = (0u64, 0u64, None);
        let mut result = Ok(());
        for _ in 0..QUEUE_DEPTH {
            let q = if io_queue { &self.io } else { &self.admin };
            if !q.cq.pending() {
                break;
            }
            let entry = q.cq.next().0 * CQE_LEN;
            let tail = q.cq.mem.r32(entry + 12);
            let (tag, status) = (tail as u16, (tail >> 17) as u16);
            if tag >= QUEUE_DEPTH || q.busy & !answered & 1 << tag == 0 || q.cq.mem.r32(entry + 8) >> 16 != u32::from(q.qid) {
                result = Err(HalError::Io);
                break;
            }
            // Zero and sync the TCB slot before asserting `NVMMU_TCB_INVAL` (spec §9.8.9).
            q.tcb.write(usize::from(tag) * TCB_LEN, &[0u8; TCB_LEN]);
            result = self.retire_tcb(tag);
            if result.is_err() {
                break;
            }
            let q = if io_queue { &self.io } else { &self.admin };
            head = Some(q.cq.advance());
            answered |= 1 << tag;
            if status != 0 {
                failed |= 1 << tag;
            } else if io_queue {
                self.coproc.io_completed();
            }
        }
        let q = if io_queue { &mut self.io } else { &mut self.admin };
        q.busy &= !answered;
        if let Some(head) = head {
            self.mmio.w32(nvme::cq_head_doorbell(q.qid, self.dstrd), head);
        }
        (answered, failed, result)
    }

    /// One command with both queues to itself: admin commands and the probe's reads.
    fn exec(&mut self, io_queue: bool, sqe: Sqe, bytes: u32, to_device: bool, part: Option<Partition>) -> Result<(), HalError> {
        let ready = self.state == State::Online || !io_queue && self.state == State::Configuring;
        if !ready || self.admin.busy | self.io.busy != 0 {
            return Err(HalError::Io);
        }
        self.issue(io_queue, 0, sqe, bytes, to_device, part)?;
        let cq = if io_queue { &self.io.cq } else { &self.admin.cq };
        let answered = poll_coproc(&self.clock, self.timeout_ns, &mut self.coproc, || cq.pending());
        let (_, failed, result) = self.drain(io_queue);
        if answered.and(result).is_err() || self.admin.busy | self.io.busy != 0 {
            self.state = State::Lost;
            return Err(HalError::Io);
        }
        if failed != 0 { Err(HalError::Io) } else { Ok(()) }
    }

    #[cfg(test)]
    pub(crate) fn exec_raw_for_test(&mut self, io_queue: bool, sqe: Sqe, bytes: u32, to_device: bool) -> Result<(), HalError> {
        self.exec(io_queue, sqe, bytes, to_device, Some(Partition::Store))
    }

    /// The tags, their pages and the look at the completion queue that callers use without
    /// the controller.
    pub fn shared(&self) -> &Arc<Shared<A::Buf>> {
        &self.shared
    }

    /// I/O tags whose command will still be answered.
    pub fn in_flight(&self) -> u64 {
        if self.state == State::Online { self.io.busy } else { 0 }
    }

    /// Namespace LBA of a transfer that lies wholly inside its partition.
    fn locate(&self, io: Io) -> Result<u64, HalError> {
        let blocks = match (io.part, self.window(io.part)) {
            (_, Some(w)) if io.bytes != 0 => return w.block_range(io.block, io.bytes),
            (Partition::Home, None) => return Err(HalError::NotFound),
            (Partition::Installer, _) => {
                let (first, blocks) = self.installer_extent().ok_or(HalError::NotFound)?;
                return if in_blocks(io, blocks) { Ok(first + io.block) } else { Err(HalError::InvalidArg) };
            }
            (Partition::Store, None) => self.lba_count / (STORE_BLOCK_SIZE >> self.lba_shift) as u64,
            (_, Some(w)) => w.blocks_4k(),
        };
        if io.op == Op::Write && io.bytes == 0 || !in_blocks(io, blocks) {
            return Err(HalError::InvalidArg);
        }
        Ok(io.block * (STORE_BLOCK_SIZE >> self.lba_shift) as u64)
    }

    /// Checks a whole transfer before its first command, and resets a controller that failed.
    /// Returns the largest command. See [`IoPort::open`].
    pub fn open(&mut self, io: Io) -> Result<usize, HalError> {
        if io.op != Op::Read && (!self.is_writable() || self.window(io.part).is_none()) {
            return Err(HalError::Unsupported);
        }
        if io.op != Op::Flush {
            self.locate(io)?;
        }
        self.ensure_online()?;
        Ok(self.xfer_bytes)
    }

    /// Sends one I/O command under a tag below `SLOTS` that has none in flight.
    pub fn submit(&mut self, tag: usize, io: Io) -> Result<(), HalError> {
        if self.state != State::Online {
            return Err(HalError::Io);
        }
        if tag >= SLOTS || self.io.busy & 1 << tag != 0 || io.bytes > self.xfer_bytes || (io.op == Op::Flush) != (io.bytes == 0) {
            return Err(HalError::InvalidArg);
        }
        let (prp1, prp2) = self.shared.prps(tag, io.bytes);
        let nlb = (io.bytes >> self.lba_shift) as u32;
        // `sqe_write` checks the range against the window once more: no Write outside it exists.
        let sqe = match io.op {
            Op::Read => nvme::sqe_read(NSID, self.locate(io)?, nlb, prp1, prp2),
            Op::Write => {
                let w = self.window(io.part).ok_or(HalError::Unsupported)?;
                nvme::sqe_write(w, self.locate(io)?, nlb, prp1, prp2).ok_or(HalError::InvalidArg)?
            }
            Op::Flush => self.window(io.part).and_then(nvme::sqe_flush).ok_or(HalError::Unsupported)?,
        };
        self.sent_ns[tag] = self.clock.now_ns();
        self.issue(true, tag, sqe, io.bytes as u32, io.op == Op::Write, Some(io.part))
    }

    /// Hands out the answers there are, in the controller's order: `done(tag, succeeded)`. When
    /// the controller broke the protocol, died, or left a command without an answer for too long,
    /// every command in flight is answered as failed; the next `open` resets it.
    pub fn reap(&mut self, mut done: impl FnMut(usize, bool)) {
        if self.state != State::Online {
            return;
        }
        let (answered, failed, mut result) = self.drain(true);
        slots_of(answered).for_each(|tag| done(tag, failed & 1 << tag == 0));
        let now = self.clock.now_ns();
        if answered == 0 && result.is_ok() && now.wrapping_sub(self.pumped_ns) >= PUMP_NS {
            self.pumped_ns = now;
            self.coproc.poll();
            let overdue = slots_of(self.io.busy).any(|tag| now.wrapping_sub(self.sent_ns[tag]) >= self.timeout_ns);
            if overdue || self.mmio.r32(reg::CSTS) & nvme::CSTS_CFS != 0 {
                result = Err(HalError::Io);
            }
        }
        if result.is_err() {
            self.lose(done);
        }
    }

    fn lose(&mut self, mut done: impl FnMut(usize, bool)) {
        self.state = State::Lost;
        slots_of(self.io.busy).for_each(|tag| done(tag, false));
    }

    /// For the fatal path, once no other CPU runs: makes the controller usable whatever its last
    /// user was doing. `intact` when nobody was inside the driver. Commands in flight may finish;
    /// if they do not, or the state is not to be trusted, the next `open` resets the controller.
    pub fn take_over(&mut self, intact: bool) {
        if self.state != State::Online {
            return;
        }
        let start = self.clock.now_ns();
        while intact && self.in_flight() != 0 && self.clock.now_ns().wrapping_sub(start) < FATAL_DRAIN_NS {
            let _ = poll_coproc(&self.clock, FATAL_DRAIN_NS, &mut self.coproc, || self.io.cq.pending());
            self.reap(|_, _| {});
        }
        if !intact || self.io.busy != 0 {
            self.state = State::Lost;
        }
    }

    fn identify(&mut self) -> Result<(), HalError> {
        let bus = self.probe.bus();
        let ident = |cns: u32, nsid: u32| Sqe { cdw0: u32::from(nvme::ADMIN_IDENTIFY), nsid, prp1: bus, cdw10: [cns, 0, 0, 0, 0, 0], ..Sqe::default() };
        self.exec(false, ident(nvme::IDENTIFY_CNS_CONTROLLER, 0), PAGE_SIZE as u32, false, None)?;
        let mut b = [0u8; 4];
        self.probe.read(76, &mut b);
        let mdts = b[1];
        self.controller_mdts = mdts;
        if mdts != 0 {
            // MDTS counts in minimum pages (4 KiB): 2^mdts pages.
            self.xfer_bytes = SLOT_BYTES.min(PAGE_SIZE << mdts.min(20));
        }
        let nn = self.probe.r32(516);
        self.controller_nn = nn;
        if nn < NSID {
            return Err(HalError::NotFound);
        }

        self.exec(false, ident(nvme::IDENTIFY_CNS_NAMESPACE, NSID), PAGE_SIZE as u32, false, None)?;
        self.probe.read(24, &mut b);
        let (nlbaf, flbas) = (b[1], b[2]);
        let format = usize::from(flbas & 0xf) | if nlbaf > 15 { usize::from((flbas >> 5) & 3) << 4 } else { 0 };
        self.probe.read(28, &mut b);
        let lbaf = self.probe.r32(128 + 4 * format);
        let ns = IdentifyNamespace { nsze: self.probe.r64(0), lba_shift: (lbaf >> 16) as u8, metadata_bytes: lbaf as u16, protection: b[1] & 7 };
        let geo = nvme::ns_geometry(&ns).map_err(|_| HalError::Unsupported)?;
        if geo.lba_shift > STORE_BLOCK_SIZE.trailing_zeros() as u8
            || (self.lba_count != 0 && (self.lba_count, self.lba_shift) != (geo.lba_count, geo.lba_shift))
        {
            return Err(HalError::Unsupported);
        }
        self.lba_count = geo.lba_count;
        self.lba_shift = geo.lba_shift;
        Ok(())
    }

    fn create_io_queues(&mut self) -> Result<(), HalError> {
        let size = u32::from(QUEUE_DEPTH - 1) << 16 | u32::from(self.io.qid);
        let bus = self.io.cq.mem.bus();
        let cq = |flags| Sqe { cdw0: u32::from(nvme::ADMIN_CREATE_CQ), prp1: bus, cdw10: [size, flags, 0, 0, 0, 0], ..Sqe::default() };
        // The store must come up on firmware that refuses the interrupt too.
        self.interrupts = self.config.irq && self.exec(false, cq(CQ_CONTIGUOUS | CQ_INTERRUPTS), 0, false, None).is_ok();
        if !self.interrupts {
            self.exec(false, cq(CQ_CONTIGUOUS), 0, false, None)?;
        }
        let sq = Sqe { cdw0: u32::from(nvme::ADMIN_CREATE_SQ), prp1: self.io.sq.bus(), cdw10: [size, u32::from(self.io.qid) << 16 | 1, 0, 0, 0, 0], ..Sqe::default() };
        self.exec(false, sq, 0, false, None)?;
        if self.config.gen == AnsGen::Ans3 {
            // Spec §9.8.9: mandatory post-Create mirror onto `queue_bar` (`reg[9]`) before the
            // first I/O command, or ANS3 faults with `I/O SQ: 0x0 / I/O CQ: 0x0`.
            let qbar = self.queue_bar.as_ref().unwrap_or(&self.mmio);
            w64_lo_hi(qbar, ANS3_IOCQ_BASE, self.io.cq.mem.bus());
            w64_lo_hi(qbar, ANS3_IOSQ_BASE, self.io.sq.bus());
        }
        Ok(())
    }

    /// The dedicated installer's Data container, in namespace LBAs: first and count.
    fn installer_extent(&self) -> Option<(u64, u64)> {
        const APFS: [u8; 16] = [0xef, 0x57, 0x34, 0x7c, 0, 0, 0xaa, 0x11, 0xaa, 0x11, 0, 0x30, 0x65, 0x43, 0xec, 0xac];
        let part = self.predecessor?;
        let blocks = part.last_lba - part.first_lba + 1;
        (part.type_guid == APFS && self.lba_shift == 12 && matches!(self.access, Access::Store(_)) && (3 << 18..=16 << 18).contains(&blocks))
            .then_some((part.first_lba, blocks))
    }

    /// The GPT decides: a store window, or read-only with the reason.
    fn examine(&mut self) -> (Access, Option<WriteWindow>, Option<gpt::GptEntry>) {
        let ns = NsGeometry { lba_count: self.lba_count, lba_shift: self.lba_shift };
        let mut scratch = core::mem::take(&mut self.scratch);
        let need = 2usize << self.lba_shift;
        if scratch.capacity() < need {
            // The fatal path stopped an examination that had it: refuse, never allocate.
            return (Access::ReadOnly(GptRefusal::Geometry), None, None);
        }
        scratch.resize(need, 0u8);
        let examined = gpt::examine_namespace_windows(&mut RawReader(self), NSID, &ns, &mut scratch);
        self.scratch = scratch;
        match examined {
            Ok(w) => (Access::Store(w.store), w.home, w.predecessor),
            Err(why) => (Access::ReadOnly(why), None, None),
        }
    }

    /// Reads whole LBAs of the namespace while nothing else is in flight.
    fn probe_lbas(&mut self, mut lba: u64, buf: &mut [u8]) -> Result<(), HalError> {
        let lba_size = 1usize << self.lba_shift;
        if buf.len() % lba_size != 0 || lba.checked_add((buf.len() / lba_size) as u64).is_none_or(|end| end > self.lba_count) {
            return Err(HalError::InvalidArg);
        }
        for chunk in buf.chunks_mut(PROBE_BYTES.min(self.xfer_bytes)) {
            let nlb = (chunk.len() >> self.lba_shift) as u32;
            let first = self.probe.bus();
            let second = if chunk.len() > PAGE_SIZE { first + PAGE_SIZE as u64 } else { 0 };
            self.exec(true, nvme::sqe_read(NSID, lba, nlb, first, second), chunk.len() as u32, false, None)?;
            self.probe.read(0, chunk);
            lba += u64::from(nlb);
        }
        Ok(())
    }

    /// Deletes the I/O queue pair (best-effort), shuts the controller down cleanly, and puts the
    /// coprocessor to sleep.
    pub fn shutdown(&mut self) -> Result<(), HalError> {
        if self.state == State::Stopped { return Ok(()); }
        if self.state == State::Online && self.io.busy == 0 && self.config.gen == AnsGen::Ans3 {
            let del_sq = Sqe { cdw0: 0x00, cdw10: [u32::from(self.io.qid), 0, 0, 0, 0, 0], ..Sqe::default() };
            let _ = self.exec(false, del_sq, 0, false, None);
            let del_cq = Sqe { cdw0: 0x04, cdw10: [u32::from(self.io.qid), 0, 0, 0, 0, 0], ..Sqe::default() };
            let _ = self.exec(false, del_cq, 0, false, None);
        }
        if !matches!(self.state, State::Prepared | State::Booting) {
            self.state = State::Stopping;
            let cc = self.mmio.r32(reg::CC);
            if cc & CC_EN != 0 && self.mmio.r32(reg::CSTS) & nvme::CSTS_CFS == 0 {
                self.mmio.w32(reg::CC, (cc & !nvme::CC_SHN_MASK) | nvme::CC_SHN_NORMAL);
                let _ = poll_coproc(&self.clock, self.timeout_ns, &mut self.coproc, || {
                    self.mmio.r32(reg::CSTS) & nvme::CSTS_SHST_MASK == nvme::CSTS_SHST_COMPLETE
                });
            }
            disable(&self.mmio, &self.clock, self.timeout_ns, &mut self.coproc)?;
            self.state = State::Booting;
        }
        if self.state != State::Prepared { self.coproc.shutdown()?; }
        self.state = State::Stopped;
        Ok(())
    }

    /// Return the allocator only after shutdown. On a stuck controller quarantine the entire
    /// arena, including the coprocessor's buffers and its allocation cursor.
    pub fn release(mut self) -> Result<A, HalError> {
        if let Err(e) = self.shutdown() {
            core::mem::forget(self);
            return Err(e);
        }
        let Self { mut dma, admin, io, shared, probe, .. } = self;
        let (admin_cq, io_cq) = (Arc::into_inner(admin.cq), io.cq);
        // Someone who still holds the pages keeps them from being reused.
        if let Some(shared) = Arc::into_inner(shared) {
            shared.free(&mut dma);
        }
        let queues = [admin_cq, Arc::into_inner(io_cq)].into_iter().flatten().map(|cq| cq.mem);
        for buf in queues.chain([admin.sq, admin.tcb, io.sq, io.tcb, probe]) {
            dma.free(buf);
        }
        Ok(dma)
    }
}

fn in_blocks(io: Io, blocks: u64) -> bool {
    io.block.checked_add((io.bytes / STORE_BLOCK_SIZE) as u64).is_some_and(|end| end <= blocks)
}

/// The GPT examiner's view of the namespace: reads only.
struct RawReader<'a, M: MmioBus, A: DmaAlloc, C: Clock, P: Coprocessor>(&'a mut AnsNvme<M, A, C, P>);

impl<M: MmioBus, A: DmaAlloc, C: Clock, P: Coprocessor> LbaRead for RawReader<'_, M, A, C, P> {
    fn read(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), HalError> {
        self.0.probe_lbas(lba, buf)
    }
}

/// The controller for one caller that has it to itself.
pub struct Exclusive<'a, M: MmioBus, A: DmaAlloc, C: Clock, P: Coprocessor> {
    ans: &'a mut AnsNvme<M, A, C, P>,
    /// Tags answered and not waited for yet, and those of them that succeeded.
    answered: u64,
    succeeded: u64,
}

impl<M: MmioBus, A: DmaAlloc, C: Clock, P: Coprocessor> IoPort for Exclusive<'_, M, A, C, P> {
    type Buf = A::Buf;

    fn shared(&self) -> &Shared<A::Buf> {
        &self.ans.shared
    }
    /// Nothing is in flight between two transfers of the only caller.
    fn claim(&mut self, want: usize) -> u64 {
        u64::MAX >> (64 - want.clamp(1, SLOTS))
    }
    fn release(&mut self, _tags: u64) {}
    fn open(&mut self, io: Io) -> Result<usize, HalError> {
        self.ans.open(io)
    }
    fn submit(&mut self, tag: usize, io: Io) -> Result<(), HalError> {
        self.ans.submit(tag, io)
    }
    fn wait(&mut self, tag: usize) -> bool {
        let Self { ans, answered, succeeded } = self;
        let mut note = |tag: usize, ok: bool| {
            *answered |= 1 << tag;
            *succeeded = *succeeded & !(1 << tag) | u64::from(ok) << tag;
        };
        ans.reap(&mut note);
        while ans.in_flight() & 1 << tag != 0 {
            let cq = &ans.io.cq;
            if poll_coproc(&ans.clock, ans.timeout_ns, &mut ans.coproc, || cq.pending()).is_err() {
                ans.lose(&mut note);
            } else {
                ans.reap(&mut note);
            }
        }
        let ok = *answered & *succeeded & 1 << tag != 0;
        *answered &= !(1 << tag);
        ok
    }
}

impl<M: MmioBus, A: DmaAlloc, C: Clock, P: Coprocessor> AnsNvme<M, A, C, P> {
    /// 4 KiB blocks of a partition: of the whole namespace for the store of a foreign disk.
    pub fn blocks_of(&self, part: Partition) -> u64 {
        match (part, self.window(part)) {
            (_, Some(w)) => w.blocks_4k(),
            (Partition::Store, None) => self.lba_count / (STORE_BLOCK_SIZE >> self.lba_shift) as u64,
            (Partition::Home, None) => 0,
            (Partition::Installer, None) => self.installer_extent().map_or(0, |(_, blocks)| blocks),
        }
    }

    /// A Home partition the driver would write to.
    pub fn has_home(&self) -> bool {
        self.is_writable() && self.home.as_ref().is_some_and(|w| w.first_lba() >= MIN_STORE_FIRST_LBA)
    }

    pub fn volume(&mut self, part: Partition) -> Volume<Exclusive<'_, M, A, C, P>> {
        let (blocks, writable) = (self.blocks_of(part), self.is_writable() && self.window(part).is_some());
        Volume { port: Exclusive { ans: self, answered: 0, succeeded: 0 }, part, blocks, writable }
    }
}

/// The store partition, for the controller's only user.
impl<M: MmioBus, A: DmaAlloc, C: Clock, P: Coprocessor> BlockDevice for AnsNvme<M, A, C, P> {
    fn block_count(&self) -> u64 {
        self.blocks_of(Partition::Store)
    }
    fn read_blocks(&mut self, start_block: u64, buf: &mut [u8]) -> Result<(), HalError> {
        self.volume(Partition::Store).read_blocks(start_block, buf)
    }
    fn write_blocks(&mut self, start_block: u64, buf: &[u8]) -> Result<(), HalError> {
        self.volume(Partition::Store).write_blocks(start_block, buf)
    }
    fn flush(&mut self) -> Result<(), HalError> {
        self.volume(Partition::Store).flush()
    }
}

#[test]
fn home_commands_cannot_cross_into_store() {
    struct Image(Vec<u8>);
    impl gpt::LbaWrite for Image {
        fn write(&mut self, lba: u64, data: &[u8]) -> Result<(), HalError> {
            let at = lba as usize * STORE_BLOCK_SIZE;
            self.0[at..at + data.len()].copy_from_slice(data);
            Ok(())
        }
    }
    impl LbaRead for Image {
        fn read(&mut self, lba: u64, data: &mut [u8]) -> Result<(), HalError> {
            let at = lba as usize * STORE_BLOCK_SIZE;
            data.copy_from_slice(&self.0[at..at + data.len()]);
            Ok(())
        }
    }
    let ns = NsGeometry { lba_count: 256, lba_shift: 12 };
    let mut disk = Image(alloc::vec![0; 256 * STORE_BLOCK_SIZE]);
    gpt::write_table(&mut disk, &ns, [1; 16], &[
        gpt::GptEntry { type_guid: gpt::MAKEPADOS_STORE_TYPE_GUID, unique_guid: [2; 16], first_lba: 64, last_lba: 159, attrs: 0 },
        gpt::GptEntry { type_guid: gpt::MAKEPADOS_HOME_TYPE_GUID, unique_guid: [3; 16], first_lba: 160, last_lba: 223, attrs: 0 },
    ]).unwrap();
    let windows = gpt::examine_namespace_windows(&mut disk, NSID, &ns, &mut [0; 8192]).unwrap();
    let home = windows.home.unwrap();
    for (lba, allowed) in [(159, false), (160, true), (223, true), (224, false), (u64::MAX, false)] {
        let mut sqe = nvme::sqe_read(NSID, lba, 1, 4096, 0);
        for write in [false, true] {
            if write { sqe.cdw0 = u32::from(nvme::NVM_WRITE); }
            let check = |w| validate_command(true, &sqe, 4096, write, Some(w), WritePolicy::StorePartitionOnly);
            assert_eq!(check(&home).is_ok(), allowed);
            assert_eq!(check(&windows.store).is_ok(), lba == 159);
        }
    }
}
