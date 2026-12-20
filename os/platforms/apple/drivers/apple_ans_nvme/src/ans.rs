//! ANS2/ANS3 controller, linear queues and independent Store and Home block devices.

use alloc::vec::Vec;
use makepad_os_core::drv::{Clock, DmaAlloc, DmaMem};
use makepad_os_core::gpt::{self, GptRefusal, LbaRead, NsGeometry, WriteWindow};
use makepad_os_core::hal::HalError;
use makepad_os_core::nvme::{self, reg, Cap, IdentifyNamespace, Sqe, CC_EN, CC_IOCQES, CC_IOSQES, CQE_LEN, CSTS_RDY, PAGE_SIZE, SQE_LEN};
use makepad_os_core::safe_hw::poll_bounded;
use makepad_os_core::store::{BlockDevice, STORE_BLOCK_SIZE};

use crate::mmio::MmioBus;
use crate::regs::*;

/// The bounce buffer: the largest transfer of one command.
pub const XFER_BYTES: usize = 128 * 1024;
/// How long the firmware may take to report it booted, and the controller to change state.
pub const BOOT_TIMEOUT_NS: u64 = 2_000_000_000;
/// Minimum LBA permitted for any verified MakepadOS store write (protects MBR + primary GPT).
pub const MIN_STORE_FIRST_LBA: u64 = gpt::MIN_STORE_FIRST_LBA;
const POLL_NS: u64 = 100_000;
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
}

impl AnsConfig {
    pub const fn ans2() -> Self {
        Self { gen: AnsGen::Ans2, write_policy: WritePolicy::StorePartitionOnly, nvme_tl_wa: false }
    }

    pub const fn ans3(write_policy: WritePolicy) -> Self {
        Self { gen: AnsGen::Ans3, write_policy, nvme_tl_wa: false }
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

fn poll_coproc(
    clock: &impl Clock,
    timeout_ns: u64,
    coproc: &mut impl Coprocessor,
    mut cond: impl FnMut() -> bool,
) -> Result<(), HalError> {
    let iters = u32::try_from(timeout_ns.div_ceil(POLL_NS)).unwrap_or(u32::MAX);
    poll_bounded(
        || clock.now_ns(), timeout_ns, iters,
        || {
            coproc.poll();
            Ok(cond().then_some(()))
        },
        || clock.wait(POLL_NS),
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
    cq: B,
    tcb: B,
    doorbell: u32,
    cq_head: u16,
    phase: u16,
}

impl<B: DmaMem> Queue<B> {
    fn new(qid: u16, sq: B, cq: B, tcb: B, doorbell: u32) -> Self {
        Self { qid, sq, cq, tcb, doorbell, cq_head: 0, phase: 1 }
    }

    /// The controller has acknowledged CC.EN=0. Discard even late completions from its old queues.
    fn reset(&mut self) {
        for slot in 0..usize::from(QUEUE_DEPTH) {
            self.sq.write(slot * SQE_LEN, &[0; SQE_LEN]);
            self.cq.write(slot * CQE_LEN, &[0; CQE_LEN]);
            self.tcb.write(slot * TCB_LEN, &[0; TCB_LEN]);
        }
        self.cq_head = 0;
        self.phase = 1;
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Prepared,
    Booting,
    Configuring,
    Online,
    /// Neither queue may use the shared bounce or PRP list until retirement or reset.
    Pending(u16),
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
    bounce: A::Buf,
    prp_list: A::Buf,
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

#[derive(Clone, Copy)]
enum Partition { Probe, Store, Home }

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
        let sizes = [sq, cq, tcb, sq, cq, tcb, XFER_BYTES, PAGE_SIZE];
        let mut buffers = [const { None }; 8];
        for (i, bytes) in sizes.into_iter().enumerate() {
            let failure = match dma.alloc(bytes, false) {
                Ok(buf) if buf.bus() % PAGE_SIZE as u64 == 0 => {
                    buffers[i] = Some(buf);
                    continue;
                }
                Ok(buf) => {
                    dma.free(buf);
                    HalError::UnalignedAddress
                }
                Err(e) => e,
            };
            for buf in buffers.into_iter().flatten() {
                dma.free(buf);
            }
            return Err(failure);
        }
        let [asq, acq, atcb, iosq, iocq, iotcb, bounce, prp_list] = buffers.map(Option::unwrap);
        Ok(Self {
            mmio, queue_bar, dma, clock, coproc, config,
            state: State::Prepared,
            admin: Queue::new(0, asq, acq, atcb, LINEAR_ASQ_DB),
            io: Queue::new(1, iosq, iocq, iotcb, LINEAR_IOSQ_DB),
            bounce, prp_list,
            dstrd: 0,
            timeout_ns: BOOT_TIMEOUT_NS,
            controller_nn: 0,
            controller_mdts: 0,
            lba_count: 0,
            lba_shift: 12,
            xfer_bytes: XFER_BYTES,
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
                w64_lo_hi(qbar, reg::ACQ, self.admin.cq.bus());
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
                w64_lo_hi(qbar, reg::ACQ, self.admin.cq.bus());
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
    /// DMA has stopped and the old tag has been invalidated. A failed reset leaves them pinned.
    fn ensure_online(&mut self) -> Result<(), HalError> {
        match self.state {
            State::Online => return Ok(()),
            State::Pending(_) | State::Configuring if self.lba_count != 0 => {}
            _ => return Err(HalError::Io),
        }
        disable(&self.mmio, &self.clock, self.timeout_ns, &mut self.coproc)?;
        if self.mmio.r32(BOOT_STATUS) != BOOT_STATUS_OK {
            return Err(HalError::Io);
        }
        self.admin.reset();
        self.io.reset();
        if let State::Pending(tag) = self.state {
            self.retire_tcb(tag)?;
        }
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

    /// Places `sqe` in its queue's next linear slot with its TCB, rings the doorbell with the
    /// tag, waits for the completion and retires the TCB. Returns completion dword 0.
    fn exec(&mut self, io_queue: bool, sqe: Sqe, bytes: u32, to_device: bool) -> Result<u32, HalError> {
        self.exec_for(Partition::Store, io_queue, sqe, bytes, to_device)
    }

    fn window(&self, part: Partition) -> Option<&WriteWindow> {
        match part {
            Partition::Probe => None, // GPT reads never have a write grant.
            Partition::Store => match &self.access { Access::Store(w) => Some(w), _ => None },
            Partition::Home => self.home.as_ref(),
        }
    }

    fn exec_for(&mut self, part: Partition, io_queue: bool, mut sqe: Sqe, bytes: u32, to_device: bool) -> Result<u32, HalError> {
        validate_command(io_queue, &sqe, bytes, to_device, self.window(part), self.config.write_policy)?;
        let prior = self.state;
        if prior != State::Online && (io_queue || prior != State::Configuring) {
            return Err(HalError::Io);
        }

        let flags = self.tcb_dma_flags(bytes, to_device);
        let tcb_len = if io_queue && bytes > 0 { sqe.cdw10[2] & 0xffff } else { 0 };
        let q = if io_queue { &mut self.io } else { &mut self.admin };
        // One request at a time. The linear submission tag advances with its matching CQE.
        let tag = q.cq_head;
        sqe.cdw0 = (sqe.cdw0 & 0xffff) | u32::from(tag) << 16;

        let at = usize::from(tag) * SQE_LEN;
        q.sq.w32(at, sqe.cdw0);
        q.sq.w32(at + 4, sqe.nsid);
        q.sq.w64(at + 8, sqe.rsvd);
        q.sq.w64(at + 16, sqe.mptr);
        q.sq.w64(at + 24, sqe.prp1);
        q.sq.w64(at + 32, sqe.prp2);
        for (i, w) in sqe.cdw10.iter().enumerate() {
            q.sq.w32(at + 40 + 4 * i, *w);
        }

        let t = usize::from(tag) * TCB_LEN;
        q.tcb.write(t, &[0u8; TCB_LEN]);
        let cid_le = tag.to_le_bytes();
        q.tcb.write(t + TCB_OPCODE, &[sqe.opcode(), flags, cid_le[0], cid_le[1]]);
        q.tcb.w32(t + TCB_LENGTH, tcb_len);
        q.tcb.w64(t + TCB_PRP1, sqe.prp1);
        q.tcb.w64(t + TCB_PRP2, sqe.prp2);

        self.state = State::Pending(tag);
        self.mmio.w32(q.doorbell, u32::from(tag));

        let slot = usize::from(q.cq_head) * CQE_LEN;
        let phase = q.phase;
        let (cq, coproc, clock, timeout_ns) = (&q.cq, &mut self.coproc, &self.clock, self.timeout_ns);
        poll_coproc(clock, timeout_ns, coproc, || cq.r32(slot + 12) >> 16 & 1 == u32::from(phase))?;
        let dw0 = q.cq.r32(slot);
        let tail = q.cq.r32(slot + 12);
        let (cid, status) = (tail as u16, (tail >> 16) as u16);
        if cid != tag || status & 1 != phase || q.cq.r32(slot + 8) >> 16 != u32::from(q.qid) {
            return Err(HalError::Io);
        }
        // Zero and sync the TCB slot before asserting `NVMMU_TCB_INVAL` (spec §9.8.9).
        q.tcb.write(t, &[0u8; TCB_LEN]);
        self.retire_tcb(tag)?;
        let q = if io_queue { &mut self.io } else { &mut self.admin };
        q.cq_head += 1;
        if q.cq_head == QUEUE_DEPTH {
            q.cq_head = 0;
            q.phase ^= 1;
        }
        let cq_db = nvme::cq_head_doorbell(q.qid, self.dstrd);
        self.mmio.w32(cq_db, u32::from(q.cq_head));
        self.state = prior;
        if status >> 1 != 0 {
            return Err(HalError::Io);
        }
        if io_queue { self.coproc.io_completed(); }
        Ok(dw0)
    }

    #[cfg(test)]
    pub(crate) fn exec_raw_for_test(&mut self, io_queue: bool, sqe: Sqe, bytes: u32, to_device: bool) -> Result<u32, HalError> {
        self.exec(io_queue, sqe, bytes, to_device)
    }

    fn identify(&mut self) -> Result<(), HalError> {
        let bus = self.bounce.bus();
        let ident = |cns: u32, nsid: u32| Sqe { cdw0: u32::from(nvme::ADMIN_IDENTIFY), nsid, prp1: bus, cdw10: [cns, 0, 0, 0, 0, 0], ..Sqe::default() };
        self.exec(false, ident(nvme::IDENTIFY_CNS_CONTROLLER, 0), PAGE_SIZE as u32, false)?;
        let mut b = [0u8; 4];
        self.bounce.read(76, &mut b);
        let mdts = b[1];
        self.controller_mdts = mdts;
        if mdts != 0 {
            // MDTS counts in minimum pages (4 KiB): 2^mdts pages.
            self.xfer_bytes = XFER_BYTES.min(PAGE_SIZE << mdts.min(20));
        }
        let nn = self.bounce.r32(516);
        self.controller_nn = nn;
        if nn < NSID {
            return Err(HalError::NotFound);
        }

        self.exec(false, ident(nvme::IDENTIFY_CNS_NAMESPACE, NSID), PAGE_SIZE as u32, false)?;
        self.bounce.read(24, &mut b);
        let (nlbaf, flbas) = (b[1], b[2]);
        let format = usize::from(flbas & 0xf) | if nlbaf > 15 { usize::from((flbas >> 5) & 3) << 4 } else { 0 };
        self.bounce.read(28, &mut b);
        let lbaf = self.bounce.r32(128 + 4 * format);
        let ns = IdentifyNamespace { nsze: self.bounce.r64(0), lba_shift: (lbaf >> 16) as u8, metadata_bytes: lbaf as u16, protection: b[1] & 7 };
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
        let cq = Sqe { cdw0: u32::from(nvme::ADMIN_CREATE_CQ), prp1: self.io.cq.bus(), cdw10: [size, 1, 0, 0, 0, 0], ..Sqe::default() };
        self.exec(false, cq, 0, false)?;
        let sq = Sqe { cdw0: u32::from(nvme::ADMIN_CREATE_SQ), prp1: self.io.sq.bus(), cdw10: [size, u32::from(self.io.qid) << 16 | 1, 0, 0, 0, 0], ..Sqe::default() };
        self.exec(false, sq, 0, false)?;
        if self.config.gen == AnsGen::Ans3 {
            // Spec §9.8.9: mandatory post-Create mirror onto `queue_bar` (`reg[9]`) before the
            // first I/O command, or ANS3 faults with `I/O SQ: 0x0 / I/O CQ: 0x0`.
            let qbar = self.queue_bar.as_ref().unwrap_or(&self.mmio);
            w64_lo_hi(qbar, ANS3_IOCQ_BASE, self.io.cq.bus());
            w64_lo_hi(qbar, ANS3_IOSQ_BASE, self.io.sq.bus());
        }
        Ok(())
    }

    /// Mount the dedicated installer's Data volume for the duration of a
    /// boot-time read. This borrow exposes no raw I/O or write operations.
    pub fn installer_data(&mut self) -> Result<crate::apfs::DataVolume<impl FnMut(u64, &mut [u8]) -> Result<(), HalError> + '_>, crate::apfs::Error> {
        use crate::apfs::{DataVolume, Error};
        const APFS: [u8; 16] = [0xef, 0x57, 0x34, 0x7c, 0, 0, 0xaa, 0x11, 0xaa, 0x11, 0, 0x30, 0x65, 0x43, 0xec, 0xac];
        let part = self.predecessor.ok_or(Error::NoStub)?;
        if part.type_guid != APFS || self.lba_shift != 12 || !matches!(self.access, Access::Store(_)) {
            return Err(Error::NoStub);
        }
        let blocks = part.last_lba - part.first_lba + 1;
        if !(3 << 18..=16 << 18).contains(&blocks) { return Err(Error::NoStub); }
        DataVolume::mount(blocks, move |block, out: &mut [u8]| {
            if block >= blocks || out.len() != 4096 { return Err(HalError::InvalidArg); }
            self.read_lbas(Partition::Probe, part.first_lba + block, out)
        })
    }

    /// The GPT decides: a store window, or read-only with the reason.
    fn examine(&mut self) -> (Access, Option<WriteWindow>, Option<gpt::GptEntry>) {
        let ns = NsGeometry { lba_count: self.lba_count, lba_shift: self.lba_shift };
        let mut scratch = Vec::new();
        scratch.resize(2usize << self.lba_shift, 0u8);
        match gpt::examine_namespace_windows(&mut RawReader(self), NSID, &ns, &mut scratch) {
            Ok(w) => (Access::Store(w.store), w.home, w.predecessor),
            Err(why) => (Access::ReadOnly(why), None, None),
        }
    }

    /// PRPs for the first `bytes` of the bounce buffer.
    fn bounce_prps(&self, bytes: usize) -> Result<(u64, u64), HalError> {
        let mut pages = [0u64; XFER_BYTES / PAGE_SIZE];
        let n = bytes.div_ceil(PAGE_SIZE);
        for (i, p) in pages[..n].iter_mut().enumerate() {
            *p = self.bounce.bus() + (i * PAGE_SIZE) as u64;
        }
        nvme::build_prps(&pages[..n], 0, &self.prp_list)
    }

    /// Reads whole LBAs from `lba` of the namespace, in bounce-buffer chunks.
    fn read_lbas(&mut self, part: Partition, mut lba: u64, buf: &mut [u8]) -> Result<(), HalError> {
        let lba_size = 1usize << self.lba_shift;
        if buf.len() % lba_size != 0 || lba.checked_add((buf.len() / lba_size) as u64).is_none_or(|end| end > self.lba_count) {
            return Err(HalError::InvalidArg);
        }
        if self.state != State::Online { return Err(HalError::Io); }
        for chunk in buf.chunks_mut(self.xfer_bytes) {
            let nlb = (chunk.len() >> self.lba_shift) as u32;
            let (prp1, prp2) = self.bounce_prps(chunk.len())?;
            self.exec_for(part, true, nvme::sqe_read(NSID, lba, nlb, prp1, prp2), chunk.len() as u32, false)?;
            self.bounce.read(0, chunk);
            lba += u64::from(nlb);
        }
        Ok(())
    }

    /// The namespace LBA of 4 KiB block `block` of what this device exposes, checked for `n` blocks.
    fn block_lba(&self, block: u64, n: u64) -> Result<u64, HalError> {
        if block.checked_add(n).is_none_or(|end| end > self.block_count()) {
            return Err(HalError::InvalidArg);
        }
        Ok(match &self.access {
            Access::Store(w) => w.lba_of_block(block),
            Access::ReadOnly(_) => block * (STORE_BLOCK_SIZE >> self.lba_shift) as u64,
        })
    }

    /// Deletes the I/O queue pair (best-effort), shuts the controller down cleanly, and puts the
    /// coprocessor to sleep.
    pub fn shutdown(&mut self) -> Result<(), HalError> {
        if self.state == State::Stopped { return Ok(()); }
        if self.state == State::Online && self.config.gen == AnsGen::Ans3 {
            let del_sq = Sqe { cdw0: 0x00, cdw10: [u32::from(self.io.qid), 0, 0, 0, 0, 0], ..Sqe::default() };
            let _ = self.exec(false, del_sq, 0, false);
            let del_cq = Sqe { cdw0: 0x04, cdw10: [u32::from(self.io.qid), 0, 0, 0, 0, 0], ..Sqe::default() };
            let _ = self.exec(false, del_cq, 0, false);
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
        let Self { mut dma, admin, io, bounce, prp_list, .. } = self;
        for buf in [admin.sq, admin.cq, admin.tcb, io.sq, io.cq, io.tcb, bounce, prp_list] {
            dma.free(buf);
        }
        Ok(dma)
    }
}

/// The GPT examiner's view of the namespace: reads only.
struct RawReader<'a, M: MmioBus, A: DmaAlloc, C: Clock, P: Coprocessor>(&'a mut AnsNvme<M, A, C, P>);

impl<M: MmioBus, A: DmaAlloc, C: Clock, P: Coprocessor> LbaRead for RawReader<'_, M, A, C, P> {
    fn read(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), HalError> {
        self.0.read_lbas(Partition::Probe, lba, buf)
    }
}

impl<M: MmioBus, A: DmaAlloc, C: Clock, P: Coprocessor> BlockDevice for AnsNvme<M, A, C, P> {
    /// The store partition's blocks, or the whole namespace's on a read-only disk.
    fn block_count(&self) -> u64 {
        match &self.access {
            Access::Store(w) => w.blocks_4k(),
            Access::ReadOnly(_) => self.lba_count / (STORE_BLOCK_SIZE >> self.lba_shift) as u64,
        }
    }

    fn read_blocks(&mut self, start_block: u64, buf: &mut [u8]) -> Result<(), HalError> {
        if buf.len() % STORE_BLOCK_SIZE != 0 {
            return Err(HalError::InvalidArg);
        }
        let lba = self.block_lba(start_block, (buf.len() / STORE_BLOCK_SIZE) as u64)?;
        self.ensure_online()?;
        self.read_lbas(Partition::Store, lba, buf)
    }

    /// Writes inside the verified store partition only; refused (`Unsupported`) on any disk
    /// that has none or when [`WritePolicy::ReadOnly`] is active.
    fn write_blocks(&mut self, start_block: u64, buf: &[u8]) -> Result<(), HalError> {
        if !self.is_writable() {
            return Err(HalError::Unsupported);
        }
        self.write_partition(Partition::Store, start_block, buf)
    }

    fn flush(&mut self) -> Result<(), HalError> {
        if !self.is_writable() {
            return Ok(());
        }
        self.flush_partition(Partition::Store)
    }
}

/// A borrowed device keeps the caller inside the controller's existing lock.
struct Home<'a, M: MmioBus, A: DmaAlloc, C: Clock, P: Coprocessor>(&'a mut AnsNvme<M, A, C, P>);

impl<M: MmioBus, A: DmaAlloc, C: Clock, P: Coprocessor> BlockDevice for Home<'_, M, A, C, P> {
    fn block_count(&self) -> u64 {
        self.0.home.as_ref().map_or(0, WriteWindow::blocks_4k)
    }

    fn read_blocks(&mut self, block: u64, buf: &mut [u8]) -> Result<(), HalError> {
        let w = self.0.home.as_ref().ok_or(HalError::NotFound)?;
        let lba = w.block_range(block, buf.len())?;
        self.0.ensure_online()?;
        self.0.read_lbas(Partition::Home, lba, buf)
    }

    fn write_blocks(&mut self, block: u64, buf: &[u8]) -> Result<(), HalError> {
        self.0.write_partition(Partition::Home, block, buf)
    }

    fn flush(&mut self) -> Result<(), HalError> {
        self.0.flush_partition(Partition::Home)
    }
}

impl<M: MmioBus, A: DmaAlloc, C: Clock, P: Coprocessor> AnsNvme<M, A, C, P> {
    pub fn with_home<T>(&mut self, f: impl FnOnce(&mut dyn BlockDevice) -> Result<T, HalError>) -> Result<T, HalError> {
        if !self.is_writable() || self.home.as_ref().is_none_or(|w| w.first_lba() < MIN_STORE_FIRST_LBA) {
            return Err(HalError::NotFound);
        }
        f(&mut Home(self))
    }

    fn write_partition(&mut self, part: Partition, block: u64, buf: &[u8]) -> Result<(), HalError> {
        let mut lba = self.window(part).ok_or(HalError::NotFound)?.block_range(block, buf.len())?;
        self.ensure_online()?;
        for chunk in buf.chunks(self.xfer_bytes) {
            let nlb = (chunk.len() >> self.lba_shift) as u32;
            self.bounce.write(0, chunk);
            let (prp1, prp2) = self.bounce_prps(chunk.len())?;
            let Some(w) = self.window(part) else { return Err(HalError::Unsupported) };
            // `sqe_write` checks the range against the window once more: no Write outside it exists.
            let sqe = nvme::sqe_write(w, lba, nlb, prp1, prp2).ok_or(HalError::InvalidArg)?;
            self.exec_for(part, true, sqe, chunk.len() as u32, true)?;
            lba += u64::from(nlb);
        }
        Ok(())
    }

    fn flush_partition(&mut self, part: Partition) -> Result<(), HalError> {
        self.ensure_online()?;
        let w = self.window(part).ok_or(HalError::NotFound)?;
        let sqe = nvme::sqe_flush(w).ok_or(HalError::Unsupported)?;
        self.exec_for(part, true, sqe, 0, false).map(|_| ())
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
