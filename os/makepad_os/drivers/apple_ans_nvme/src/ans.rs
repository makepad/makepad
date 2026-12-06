//! The ANS2 controller: bring-up, linear-queue command submission, and the store-only
//! `BlockDevice`.

use alloc::vec::Vec;
use makepad_os_core::drv::{Clock, DmaAlloc, DmaMem};
use makepad_os_core::gpt::{self, GptRefusal, LbaRead, NsGeometry, WriteWindow};
use makepad_os_core::hal::HalError;
use makepad_os_core::nvme::{self, reg, Cap, IdentifyNamespace, Sqe, CC_EN, CC_IOCQES, CC_IOSQES, CQE_LEN, CSTS_RDY, PAGE_SIZE, SQE_LEN};
use makepad_os_core::store::{BlockDevice, STORE_BLOCK_SIZE};

use crate::mmio::{poll, MmioBus};
use crate::regs::*;

/// The bounce buffer: the largest transfer of one command.
pub const XFER_BYTES: usize = 128 * 1024;
/// How long the firmware may take to report it booted, and the controller to change state.
pub const BOOT_TIMEOUT_NS: u64 = 2_000_000_000;
const POLL_NS: u64 = 100_000;
const NSID: u32 = 1;

/// The ANS coprocessor's firmware. The kernel binds it to `apple_rtkit` (`Rtkit::boot` and
/// `set_iop_power(PWR_SLEEP)`) on the ANS mailbox.
pub trait Coprocessor {
    fn boot(&mut self) -> Result<(), HalError>;
    fn shutdown(&mut self) -> Result<(), HalError>;
}

/// What the driver may do to the disk.
#[derive(Debug)]
pub enum Access {
    /// The verified MakepadOS store partition: blocks are numbered inside it and writes are
    /// allowed there and nowhere else.
    Store(WriteWindow),
    /// Not a MakepadOS disk (macOS / APFS, another GPT, no GPT): the whole namespace reads,
    /// nothing writes.
    ReadOnly(GptRefusal),
}

struct Queue<B: DmaMem> {
    qid: u16,
    sq: B,
    cq: B,
    tcb: B,
    doorbell: u32,
    cq_head: u16,
    phase: u16,
    next_tag: u16,
}

impl<B: DmaMem> Queue<B> {
    fn new(qid: u16, sq: B, cq: B, tcb: B, doorbell: u32) -> Self {
        Self { qid, sq, cq, tcb, doorbell, cq_head: 0, phase: 1, next_tag: 0 }
    }
}

pub struct AnsNvme<M: MmioBus, A: DmaAlloc, C: Clock, P: Coprocessor> {
    mmio: M,
    dma: A,
    clock: C,
    coproc: P,
    admin: Queue<A::Buf>,
    io: Queue<A::Buf>,
    bounce: A::Buf,
    prp_list: A::Buf,
    dstrd: u8,
    timeout_ns: u64,
    lba_count: u64,
    lba_shift: u8,
    xfer_bytes: usize,
    access: Access,
}

impl<M: MmioBus, A: DmaAlloc, C: Clock, P: Coprocessor> AnsNvme<M, A, C, P> {
    /// Boots the coprocessor, brings the controller up with linear queues, identifies
    /// namespace 1 and examines its GPT to decide [`Access`].
    pub fn start(mmio: M, mut dma: A, clock: C, mut coproc: P) -> Result<Self, HalError> {
        coproc.boot()?;
        poll(&clock, BOOT_TIMEOUT_NS, POLL_NS, || mmio.r32(BOOT_STATUS) == BOOT_STATUS_OK)?;
        let cap = Cap::decode(mmio.r64(reg::CAP));
        let timeout_ns = cap.timeout_ns.max(BOOT_TIMEOUT_NS);

        // Disabled before its queues change.
        let cc = mmio.r32(reg::CC);
        if cc & CC_EN != 0 {
            mmio.w32(reg::CC, cc & !CC_EN);
        }
        poll(&clock, timeout_ns, POLL_NS, || mmio.r32(reg::CSTS) & CSTS_RDY == 0)?;

        let depth = u32::from(QUEUE_DEPTH);
        mmio.w32(MAX_PEND_CMDS_CTRL, depth << 16 | depth);
        mmio.w32(UNKNOWN_CTRL, mmio.r32(UNKNOWN_CTRL) & !UNKNOWN_CTRL_PRP_NULL_CHECK);
        mmio.w32(LINEAR_SQ_CTRL, LINEAR_SQ_CTRL_EN);

        let entries = usize::from(QUEUE_DEPTH);
        let mut alloc = |bytes| dma.alloc(bytes, false);
        let admin = Queue::new(0, alloc(entries * SQE_LEN)?, alloc(entries * CQE_LEN)?, alloc(entries * TCB_LEN)?, LINEAR_ASQ_DB);
        let io = Queue::new(1, alloc(entries * SQE_LEN)?, alloc(entries * CQE_LEN)?, alloc(entries * TCB_LEN)?, LINEAR_IOSQ_DB);
        let bounce = alloc(XFER_BYTES)?;
        let prp_list = alloc(PAGE_SIZE)?;
        if bounce.bus() % PAGE_SIZE as u64 != 0 || prp_list.bus() % PAGE_SIZE as u64 != 0 {
            return Err(HalError::UnalignedAddress);
        }

        mmio.w32(reg::AQA, (depth - 1) << 16 | (depth - 1));
        mmio.w64(reg::ASQ, admin.sq.bus());
        mmio.w64(reg::ACQ, admin.cq.bus());
        mmio.w32(NVMMU_NUM, depth - 1);
        mmio.w64(NVMMU_ASQ_TCB_BASE, admin.tcb.bus());
        mmio.w64(NVMMU_IOSQ_TCB_BASE, io.tcb.bus());
        mmio.w32(reg::CC, CC_EN | CC_IOSQES | CC_IOCQES);
        poll(&clock, timeout_ns, POLL_NS, || mmio.r32(reg::CSTS) & CSTS_RDY != 0)?;

        let mut ans = Self {
            mmio,
            dma,
            clock,
            coproc,
            admin,
            io,
            bounce,
            prp_list,
            dstrd: cap.dstrd,
            timeout_ns,
            lba_count: 0,
            lba_shift: 12,
            xfer_bytes: XFER_BYTES,
            access: Access::ReadOnly(GptRefusal::NoStorePartition),
        };
        ans.identify()?;
        ans.create_io_queues()?;
        ans.access = ans.examine();
        Ok(ans)
    }

    pub fn access(&self) -> &Access {
        &self.access
    }
    pub fn is_writable(&self) -> bool {
        matches!(self.access, Access::Store(_))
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

    /// Places `sqe` in its queue's next linear slot with its TCB, rings the doorbell with the
    /// tag, waits for the completion and retires the TCB. Returns completion dword 0.
    fn exec(&mut self, io_queue: bool, mut sqe: Sqe, bytes: u32, to_device: bool) -> Result<u32, HalError> {
        let q = if io_queue { &mut self.io } else { &mut self.admin };
        let tag = q.next_tag;
        q.next_tag = (tag + 1) % QUEUE_DEPTH;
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
        let flags = if bytes == 0 {
            0
        } else if to_device {
            TCB_DMA_TO_DEVICE
        } else {
            TCB_DMA_FROM_DEVICE
        };
        q.tcb.write(t + TCB_OPCODE, &[sqe.opcode(), flags, tag as u8]);
        q.tcb.w32(t + TCB_LENGTH, bytes);
        q.tcb.w64(t + TCB_PRP1, sqe.prp1);
        q.tcb.w64(t + TCB_PRP2, sqe.prp2);

        self.mmio.w32(q.doorbell, u32::from(tag));

        let slot = usize::from(q.cq_head) * CQE_LEN;
        let (cq, phase) = (&q.cq, q.phase);
        poll(&self.clock, self.timeout_ns, POLL_NS, || cq.r32(slot + 12) >> 16 & 1 == u32::from(phase))?;
        let dw0 = q.cq.r32(slot);
        let tail = q.cq.r32(slot + 12);
        let (cid, status) = (tail as u16, (tail >> 16) as u16);
        q.cq_head += 1;
        if q.cq_head == QUEUE_DEPTH {
            q.cq_head = 0;
            q.phase ^= 1;
        }
        self.mmio.w32(nvme::cq_head_doorbell(q.qid, self.dstrd), u32::from(q.cq_head));

        self.mmio.w32(NVMMU_TCB_INVAL, u32::from(tag));
        let tcb_stat = self.mmio.r32(NVMMU_TCB_STAT);
        q.tcb.write(t, &[0u8; TCB_LEN]);

        if cid != tag || status >> 1 != 0 || tcb_stat != 0 {
            return Err(HalError::Io);
        }
        Ok(dw0)
    }

    fn identify(&mut self) -> Result<(), HalError> {
        let bus = self.bounce.bus();
        let ident = |cns: u32, nsid: u32| Sqe { cdw0: u32::from(nvme::ADMIN_IDENTIFY), nsid, prp1: bus, cdw10: [cns, 0, 0, 0, 0, 0], ..Sqe::default() };
        self.exec(false, ident(nvme::IDENTIFY_CNS_CONTROLLER, 0), PAGE_SIZE as u32, false)?;
        let mut b = [0u8; 4];
        self.bounce.read(76, &mut b);
        let mdts = b[1];
        if mdts != 0 {
            // MDTS counts in minimum pages (4 KiB): 2^mdts pages.
            self.xfer_bytes = XFER_BYTES.min(PAGE_SIZE << mdts.min(20));
        }
        if self.bounce.r32(516) < NSID {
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
        Ok(())
    }

    /// The GPT decides: a store window, or read-only with the reason.
    fn examine(&mut self) -> Access {
        let ns = NsGeometry { lba_count: self.lba_count, lba_shift: self.lba_shift };
        let mut scratch = Vec::new();
        scratch.resize(2usize << self.lba_shift, 0u8);
        match gpt::examine_namespace(&mut RawReader(self), NSID, &ns, &mut scratch) {
            Ok(w) => Access::Store(w),
            Err(why) => Access::ReadOnly(why),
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
    fn read_lbas(&mut self, mut lba: u64, buf: &mut [u8]) -> Result<(), HalError> {
        let lba_size = 1usize << self.lba_shift;
        if buf.len() % lba_size != 0 || lba.checked_add((buf.len() / lba_size) as u64).is_none_or(|end| end > self.lba_count) {
            return Err(HalError::InvalidArg);
        }
        for chunk in buf.chunks_mut(self.xfer_bytes) {
            let nlb = (chunk.len() >> self.lba_shift) as u32;
            let (prp1, prp2) = self.bounce_prps(chunk.len())?;
            self.exec(true, nvme::sqe_read(NSID, lba, nlb, prp1, prp2), chunk.len() as u32, false)?;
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
            Access::ReadOnly(_) => block << (12 - self.lba_shift),
        })
    }

    /// Shuts the controller down cleanly and puts the coprocessor to sleep.
    pub fn shutdown(&mut self) -> Result<(), HalError> {
        nvme::shutdown_registers(&self.mmio, &self.clock);
        self.coproc.shutdown()
    }

    /// Hands every DMA buffer back (after `shutdown`).
    pub fn release(self) -> A {
        let Self { mut dma, admin, io, bounce, prp_list, .. } = self;
        for q in [admin, io] {
            dma.free(q.sq);
            dma.free(q.cq);
            dma.free(q.tcb);
        }
        dma.free(bounce);
        dma.free(prp_list);
        dma
    }
}

/// The GPT examiner's view of the namespace: reads only.
struct RawReader<'a, M: MmioBus, A: DmaAlloc, C: Clock, P: Coprocessor>(&'a mut AnsNvme<M, A, C, P>);

impl<M: MmioBus, A: DmaAlloc, C: Clock, P: Coprocessor> LbaRead for RawReader<'_, M, A, C, P> {
    fn read(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), HalError> {
        self.0.read_lbas(lba, buf)
    }
}

impl<M: MmioBus, A: DmaAlloc, C: Clock, P: Coprocessor> BlockDevice for AnsNvme<M, A, C, P> {
    /// The store partition's blocks, or the whole namespace's on a read-only disk.
    fn block_count(&self) -> u64 {
        match &self.access {
            Access::Store(w) => w.blocks_4k(),
            Access::ReadOnly(_) => (self.lba_count << self.lba_shift) / STORE_BLOCK_SIZE as u64,
        }
    }

    fn read_blocks(&mut self, start_block: u64, buf: &mut [u8]) -> Result<(), HalError> {
        if buf.len() % STORE_BLOCK_SIZE != 0 {
            return Err(HalError::InvalidArg);
        }
        let lba = self.block_lba(start_block, (buf.len() / STORE_BLOCK_SIZE) as u64)?;
        self.read_lbas(lba, buf)
    }

    /// Writes inside the verified store partition only; refused (`Unsupported`) on any disk
    /// that has none.
    fn write_blocks(&mut self, start_block: u64, buf: &[u8]) -> Result<(), HalError> {
        if !self.is_writable() {
            return Err(HalError::Unsupported);
        }
        if buf.len() % STORE_BLOCK_SIZE != 0 {
            return Err(HalError::InvalidArg);
        }
        let mut lba = self.block_lba(start_block, (buf.len() / STORE_BLOCK_SIZE) as u64)?;
        for chunk in buf.chunks(self.xfer_bytes) {
            let nlb = (chunk.len() >> self.lba_shift) as u32;
            self.bounce.write(0, chunk);
            let (prp1, prp2) = self.bounce_prps(chunk.len())?;
            let Access::Store(w) = &self.access else { return Err(HalError::Unsupported) };
            // `sqe_write` checks the range against the window once more: no Write outside it exists.
            let sqe = nvme::sqe_write(w, lba, nlb, prp1, prp2).ok_or(HalError::InvalidArg)?;
            self.exec(true, sqe, chunk.len() as u32, true)?;
            lba += u64::from(nlb);
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), HalError> {
        let Access::Store(w) = &self.access else { return Ok(()) };
        let sqe = nvme::sqe_flush(w).ok_or(HalError::Unsupported)?;
        self.exec(true, sqe, 0, false).map(|_| ())
    }
}
