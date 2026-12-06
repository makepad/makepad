//! NVMe controller logic over `drv::{Mmio, DmaAlloc, Clock}`: lane 5A.
//!
//! One admin queue pair and one I/O queue pair, one command in flight per queue, PRP data
//! pointers. The kernel binds this to a mapped BAR0, the DMA pool and the interrupt's wake
//! word (`kernel/src/dev/nvme.rs`); the tests below run it against a mock controller.
//!
//! What can reach a device is closed twice over:
//! - `QueuePair::submit` takes only the opcodes of `ADMIN_OPCODES` and `NVM_OPCODES` (and, of
//!   Set Features, only the queue count). Format, Sanitize, Dataset Management (TRIM), Write
//!   Zeroes, firmware, security and namespace management have no path to a doorbell.
//! - A Write or a Flush is built only by `sqe_write` and `sqe_flush`, which take a
//!   `gpt::WriteWindow`; `sqe_write` refuses any LBA range that is not wholly inside it. A
//!   queue pair is built only inside `Controller`, so no other code can submit an entry of
//!   its own making.
//!
//! No wait here is unbounded: enabling and disabling wait `CAP.TO`, a command waits
//! `COMMAND_TIMEOUT_NS`. A controller that times out, reports a fatal status or answers with
//! the wrong command id is disabled before the error is returned, so it writes into no buffer
//! afterwards; `restart` brings it back.
//!
//! Cost: a command is one 64-byte entry, one doorbell write, and one wait per `POLL_NS` until
//! its completion; nothing allocates after `start`.
#![deny(unsafe_code)]

use crate::drv::{Clock, DmaAlloc, DmaMem, Mmio};
use crate::gpt::{self, GptRefusal, LbaRead, NsGeometry, WriteWindow};
use crate::hal::HalError;

/// Controller registers (BAR0).
pub mod reg {
    /// Capabilities: MQES 15:0, TO 31:24 (500 ms units), DSTRD 35:32, CSS 44:37, MPSMIN 51:48.
    pub const CAP: u32 = 0x00;
    pub const VS: u32 = 0x08;
    /// Configuration: EN 0, CSS 6:4, MPS 10:7, SHN 15:14, IOSQES 19:16, IOCQES 23:20.
    pub const CC: u32 = 0x14;
    /// Status: RDY 0, CFS 1, SHST 3:2.
    pub const CSTS: u32 = 0x1C;
    /// Admin queue attributes: ASQS 11:0, ACQS 27:16 (both zero-based).
    pub const AQA: u32 = 0x24;
    pub const ASQ: u32 = 0x28;
    pub const ACQ: u32 = 0x30;
    pub const DOORBELLS: u32 = 0x1000;
}

pub const CC_EN: u32 = 1 << 0;
pub const CC_SHN_MASK: u32 = 3 << 14;
pub const CC_SHN_NORMAL: u32 = 1 << 14;
/// Submission entries of 64 bytes (2^6) and completion entries of 16 bytes (2^4).
pub const CC_IOSQES: u32 = 6 << 16;
pub const CC_IOCQES: u32 = 4 << 20;
pub const CSTS_RDY: u32 = 1 << 0;
pub const CSTS_CFS: u32 = 1 << 1;
pub const CSTS_SHST_MASK: u32 = 3 << 2;
pub const CSTS_SHST_COMPLETE: u32 = 2 << 2;

pub const SQE_LEN: usize = 64;
pub const CQE_LEN: usize = 16;
pub const PAGE_SIZE: usize = 4096;
pub const ADMIN_QUEUE_ENTRIES: u16 = 64;
pub const IO_QUEUE_ENTRIES_MAX: u16 = 256;
/// Entries of one PRP list page.
pub const PRP_LIST_ENTRIES: usize = PAGE_SIZE / 8;
/// The largest transfer of one command, whatever the controller allows.
pub const MAX_TRANSFER_BYTES: usize = 2 << 20;
/// The MDTS value that gives `MAX_TRANSFER_BYTES`; a larger one changes nothing.
const MAX_MDTS_SHIFT: u32 = (MAX_TRANSFER_BYTES / PAGE_SIZE).trailing_zeros();
/// A command the controller has not answered for this long is given up.
pub const COMMAND_TIMEOUT_NS: u64 = 30_000_000_000;
/// How long a wait for a completion sleeps before it looks again without an interrupt.
pub const POLL_NS: u64 = 10_000_000;
const READY_POLL_NS: u64 = 1_000_000;
const CAP_TO_UNIT_NS: u64 = 500_000_000;

pub const ADMIN_OPCODES: [u8; 6] = [0x00 /*Delete SQ*/, 0x01 /*Create SQ*/, 0x04 /*Delete CQ*/, 0x05 /*Create CQ*/, 0x06 /*Identify*/, 0x09 /*Set Features*/];
pub const NVM_OPCODES: [u8; 3] = [0x00 /*Flush*/, 0x01 /*Write*/, 0x02 /*Read*/];
pub const ADMIN_CREATE_SQ: u8 = 0x01;
pub const ADMIN_CREATE_CQ: u8 = 0x05;
pub const ADMIN_IDENTIFY: u8 = 0x06;
pub const ADMIN_SET_FEATURES: u8 = 0x09;
pub const NVM_FLUSH: u8 = 0x00;
pub const NVM_WRITE: u8 = 0x01;
pub const NVM_READ: u8 = 0x02;
/// The one feature Set Features may set: the number of I/O queues.
pub const FEATURE_QUEUE_COUNT: u32 = 0x07;
pub const IDENTIFY_CNS_NAMESPACE: u32 = 0x00;
pub const IDENTIFY_CNS_CONTROLLER: u32 = 0x01;
pub const IDENTIFY_CNS_ACTIVE_LIST: u32 = 0x02;
/// The largest LBA count of one Read or Write (the field is 16 bits, zero-based).
pub const MAX_NLB: u32 = 1 << 16;

pub const fn sq_tail_doorbell(qid: u16, dstrd: u8) -> u32 {
    reg::DOORBELLS + 2 * qid as u32 * (4 << dstrd)
}

pub const fn cq_head_doorbell(qid: u16, dstrd: u8) -> u32 {
    reg::DOORBELLS + (2 * qid as u32 + 1) * (4 << dstrd)
}

/// The register block a controller with this `CAP` needs: up to the I/O queue's doorbells.
pub const fn bar_len_needed(cap: u64) -> u64 {
    cq_head_doorbell(1, Cap::decode(cap).dstrd) as u64 + 4
}

/// The fields of `CAP` the driver reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cap {
    /// Largest queue the controller supports, zero-based.
    pub mqes: u16,
    /// The bound on enabling and disabling.
    pub timeout_ns: u64,
    pub dstrd: u8,
    /// The NVM command set is supported.
    pub nvm: bool,
    /// Smallest page size as a shift above 4 KiB.
    pub mpsmin: u8,
}

impl Cap {
    pub const fn decode(cap: u64) -> Self {
        let to = (cap >> 24) & 0xFF;
        Self { mqes: cap as u16, timeout_ns: (if to == 0 { 1 } else { to }) * CAP_TO_UNIT_NS, dstrd: ((cap >> 32) & 0xF) as u8, nvm: cap & (1 << 37) != 0, mpsmin: ((cap >> 48) & 0xF) as u8 }
    }
}

/// A submission queue entry. `cdw0` holds the opcode in bits 7:0; `submit` puts the command
/// id in bits 31:16.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Sqe {
    pub cdw0: u32,
    pub nsid: u32,
    pub rsvd: u64,
    pub mptr: u64,
    pub prp1: u64,
    pub prp2: u64,
    pub cdw10: [u32; 6],
} // 64 B

/// A completion queue entry.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Cqe {
    pub dw0: u32,
    pub rsvd: u32,
    pub sq_head: u16,
    pub sq_id: u16,
    pub cid: u16,
    pub status: u16,
} // 16 B, phase = status & 1

impl Sqe {
    pub const fn opcode(&self) -> u8 {
        self.cdw0 as u8
    }

    fn put(&self, mem: &impl DmaMem, at: usize) {
        mem.w32(at, self.cdw0);
        mem.w32(at + 4, self.nsid);
        mem.w64(at + 8, self.rsvd);
        mem.w64(at + 16, self.mptr);
        mem.w64(at + 24, self.prp1);
        mem.w64(at + 32, self.prp2);
        for (i, word) in self.cdw10.iter().enumerate() {
            mem.w32(at + 40 + 4 * i, *word);
        }
    }
}

/// `opcode` is one this driver may send on an admin (`admin`) or an I/O queue.
pub fn opcode_allowed(opcode: u8, admin: bool) -> bool {
    if admin {
        ADMIN_OPCODES.contains(&opcode)
    } else {
        NVM_OPCODES.contains(&opcode)
    }
}

pub struct IdentifyController {
    /// Largest transfer as a shift above 4 KiB; 0 is no limit.
    pub mdts_shift: u8,
    pub nn: u32,
    pub volatile_write_cache: bool,
} // bytes 77, 516, 525

pub struct IdentifyNamespace {
    pub nsze: u64,
    pub lba_shift: u8,
    pub metadata_bytes: u16,
    pub protection: u8,
} // 0, FLBAS 26 -> LBAF 128+4n, DPS 29

impl IdentifyController {
    fn decode(mem: &impl DmaMem) -> Self {
        let mut b = [0u8; 4];
        mem.read(76, &mut b);
        let mdts_shift = b[1];
        let nn = mem.r32(516);
        mem.read(524, &mut b);
        Self { mdts_shift, nn, volatile_write_cache: b[1] & 1 != 0 }
    }
}

impl IdentifyNamespace {
    fn decode(mem: &impl DmaMem) -> Self {
        let mut b = [0u8; 4];
        mem.read(24, &mut b);
        // FLBAS: bits 3:0 are the format index, and with more than 16 formats (NLBAF, zero
        // based, above 15) bits 6:5 are its two high bits. Bit 4 says where metadata goes.
        let (nlbaf, flbas) = (b[1], b[2]);
        let format = usize::from(flbas & 0xF) | if nlbaf > 15 { usize::from((flbas >> 5) & 3) << 4 } else { 0 };
        mem.read(28, &mut b);
        let protection = b[1] & 7;
        let lbaf = mem.r32(128 + 4 * format);
        Self { nsze: mem.r64(0), lba_shift: (lbaf >> 16) as u8, metadata_bytes: lbaf as u16, protection }
    }
}

/// The geometry `gpt::examine` takes, or `Geometry` for a namespace MakepadOS never writes:
/// LBAs that are neither 512 B nor 4 KiB, metadata, or protection information.
pub fn ns_geometry(ns: &IdentifyNamespace) -> Result<NsGeometry, GptRefusal> {
    if (ns.lba_shift != 9 && ns.lba_shift != 12) || ns.metadata_bytes != 0 || ns.protection != 0 || ns.nsze == 0 {
        return Err(GptRefusal::Geometry);
    }
    Ok(NsGeometry { lba_count: ns.nsze, lba_shift: ns.lba_shift })
}

/// One submission queue with its completion queue. The command id is the slot the entry is
/// written to, and at most one command is in flight.
pub struct QueuePair<B: DmaMem> {
    sq: B,
    cq: B,
    entries: u16,
    sq_tail: u16,
    cq_head: u16,
    /// The phase bit the next new completion carries.
    phase: bool,
    qid: u16,
    /// The command id in flight.
    in_flight: Option<u16>,
}

impl<B: DmaMem> QueuePair<B> {
    fn new(sq: B, cq: B, entries: u16, qid: u16) -> Self {
        Self { sq, cq, entries, sq_tail: 0, cq_head: 0, phase: true, qid, in_flight: None }
    }

    /// Empties both queues: the controller was reset and starts at slot 0 again.
    fn reset(&mut self) {
        let zero = [0u8; SQE_LEN];
        for slot in 0..usize::from(self.entries) {
            self.sq.write(slot * SQE_LEN, &zero);
            self.cq.write(slot * CQE_LEN, &zero[..CQE_LEN]);
        }
        self.sq_tail = 0;
        self.cq_head = 0;
        self.phase = true;
        self.in_flight = None;
    }

    /// Writes `sqe` to the next slot and rings the doorbell. Returns the command id.
    /// Refuses opcodes off the allowlist (`Unsupported`), and a second command while one is
    /// in flight (`Io`).
    pub fn submit(&mut self, mmio: &impl Mmio, dstrd: u8, mut sqe: Sqe, admin: bool) -> Result<u16, HalError> {
        let opcode = sqe.opcode();
        if admin != (self.qid == 0) || !opcode_allowed(opcode, admin) {
            return Err(HalError::Unsupported);
        }
        if admin && opcode == ADMIN_SET_FEATURES && sqe.cdw10[0] & 0xFF != FEATURE_QUEUE_COUNT {
            return Err(HalError::Unsupported);
        }
        if self.in_flight.is_some() {
            return Err(HalError::Io);
        }
        let cid = self.sq_tail;
        sqe.cdw0 = u32::from(opcode) | u32::from(cid) << 16;
        sqe.put(&self.sq, usize::from(cid) * SQE_LEN);
        self.sq_tail = (self.sq_tail + 1) % self.entries;
        self.in_flight = Some(cid);
        mmio.w32(sq_tail_doorbell(self.qid, dstrd), u32::from(self.sq_tail));
        Ok(cid)
    }

    /// The next completion, if the controller posted one; its slot is given back.
    pub fn poll(&mut self, mmio: &impl Mmio, dstrd: u8) -> Option<Cqe> {
        let at = usize::from(self.cq_head) * CQE_LEN;
        // The controller writes the word with the phase bit last.
        let dw3 = self.cq.r32(at + 12);
        if (dw3 >> 16) & 1 != u32::from(self.phase) {
            return None;
        }
        let dw2 = self.cq.r32(at + 8);
        let cqe = Cqe { dw0: self.cq.r32(at), rsvd: self.cq.r32(at + 4), sq_head: dw2 as u16, sq_id: (dw2 >> 16) as u16, cid: dw3 as u16, status: (dw3 >> 16) as u16 };
        self.cq_head += 1;
        if self.cq_head == self.entries {
            self.cq_head = 0;
            self.phase = !self.phase;
        }
        self.in_flight = None;
        mmio.w32(cq_head_doorbell(self.qid, dstrd), u32::from(self.cq_head));
        Some(cqe)
    }
}

fn rw_sqe(opcode: u8, nsid: u32, slba: u64, nlb: u32, prp1: u64, prp2: u64) -> Sqe {
    Sqe { cdw0: u32::from(opcode), nsid, prp1, prp2, cdw10: [slba as u32, (slba >> 32) as u32, nlb.wrapping_sub(1) & 0xFFFF, 0, 0, 0], ..Sqe::default() }
}

/// A Read of `nlb` LBAs (1..=`MAX_NLB`) from `slba`.
pub fn sqe_read(nsid: u32, slba: u64, nlb: u32, prp1: u64, prp2: u64) -> Sqe {
    rw_sqe(NVM_READ, nsid, slba, nlb, prp1, prp2)
}

/// Is `w` on an NVMe namespace at all? A window made of an image (`gpt::NSID_NONE`) and the
/// broadcast id, which would name every namespace of the controller, are not.
fn window_nsid(w: &WriteWindow) -> Option<u32> {
    match w.nsid() {
        gpt::NSID_NONE | 0xFFFF_FFFF => None,
        nsid => Some(nsid),
    }
}

/// A Write of `nlb` LBAs at `slba` of the namespace the window was found on: the caller cannot
/// name another one. None outside the window: the only place opcode 0x01 is set.
pub fn sqe_write(w: &WriteWindow, slba: u64, nlb: u32, prp1: u64, prp2: u64) -> Option<Sqe> {
    let nsid = window_nsid(w)?;
    if nlb == 0 || nlb > MAX_NLB || !w.contains(slba, nlb) {
        return None;
    }
    Some(rw_sqe(NVM_WRITE, nsid, slba, nlb, prp1, prp2))
}

/// A Flush of the namespace the window is on, and of no other. The window is the proof that
/// MakepadOS writes there at all. None for a window that is on no namespace.
pub fn sqe_flush(w: &WriteWindow) -> Option<Sqe> {
    Some(Sqe { cdw0: u32::from(NVM_FLUSH), nsid: window_nsid(w)?, ..Sqe::default() })
}

/// PRP1/PRP2 for a transfer whose pages are `pages` (first may start mid-page). More than two
/// pages: entries go into `list` (one page, 512 entries) and PRP2 points at it.
pub fn build_prps(pages: &[u64], first_offset: u32, list: &impl DmaMem) -> Result<(u64, u64), HalError> {
    let page_mask = PAGE_SIZE as u64 - 1;
    if pages.is_empty() || first_offset as usize >= PAGE_SIZE || first_offset & 3 != 0 || pages.iter().any(|page| page & page_mask != 0) {
        return Err(HalError::InvalidArg);
    }
    let prp1 = pages[0] + u64::from(first_offset);
    match pages.len() {
        1 => Ok((prp1, 0)),
        2 => Ok((prp1, pages[1])),
        n => {
            if n - 1 > PRP_LIST_ENTRIES.min(list.len() / 8) || list.bus() & page_mask != 0 {
                return Err(HalError::InvalidArg);
            }
            for (i, page) in pages[1..].iter().enumerate() {
                list.w64(i * 8, *page);
            }
            Ok((prp1, list.bus()))
        }
    }
}

/// Clears `CC.EN` and waits until the controller says it stopped. Afterwards it touches no
/// memory it was given.
fn disable(mmio: &impl Mmio, clock: &impl Clock, timeout_ns: u64) -> Result<(), HalError> {
    let cc = mmio.r32(reg::CC);
    if cc & CC_EN != 0 {
        mmio.w32(reg::CC, cc & !CC_EN);
    }
    let deadline = clock.now_ns().saturating_add(timeout_ns);
    while mmio.r32(reg::CSTS) & CSTS_RDY != 0 {
        if clock.now_ns() > deadline {
            return Err(HalError::Io);
        }
        clock.wait(READY_POLL_NS);
    }
    Ok(())
}

/// A clean shutdown through the registers alone: `CC.SHN = 01`, wait for `CSTS.SHST = 10`,
/// then `CC.EN = 0`. Both waits are bounded by `CAP.TO`. For a caller that cannot take the
/// lock a `Controller` lives under (a kexec, with every other core parked).
pub fn shutdown_registers(mmio: &impl Mmio, clock: &impl Clock) {
    let timeout_ns = Cap::decode(mmio.r64(reg::CAP)).timeout_ns;
    let cc = mmio.r32(reg::CC);
    if cc & CC_EN != 0 && mmio.r32(reg::CSTS) & CSTS_CFS == 0 {
        mmio.w32(reg::CC, (cc & !CC_SHN_MASK) | CC_SHN_NORMAL);
        let deadline = clock.now_ns().saturating_add(timeout_ns);
        while mmio.r32(reg::CSTS) & CSTS_SHST_MASK != CSTS_SHST_COMPLETE && clock.now_ns() <= deadline {
            clock.wait(READY_POLL_NS);
        }
    }
    let _ = disable(mmio, clock, timeout_ns);
}

pub struct Controller<M: Mmio, A: DmaAlloc> {
    mmio: M,
    admin: QueuePair<A::Buf>,
    io: QueuePair<A::Buf>,
    dstrd: u8,
    /// `CAP.TO`: the bound on enabling and disabling.
    timeout_ns: u64,
    ident: IdentifyController,
    /// One page the Identify commands answer into.
    ident_buf: A::Buf,
    prp_list: A::Buf,
    /// Enabled and answering. Cleared when a command times out or the controller fails.
    live: bool,
}

impl<M: Mmio, A: DmaAlloc> Controller<M, A> {
    /// Resets the controller, gives it its queues and identifies it.
    pub fn start(mmio: M, dma: &mut A, clock: &impl Clock) -> Result<Self, HalError> {
        let cap = Cap::decode(mmio.r64(reg::CAP));
        // The NVM command set and 4 KiB pages: nothing else is driven here.
        if !cap.nvm || cap.mpsmin != 0 || cap.mqes == 0 {
            return Err(HalError::Unsupported);
        }
        let io_entries = (u32::from(cap.mqes) + 1).min(u32::from(IO_QUEUE_ENTRIES_MAX)) as u16;
        // The controller may still run queues of an earlier owner: stop it before any memory
        // is allocated for it.
        disable(&mmio, clock, cap.timeout_ns)?;

        let sizes = [
            usize::from(ADMIN_QUEUE_ENTRIES) * SQE_LEN,
            usize::from(ADMIN_QUEUE_ENTRIES) * CQE_LEN,
            usize::from(io_entries) * SQE_LEN,
            usize::from(io_entries) * CQE_LEN,
            PAGE_SIZE,
            PAGE_SIZE,
        ];
        let mut bufs: [Option<A::Buf>; 6] = [None, None, None, None, None, None];
        for (slot, bytes) in bufs.iter_mut().zip(sizes) {
            // Queues and PRP lists start on a page boundary.
            match dma.alloc(bytes.next_multiple_of(PAGE_SIZE), false) {
                Ok(buf) if buf.bus() % PAGE_SIZE as u64 == 0 => *slot = Some(buf),
                Ok(buf) => dma.free(buf),
                Err(_) => {}
            }
        }
        let [Some(admin_sq), Some(admin_cq), Some(io_sq), Some(io_cq), Some(ident_buf), Some(prp_list)] = bufs else {
            for buf in bufs.into_iter().flatten() {
                dma.free(buf);
            }
            return Err(HalError::OutOfMemory);
        };
        let mut this = Self {
            mmio,
            admin: QueuePair::new(admin_sq, admin_cq, ADMIN_QUEUE_ENTRIES, 0),
            io: QueuePair::new(io_sq, io_cq, io_entries, 1),
            dstrd: cap.dstrd,
            timeout_ns: cap.timeout_ns,
            ident: IdentifyController { mdts_shift: 0, nn: 0, volatile_write_cache: false },
            ident_buf,
            prp_list,
            live: false,
        };
        match this.bring_up(clock) {
            Ok(()) => Ok(this),
            Err(e) => {
                this.release(dma, clock);
                Err(e)
            }
        }
    }

    /// Stops the controller and gives its buffers back. A controller that does not confirm it
    /// stopped (`CSTS.RDY` stays set) may still read its queues and write completions: then
    /// the buffers are not freed but forgotten, so nothing else is ever put in their frames,
    /// and the answer is false. The caller takes bus mastering from such a device.
    pub fn release(mut self, dma: &mut A, clock: &impl Clock) -> bool {
        let quiet = self.fail(clock);
        for buf in [self.admin.sq, self.admin.cq, self.io.sq, self.io.cq, self.ident_buf, self.prp_list] {
            if quiet {
                dma.free(buf);
            } else {
                core::mem::forget(buf);
            }
        }
        quiet
    }

    /// Resets the controller and brings it up again with the queues it already has: after a
    /// command timed out. Nothing is allocated.
    pub fn restart(&mut self, clock: &impl Clock) -> Result<(), HalError> {
        self.bring_up(clock)
    }

    fn bring_up(&mut self, clock: &impl Clock) -> Result<(), HalError> {
        self.live = false;
        disable(&self.mmio, clock, self.timeout_ns)?;
        self.admin.reset();
        self.io.reset();
        let admin_last = u32::from(ADMIN_QUEUE_ENTRIES) - 1;
        self.mmio.w32(reg::AQA, admin_last << 16 | admin_last);
        self.mmio.w64(reg::ASQ, self.admin.sq.bus());
        self.mmio.w64(reg::ACQ, self.admin.cq.bus());
        self.mmio.w32(reg::CC, CC_EN | CC_IOSQES | CC_IOCQES);
        let deadline = clock.now_ns().saturating_add(self.timeout_ns);
        loop {
            let csts = self.mmio.r32(reg::CSTS);
            if csts & CSTS_CFS != 0 || (csts & CSTS_RDY == 0 && clock.now_ns() > deadline) {
                self.fail(clock);
                return Err(HalError::Io);
            }
            if csts & CSTS_RDY != 0 {
                break;
            }
            clock.wait(READY_POLL_NS);
        }
        self.live = true;
        let configured = self.configure(clock);
        if configured.is_err() {
            self.fail(clock);
        }
        configured
    }

    /// Identify Controller, one I/O queue pair asked for, then created (the completion queue
    /// first, with its interrupt on vector 0).
    fn configure(&mut self, clock: &impl Clock) -> Result<(), HalError> {
        self.identify(clock, IDENTIFY_CNS_CONTROLLER, 0)?;
        self.ident = IdentifyController::decode(&self.ident_buf);
        // Zero-based: 1 submission and 1 completion queue.
        self.exec(clock, false, Sqe { cdw0: u32::from(ADMIN_SET_FEATURES), cdw10: [FEATURE_QUEUE_COUNT, 0, 0, 0, 0, 0], ..Sqe::default() })?;
        let size = (u32::from(self.io.entries) - 1) << 16 | u32::from(self.io.qid);
        // Physically contiguous (bit 0) and interrupts enabled (bit 1), vector 0.
        self.exec(clock, false, Sqe { cdw0: u32::from(ADMIN_CREATE_CQ), prp1: self.io.cq.bus(), cdw10: [size, 0b11, 0, 0, 0, 0], ..Sqe::default() })?;
        // Physically contiguous, completions to queue 1.
        self.exec(clock, false, Sqe { cdw0: u32::from(ADMIN_CREATE_SQ), prp1: self.io.sq.bus(), cdw10: [size, u32::from(self.io.qid) << 16 | 1, 0, 0, 0, 0], ..Sqe::default() })?;
        Ok(())
    }

    fn identify(&mut self, clock: &impl Clock, cns: u32, nsid: u32) -> Result<(), HalError> {
        self.exec(clock, false, Sqe { cdw0: u32::from(ADMIN_IDENTIFY), nsid, prp1: self.ident_buf.bus(), cdw10: [cns, 0, 0, 0, 0, 0], ..Sqe::default() }).map(|_| ())
    }

    /// Stops the controller for good or until `restart`. False when it did not confirm it
    /// stopped.
    fn fail(&mut self, clock: &impl Clock) -> bool {
        self.live = false;
        disable(&self.mmio, clock, self.timeout_ns).is_ok()
    }

    /// One command and its completion. An error status is `Io` and the controller stays up;
    /// no answer in `COMMAND_TIMEOUT_NS`, a fatal status or a wrong command id is `Io` with
    /// the controller disabled (`is_live` is false).
    fn exec(&mut self, clock: &impl Clock, io: bool, sqe: Sqe) -> Result<Cqe, HalError> {
        if !self.live {
            return Err(HalError::Io);
        }
        let queue = if io { &mut self.io } else { &mut self.admin };
        let cid = queue.submit(&self.mmio, self.dstrd, sqe, !io)?;
        let deadline = clock.now_ns().saturating_add(COMMAND_TIMEOUT_NS);
        let answer = loop {
            if let Some(cqe) = queue.poll(&self.mmio, self.dstrd) {
                break Some(cqe);
            }
            if self.mmio.r32(reg::CSTS) & CSTS_CFS != 0 || clock.now_ns() > deadline {
                break None;
            }
            clock.wait(POLL_NS);
        };
        match answer {
            Some(cqe) if cqe.cid == cid && cqe.status >> 1 == 0 => Ok(cqe),
            Some(cqe) if cqe.cid == cid => Err(HalError::Io),
            _ => {
                self.fail(clock);
                Err(HalError::Io)
            }
        }
    }

    /// Calls `each` with every active namespace. Cost: two Identify commands a namespace.
    pub fn namespaces(&mut self, clock: &impl Clock, mut each: impl FnMut(u32, IdentifyNamespace)) -> Result<(), HalError> {
        let mut after = 0u32;
        // The active list answers with the ids above `after`, in order; the next id is its
        // first word. The namespace's own Identify reuses the page, so the list is asked again.
        while after < 0xFFFF_FFFE {
            self.identify(clock, IDENTIFY_CNS_ACTIVE_LIST, after)?;
            let nsid = self.ident_buf.r32(0);
            if nsid <= after || nsid >= 0xFFFF_FFFF {
                break;
            }
            self.identify(clock, IDENTIFY_CNS_NAMESPACE, nsid)?;
            let ns = IdentifyNamespace::decode(&self.ident_buf);
            if ns.nsze != 0 {
                each(nsid, ns);
            }
            after = nsid;
        }
        Ok(())
    }

    /// Reads `nlb` LBAs from `slba` into the pages `prp1`/`prp2` name (`build_prps`).
    pub fn read(&mut self, clock: &impl Clock, nsid: u32, slba: u64, nlb: u32, prp1: u64, prp2: u64) -> Result<(), HalError> {
        if nlb == 0 || nlb > MAX_NLB {
            return Err(HalError::InvalidArg);
        }
        self.exec(clock, true, sqe_read(nsid, slba, nlb, prp1, prp2)).map(|_| ())
    }

    /// Writes `nlb` LBAs at `slba`, all inside `w`, on the namespace `w` was found on.
    /// `InvalidArg` for any other range: nothing is sent then.
    pub fn write(&mut self, clock: &impl Clock, w: &WriteWindow, slba: u64, nlb: u32, prp1: u64, prp2: u64) -> Result<(), HalError> {
        let sqe = sqe_write(w, slba, nlb, prp1, prp2).ok_or(HalError::InvalidArg)?;
        self.exec(clock, true, sqe).map(|_| ())
    }

    /// Flushes the namespace `w` was found on.
    pub fn flush(&mut self, clock: &impl Clock, w: &WriteWindow) -> Result<(), HalError> {
        let sqe = sqe_flush(w).ok_or(HalError::InvalidArg)?;
        self.exec(clock, true, sqe).map(|_| ())
    }

    /// CC.SHN=01, wait SHST=10 (bounded), EN=0.
    pub fn shutdown(&mut self, clock: &impl Clock) {
        self.live = false;
        shutdown_registers(&self.mmio, clock);
    }

    pub fn is_live(&self) -> bool {
        self.live
    }

    pub fn identity(&self) -> &IdentifyController {
        &self.ident
    }

    /// The page `build_prps` puts the list of a transfer of more than two pages in.
    pub fn prp_list(&self) -> &A::Buf {
        &self.prp_list
    }

    /// The largest transfer of one command: min(1 << (12 + mdts), 2 MiB).
    pub fn max_transfer_bytes(&self) -> usize {
        match self.ident.mdts_shift {
            0 => MAX_TRANSFER_BYTES,
            // The shift is clamped first: a large MDTS would shift the page size out of the
            // word (to 0, or to a small wrapped value), not saturate.
            shift => (PAGE_SIZE << u32::from(shift).min(MAX_MDTS_SHIFT)).min(MAX_TRANSFER_BYTES),
        }
    }

    /// The NVMe version the controller reports (`VS`: major 31:16, minor 15:8).
    pub fn version(&self) -> u32 {
        self.mmio.r32(reg::VS)
    }
}

/// One namespace as `gpt::examine` reads it: Read commands into one page of DMA memory,
/// copied out from there.
pub struct NsReader<'a, M: Mmio, A: DmaAlloc, C: Clock> {
    pub ctrl: &'a mut Controller<M, A>,
    pub clock: &'a C,
    pub nsid: u32,
    pub lba_shift: u8,
    /// At least one LBA, starting on a page boundary.
    pub bounce: &'a A::Buf,
}

impl<M: Mmio, A: DmaAlloc, C: Clock> LbaRead for NsReader<'_, M, A, C> {
    fn read(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), HalError> {
        let lba_size = 1usize << self.lba_shift;
        // One page a command: PRP1 alone names it.
        let step = self.bounce.len().min(PAGE_SIZE) / lba_size * lba_size;
        if step == 0 || buf.len() % lba_size != 0 || self.bounce.bus() % PAGE_SIZE as u64 != 0 {
            return Err(HalError::InvalidArg);
        }
        let mut at = lba;
        for chunk in buf.chunks_mut(step) {
            let nlb = (chunk.len() >> self.lba_shift) as u32;
            self.ctrl.read(self.clock, self.nsid, at, nlb, self.bounce.bus(), 0)?;
            self.bounce.read(0, chunk);
            at += u64::from(nlb);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpt::testdisk::{disk_with, entry, examine_disk, examine_disk_as, MemDisk, ESP_TYPE_GUID};
    use crate::gpt::{examine, examine_namespace, MAKEPADOS_STORE_TYPE_GUID};
    use core::cell::{Cell, RefCell};
    use std::rc::Rc;
    use std::vec;
    use std::vec::Vec;

    /// The memory the driver and the mock controller share: bus address `ARENA_BASE` onwards.
    const ARENA_BASE: u64 = 0x1_2340_0000;
    const ARENA_LEN: usize = 96 * PAGE_SIZE;

    struct Arena {
        mem: RefCell<Vec<u8>>,
        next: Cell<usize>,
        live: Cell<usize>,
    }

    impl Arena {
        fn at(&self, bus: u64, len: usize) -> usize {
            let off = bus.checked_sub(ARENA_BASE).expect("a bus address below the arena") as usize;
            assert!(off + len <= ARENA_LEN, "a bus range of {len} bytes at {bus:#x} leaves the arena");
            off
        }
        fn read(&self, bus: u64, dst: &mut [u8]) {
            let off = self.at(bus, dst.len());
            dst.copy_from_slice(&self.mem.borrow()[off..off + dst.len()]);
        }
        fn write(&self, bus: u64, src: &[u8]) {
            let off = self.at(bus, src.len());
            self.mem.borrow_mut()[off..off + src.len()].copy_from_slice(src);
        }
        fn r32(&self, bus: u64) -> u32 {
            let mut b = [0; 4];
            self.read(bus, &mut b);
            u32::from_le_bytes(b)
        }
        fn r64(&self, bus: u64) -> u64 {
            let mut b = [0; 8];
            self.read(bus, &mut b);
            u64::from_le_bytes(b)
        }
    }

    struct MockBuf {
        arena: Rc<Arena>,
        bus: u64,
        len: usize,
    }

    impl DmaMem for MockBuf {
        fn bus(&self) -> u64 {
            self.bus
        }
        fn len(&self) -> usize {
            self.len
        }
        fn read(&self, off: usize, dst: &mut [u8]) {
            assert!(off + dst.len() <= self.len, "a read past the buffer");
            self.arena.read(self.bus + off as u64, dst)
        }
        fn write(&self, off: usize, src: &[u8]) {
            assert!(off + src.len() <= self.len, "a write past the buffer");
            self.arena.write(self.bus + off as u64, src)
        }
        fn r32(&self, off: usize) -> u32 {
            self.arena.r32(self.bus + off as u64)
        }
        fn w32(&self, off: usize, v: u32) {
            self.write(off, &v.to_le_bytes())
        }
        fn r64(&self, off: usize) -> u64 {
            self.arena.r64(self.bus + off as u64)
        }
        fn w64(&self, off: usize, v: u64) {
            self.write(off, &v.to_le_bytes())
        }
    }

    /// Hands out whole pages of the arena, never twice.
    struct MockDma {
        arena: Rc<Arena>,
        /// Allocations still allowed (a test of the out-of-memory path).
        budget: usize,
    }

    impl DmaAlloc for MockDma {
        type Buf = MockBuf;
        fn alloc(&mut self, bytes: usize, _below_4g: bool) -> Result<MockBuf, HalError> {
            let len = bytes.next_multiple_of(PAGE_SIZE);
            let at = self.arena.next.get();
            if self.budget == 0 || at + len > ARENA_LEN {
                return Err(HalError::OutOfMemory);
            }
            self.budget -= 1;
            self.arena.next.set(at + len);
            self.arena.live.set(self.arena.live.get() + 1);
            Ok(MockBuf { arena: self.arena.clone(), bus: ARENA_BASE + at as u64, len: bytes })
        }
        fn free(&mut self, _buf: MockBuf) {
            self.arena.live.set(self.arena.live.get() - 1);
        }
    }

    /// Time that passes only while the driver waits.
    struct MockClock {
        now: Cell<u64>,
    }

    impl Clock for MockClock {
        fn now_ns(&self) -> u64 {
            self.now.get()
        }
        fn wait(&self, ns: u64) {
            self.now.set(self.now.get() + ns);
        }
    }

    #[derive(Clone, Copy, PartialEq, Debug)]
    enum Fault {
        None,
        /// `CSTS.RDY` never rises.
        NeverReady,
        /// `CSTS.CFS` rises on enable.
        FatalOnEnable,
        /// Commands are taken and never answered.
        Stall,
        /// As `Stall`, and `CSTS.CFS` rises.
        FatalOnCommand,
        /// Completions carry another command id.
        WrongCid,
        /// `CSTS.RDY` stays set when `CC.EN` is cleared: the controller never confirms it
        /// stopped.
        StuckReady,
    }

    #[derive(Default)]
    struct QueueState {
        sq: u64,
        cq: u64,
        entries: u32,
        sq_head: u32,
        cq_tail: u32,
        phase: bool,
    }

    struct Dev {
        cap: u64,
        cc: u32,
        csts: u32,
        aqa: u32,
        asq: u64,
        acq: u64,
        queues: [QueueState; 2],
        disk: MemDisk,
        mdts: u8,
        vwc: bool,
        /// The index of the namespace's current LBA format; above 15 the namespace has
        /// `format + 1` formats and FLBAS carries the index's high bits.
        format: u8,
        fault: Fault,
        /// Every command taken off a queue: `(admin, opcode)`.
        seen: Vec<(bool, u8)>,
        /// The namespace of every I/O command taken off the queue: `(opcode, nsid)`.
        io_nsids: Vec<(u8, u32)>,
        flushes: u32,
        enables: u32,
        queue_count_asked: Option<u32>,
    }

    /// The controller: registers on `Mmio`, queues and data in the arena, one namespace (1)
    /// on `disk`.
    struct MockNvme {
        arena: Rc<Arena>,
        dev: RefCell<Dev>,
    }

    /// MQES 1023, TO 3 (1.5 s), DSTRD `dstrd`, the NVM command set, MPSMIN 0.
    fn mock_cap(dstrd: u8) -> u64 {
        1023 | 3 << 24 | u64::from(dstrd) << 32 | 1 << 37
    }

    const STATUS_INVALID_OPCODE: u16 = 0x01;
    const STATUS_INVALID_FIELD: u16 = 0x02;
    const STATUS_LBA_OUT_OF_RANGE: u16 = 0x80;

    impl MockNvme {
        fn new(arena: &Rc<Arena>, disk: MemDisk, dstrd: u8) -> Self {
            let dev = Dev {
                cap: mock_cap(dstrd),
                cc: 0,
                csts: 0,
                aqa: 0,
                asq: 0,
                acq: 0,
                queues: [QueueState::default(), QueueState::default()],
                disk,
                mdts: 5,
                vwc: true,
                format: 1,
                fault: Fault::None,
                seen: Vec::new(),
                io_nsids: Vec::new(),
                flushes: 0,
                enables: 0,
                queue_count_asked: None,
            };
            Self { arena: arena.clone(), dev: RefCell::new(dev) }
        }

        fn dstrd(&self) -> u8 {
            ((self.dev.borrow().cap >> 32) & 0xF) as u8
        }

        /// The bus addresses of the `bytes` a command's PRPs name.
        fn prp_pages(&self, prp1: u64, prp2: u64, bytes: usize) -> Vec<(u64, usize)> {
            let first = (PAGE_SIZE - (prp1 as usize % PAGE_SIZE)).min(bytes);
            let mut pieces = vec![(prp1, first)];
            let mut left = bytes - first;
            if left != 0 && left <= PAGE_SIZE {
                pieces.push((prp2, left));
            } else {
                let mut entry = 0;
                while left != 0 {
                    let piece = left.min(PAGE_SIZE);
                    pieces.push((self.arena.r64(prp2 + entry * 8), piece));
                    left -= piece;
                    entry += 1;
                }
            }
            pieces
        }

        /// Runs one command; the completion's `(dw0, status code)`.
        fn run(&self, dev: &mut Dev, admin: bool, sqe: [u32; 16]) -> (u32, u16) {
            let opcode = sqe[0] as u8;
            let nsid = sqe[1];
            let prp1 = u64::from(sqe[6]) | u64::from(sqe[7]) << 32;
            let prp2 = u64::from(sqe[8]) | u64::from(sqe[9]) << 32;
            dev.seen.push((admin, opcode));
            if !admin {
                dev.io_nsids.push((opcode, nsid));
            }
            if admin {
                match opcode {
                    ADMIN_IDENTIFY => {
                        let mut page = vec![0u8; PAGE_SIZE];
                        match sqe[10] & 0xFF {
                            IDENTIFY_CNS_CONTROLLER => {
                                page[77] = dev.mdts;
                                page[516..520].copy_from_slice(&1u32.to_le_bytes());
                                page[525] = u8::from(dev.vwc);
                            }
                            IDENTIFY_CNS_NAMESPACE if nsid == 1 => {
                                let lbas = (dev.disk.bytes.len() >> dev.disk.lba_shift) as u64;
                                page[0..8].copy_from_slice(&lbas.to_le_bytes());
                                page[8..16].copy_from_slice(&lbas.to_le_bytes());
                                // The current format is the last one; every format before it is
                                // a 4 KiB one with 8 bytes of metadata. NLBAF is zero based, and
                                // FLBAS holds the index in bits 3:0 and, past 16 formats, 6:5.
                                let format = usize::from(dev.format);
                                page[25] = dev.format;
                                page[26] = (dev.format & 0xF) | ((dev.format >> 4) & 3) << 5;
                                for other in 0..format {
                                    page[128 + 4 * other..132 + 4 * other].copy_from_slice(&(12u32 << 16 | 8).to_le_bytes());
                                }
                                page[128 + 4 * format..132 + 4 * format].copy_from_slice(&(u32::from(dev.disk.lba_shift) << 16).to_le_bytes());
                            }
                            IDENTIFY_CNS_ACTIVE_LIST => {
                                if nsid < 1 {
                                    page[0..4].copy_from_slice(&1u32.to_le_bytes());
                                }
                            }
                            _ => return (0, STATUS_INVALID_FIELD),
                        }
                        self.arena.write(prp1, &page);
                        (0, 0)
                    }
                    ADMIN_SET_FEATURES if sqe[10] & 0xFF == FEATURE_QUEUE_COUNT => {
                        dev.queue_count_asked = Some(sqe[11]);
                        (0, 0)
                    }
                    ADMIN_CREATE_CQ | ADMIN_CREATE_SQ if sqe[10] & 0xFFFF == 1 => {
                        let q = &mut dev.queues[1];
                        q.entries = (sqe[10] >> 16) + 1;
                        if opcode == ADMIN_CREATE_CQ {
                            q.cq = prp1;
                        } else {
                            q.sq = prp1;
                        }
                        (0, 0)
                    }
                    _ => (0, STATUS_INVALID_OPCODE),
                }
            } else {
                let shift = dev.disk.lba_shift;
                let slba = u64::from(sqe[10]) | u64::from(sqe[11]) << 32;
                let bytes = ((sqe[12] & 0xFFFF) as usize + 1) << shift;
                let at = (slba as usize) << shift;
                match opcode {
                    NVM_FLUSH if nsid == 1 => {
                        dev.flushes += 1;
                        (0, 0)
                    }
                    NVM_READ | NVM_WRITE if nsid == 1 => {
                        if at + bytes > dev.disk.bytes.len() {
                            return (0, STATUS_LBA_OUT_OF_RANGE);
                        }
                        if bytes > PAGE_SIZE << dev.mdts {
                            return (0, STATUS_INVALID_FIELD);
                        }
                        let mut done = 0;
                        for (bus, len) in self.prp_pages(prp1, prp2, bytes) {
                            let range = at + done..at + done + len;
                            if opcode == NVM_READ {
                                self.arena.write(bus, &dev.disk.bytes[range]);
                            } else {
                                self.arena.read(bus, &mut dev.disk.bytes[range]);
                            }
                            done += len;
                        }
                        (0, 0)
                    }
                    _ => (0, STATUS_INVALID_OPCODE),
                }
            }
        }

        /// The driver moved queue `qid`'s tail: take the new entries and answer them.
        fn ring(&self, qid: usize, tail: u32) {
            let mut guard = self.dev.borrow_mut();
            let dev = &mut *guard;
            while dev.queues[qid].sq_head != tail {
                let slot = dev.queues[qid].sq_head;
                let entries = dev.queues[qid].entries;
                let mut sqe = [0u32; 16];
                for (i, word) in sqe.iter_mut().enumerate() {
                    *word = self.arena.r32(dev.queues[qid].sq + u64::from(slot) * SQE_LEN as u64 + i as u64 * 4);
                }
                dev.queues[qid].sq_head = (slot + 1) % entries;
                match dev.fault {
                    Fault::Stall => continue,
                    Fault::FatalOnCommand => {
                        dev.csts |= CSTS_CFS;
                        continue;
                    }
                    _ => {}
                }
                let (dw0, code) = self.run(dev, qid == 0, sqe);
                let cid = (sqe[0] >> 16) as u16 ^ u16::from(dev.fault == Fault::WrongCid);
                let q = &mut dev.queues[qid];
                let at = q.cq + u64::from(q.cq_tail) * CQE_LEN as u64;
                let mut cqe = [0u8; CQE_LEN];
                cqe[0..4].copy_from_slice(&dw0.to_le_bytes());
                cqe[8..10].copy_from_slice(&(q.sq_head as u16).to_le_bytes());
                cqe[10..12].copy_from_slice(&(qid as u16).to_le_bytes());
                cqe[12..14].copy_from_slice(&cid.to_le_bytes());
                cqe[14..16].copy_from_slice(&(code << 1 | u16::from(q.phase)).to_le_bytes());
                self.arena.write(at, &cqe);
                q.cq_tail += 1;
                if q.cq_tail == q.entries {
                    q.cq_tail = 0;
                    q.phase = !q.phase;
                }
            }
        }
    }

    impl Mmio for MockNvme {
        fn r8(&self, _off: u32) -> u8 {
            unreachable!("the driver reads no byte register")
        }
        fn r16(&self, _off: u32) -> u16 {
            unreachable!("the driver reads no 16-bit register")
        }
        fn r32(&self, off: u32) -> u32 {
            let dev = self.dev.borrow();
            match off {
                reg::CAP => dev.cap as u32,
                0x04 => (dev.cap >> 32) as u32,
                reg::VS => 0x0001_0400,
                reg::CC => dev.cc,
                reg::CSTS => dev.csts,
                other => unreachable!("a read of register {other:#x}"),
            }
        }
        fn w8(&self, _off: u32, _v: u8) {
            unreachable!("the driver writes no byte register")
        }
        fn w16(&self, _off: u32, _v: u16) {
            unreachable!("the driver writes no 16-bit register")
        }
        fn w32(&self, off: u32, v: u32) {
            if off >= reg::DOORBELLS {
                let stride = 4u32 << self.dstrd();
                let n = (off - reg::DOORBELLS) / stride;
                assert!((off - reg::DOORBELLS) % stride == 0 && n < 4, "a write of {v:#x} to {off:#x}, which is no doorbell of queue 0 or 1");
                {
                    let dev = self.dev.borrow();
                    assert!(dev.cc & CC_EN != 0 && dev.csts & CSTS_RDY != 0, "a doorbell written while the controller is not ready");
                }
                // Odd doorbells are completion queue heads: the mock does not need them.
                if n % 2 == 0 {
                    self.ring(n as usize / 2, v);
                }
                return;
            }
            let mut guard = self.dev.borrow_mut();
            let dev = &mut *guard;
            match off {
                reg::CC => {
                    let was = dev.cc;
                    dev.cc = v;
                    if was & CC_EN == 0 && v & CC_EN != 0 {
                        assert_eq!(v, CC_EN | 6 << 16 | 4 << 20, "CC on enable: EN, IOSQES 6, IOCQES 4, everything else zero");
                        dev.enables += 1;
                        let entries = (dev.aqa & 0xFFF) + 1;
                        assert_eq!(dev.aqa >> 16, entries - 1, "both admin queues have the same size");
                        dev.queues = [QueueState { sq: dev.asq, cq: dev.acq, entries, sq_head: 0, cq_tail: 0, phase: true }, QueueState { phase: true, ..QueueState::default() }];
                        dev.csts = match dev.fault {
                            Fault::NeverReady => 0,
                            Fault::FatalOnEnable => CSTS_CFS,
                            _ => CSTS_RDY,
                        };
                    } else if was & CC_EN != 0 && v & CC_EN == 0 && !matches!(dev.fault, Fault::StuckReady) {
                        dev.csts = 0;
                    }
                    if v & CC_EN != 0 && v & CC_SHN_MASK == CC_SHN_NORMAL {
                        dev.csts = (dev.csts & !CSTS_SHST_MASK) | CSTS_SHST_COMPLETE;
                    }
                }
                reg::AQA => dev.aqa = v,
                reg::ASQ => dev.asq = (dev.asq & !0xFFFF_FFFF) | u64::from(v),
                0x2C => dev.asq = (dev.asq & 0xFFFF_FFFF) | u64::from(v) << 32,
                reg::ACQ => dev.acq = (dev.acq & !0xFFFF_FFFF) | u64::from(v),
                0x34 => dev.acq = (dev.acq & 0xFFFF_FFFF) | u64::from(v) << 32,
                other => unreachable!("a write of {v:#x} to register {other:#x}"),
            }
        }
    }

    const LBAS: u64 = 8192;
    const STORE_FIRST: u64 = 4096;
    const STORE_LAST: u64 = 8143;

    /// 4 MiB of 512 B LBAs: a foreign partition filled with a pattern, then the store's.
    fn test_disk() -> MemDisk {
        let mut disk = disk_with(LBAS, 9, &[entry(ESP_TYPE_GUID, 1, 2048, 4095), entry(MAKEPADOS_STORE_TYPE_GUID, 2, STORE_FIRST, STORE_LAST)]);
        for (i, byte) in disk.bytes[2048 * 512..4096 * 512].iter_mut().enumerate() {
            *byte = (i * 7 + i / 512) as u8;
        }
        disk
    }

    struct Rig {
        arena: Rc<Arena>,
        dma: MockDma,
        clock: MockClock,
    }

    fn rig() -> Rig {
        let arena = Rc::new(Arena { mem: RefCell::new(vec![0; ARENA_LEN]), next: Cell::new(0), live: Cell::new(0) });
        Rig { dma: MockDma { arena: arena.clone(), budget: usize::MAX }, arena, clock: MockClock { now: Cell::new(0) } }
    }

    fn pattern(len: usize, seed: u8) -> Vec<u8> {
        (0..len).map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed).wrapping_add((i >> 8) as u8)).collect()
    }

    #[test]
    fn nvme_register_and_struct_layouts_ok() {
        use core::mem::{offset_of, size_of};
        assert_eq!((size_of::<Sqe>(), size_of::<Cqe>()), (64, 16), "entry sizes");
        assert_eq!((offset_of!(Sqe, cdw0), offset_of!(Sqe, nsid), offset_of!(Sqe, rsvd), offset_of!(Sqe, mptr)), (0, 4, 8, 16), "the head of a submission entry");
        assert_eq!((offset_of!(Sqe, prp1), offset_of!(Sqe, prp2), offset_of!(Sqe, cdw10)), (24, 32, 40), "the data pointers and CDW10 of a submission entry");
        assert_eq!((offset_of!(Cqe, dw0), offset_of!(Cqe, sq_head), offset_of!(Cqe, sq_id), offset_of!(Cqe, cid), offset_of!(Cqe, status)), (0, 8, 10, 12, 14), "a completion entry");
        assert_eq!((reg::CAP, reg::VS, reg::CC, reg::CSTS, reg::AQA, reg::ASQ, reg::ACQ), (0x00, 0x08, 0x14, 0x1C, 0x24, 0x28, 0x30), "register offsets");
        assert_eq!((CC_EN, CC_SHN_NORMAL, CC_IOSQES, CC_IOCQES), (0x1, 0x4000, 0x6_0000, 0x40_0000), "CC fields");
        assert_eq!((CSTS_RDY, CSTS_CFS, CSTS_SHST_COMPLETE), (0x1, 0x2, 0x8), "CSTS fields");
        assert_eq!((sq_tail_doorbell(0, 0), cq_head_doorbell(0, 0), sq_tail_doorbell(1, 0), cq_head_doorbell(1, 0)), (0x1000, 0x1004, 0x1008, 0x100C), "doorbells with a 4-byte stride");
        assert_eq!((sq_tail_doorbell(1, 2), cq_head_doorbell(1, 2)), (0x1020, 0x1030), "doorbells with a 16-byte stride");
        assert_eq!((bar_len_needed(mock_cap(0)), bar_len_needed(mock_cap(2))), (0x1010, 0x1034), "the register block reaches the I/O queue's doorbells");

        // MQES 0x3FF, TO 0x0F, DSTRD 2, CSS NVM, MPSMIN 1.
        let cap = Cap::decode(0x0001_0020_0F00_03FF | 2 << 32);
        assert_eq!(cap, Cap { mqes: 0x3FF, timeout_ns: 7_500_000_000, dstrd: 2, nvm: true, mpsmin: 1 }, "CAP fields");
        assert_eq!(Cap::decode(0).timeout_ns, 500_000_000, "a zero CAP.TO still waits one unit");

        // An entry lands in the queue's memory field by field, little-endian.
        let r = rig();
        let mut dma = r.dma;
        let buf = dma.alloc(PAGE_SIZE, false).expect("a page");
        let sqe = Sqe { cdw0: 0x0102_0304, nsid: 0x0506_0708, rsvd: 0, mptr: 0, prp1: 0x1112_1314_1516_1718, prp2: 0x2122_2324_2526_2728, cdw10: [0x31, 0x32, 0x33, 0x34, 0x35, 0x36] };
        sqe.put(&buf, 64);
        let mut raw = [0u8; 64];
        buf.read(64, &mut raw);
        assert_eq!(raw[0..8], [4, 3, 2, 1, 8, 7, 6, 5], "CDW0 and the namespace id");
        assert_eq!(raw[24..40], [0x18, 0x17, 0x16, 0x15, 0x14, 0x13, 0x12, 0x11, 0x28, 0x27, 0x26, 0x25, 0x24, 0x23, 0x22, 0x21], "PRP1 at 24, PRP2 at 32");
        assert_eq!([raw[40], raw[44], raw[48], raw[52], raw[56], raw[60]], [0x31, 0x32, 0x33, 0x34, 0x35, 0x36], "CDW10..15 from 40");

        // Identify data: the bytes the driver reads.
        let mut page = vec![0u8; PAGE_SIZE];
        page[77] = 9;
        page[516..520].copy_from_slice(&0x0102u32.to_le_bytes());
        page[525] = 1;
        buf.write(0, &page);
        let c = IdentifyController::decode(&buf);
        assert_eq!((c.mdts_shift, c.nn, c.volatile_write_cache), (9, 0x0102, true), "Identify Controller: MDTS 77, NN 516, VWC 525");
        let mut page = vec![0u8; PAGE_SIZE];
        page[0..8].copy_from_slice(&0x1_0000_0001u64.to_le_bytes());
        page[26] = 0x12; // format 2, metadata at the end of the LBA
        page[29] = 0x0B; // protection type 3, first bytes
        page[128 + 8..128 + 12].copy_from_slice(&(12u32 << 16 | 8).to_le_bytes());
        buf.write(0, &page);
        let n = IdentifyNamespace::decode(&buf);
        assert_eq!((n.nsze, n.lba_shift, n.metadata_bytes, n.protection), (0x1_0000_0001, 12, 8, 3), "Identify Namespace: NSZE 0, FLBAS 26, LBAF 128+4n, DPS 29");
        assert_eq!(ns_geometry(&n).err(), Some(GptRefusal::Geometry), "metadata and protection information are refused");
        let plain = |lba_shift, metadata_bytes, protection, nsze| IdentifyNamespace { nsze, lba_shift, metadata_bytes, protection };
        assert!(ns_geometry(&plain(9, 0, 0, 100)).is_ok() && ns_geometry(&plain(12, 0, 0, 100)).is_ok(), "512 B and 4 KiB LBAs are taken");
        for (ns, why) in [(plain(10, 0, 0, 100), "1 KiB LBAs"), (plain(12, 8, 0, 100), "metadata"), (plain(9, 0, 1, 100), "protection information"), (plain(9, 0, 0, 0), "no LBAs")] {
            assert_eq!(ns_geometry(&ns).err(), Some(GptRefusal::Geometry), "{why}: refused");
        }
    }

    #[test]
    fn nvme_opcode_allowlist_is_exhaustive() {
        let r = rig();
        let mut dma = r.dma;
        let dev = MockNvme::new(&r.arena, MemDisk::new(64, 9), 0);
        dev.dev.borrow_mut().fault = Fault::Stall;
        let mut admin = QueuePair::new(dma.alloc(PAGE_SIZE, false).unwrap(), dma.alloc(PAGE_SIZE, false).unwrap(), 64, 0);
        let mut io = QueuePair::new(dma.alloc(PAGE_SIZE, false).unwrap(), dma.alloc(PAGE_SIZE, false).unwrap(), 64, 1);
        // Enable the mock so its doorbells take writes; it then swallows every command.
        dev.w32(reg::AQA, 63 << 16 | 63);
        dev.w64(reg::ASQ, admin.sq.bus());
        dev.w64(reg::ACQ, admin.cq.bus());
        dev.w32(reg::CC, CC_EN | CC_IOSQES | CC_IOCQES);
        dev.dev.borrow_mut().queues[1] = QueueState { sq: io.sq.bus(), cq: io.cq.bus(), entries: 64, sq_head: 0, cq_tail: 0, phase: true };

        let mut taken = [Vec::new(), Vec::new()];
        for opcode in 0..=255u8 {
            for (is_admin, queue) in [(true, &mut admin), (false, &mut io)] {
                // Set Features is the queue count; every other opcode goes out bare.
                let cdw10 = if is_admin && opcode == ADMIN_SET_FEATURES { [FEATURE_QUEUE_COUNT, 0, 0, 0, 0, 0] } else { [0; 6] };
                let before = dev.dev.borrow().queues[usize::from(!is_admin)].sq_head;
                match queue.submit(&dev, 0, Sqe { cdw0: u32::from(opcode), cdw10, ..Sqe::default() }, is_admin) {
                    Ok(_) => {
                        taken[usize::from(!is_admin)].push(opcode);
                        queue.in_flight = None; // the mock never answers: free the slot by hand
                    }
                    Err(e) => {
                        assert_eq!(e, HalError::Unsupported, "opcode {opcode:#04x} (admin {is_admin}) is refused as unsupported");
                        assert_eq!(dev.dev.borrow().queues[usize::from(!is_admin)].sq_head, before, "a refused opcode {opcode:#04x} rings no doorbell");
                    }
                }
            }
        }
        assert_eq!(taken[0], [0x00, 0x01, 0x04, 0x05, 0x06, 0x09], "the admin opcodes that reach the controller: Delete SQ, Create SQ, Delete CQ, Create CQ, Identify, Set Features");
        assert_eq!(taken[1], [0x00, 0x01, 0x02], "the NVM opcodes that reach the controller: Flush, Write, Read");
        for (opcode, name) in [(0x80, "Format NVM"), (0x84, "Sanitize"), (0x10, "Firmware Commit"), (0x11, "Firmware Download"), (0x81, "Security Send"), (0x82, "Security Receive"), (0x0D, "Namespace Management"), (0x15, "Namespace Attachment")] {
            assert!(!opcode_allowed(opcode, true), "{name} is not an admin opcode this driver can send");
        }
        for (opcode, name) in [(0x08, "Write Zeroes"), (0x09, "Dataset Management (TRIM)"), (0x04, "Write Uncorrectable"), (0x05, "Compare"), (0x0C, "Verify"), (0x19, "Copy"), (0x0D, "Reservation Register")] {
            assert!(!opcode_allowed(opcode, false), "{name} is not an NVM opcode this driver can send");
        }

        let features = |feature| Sqe { cdw0: u32::from(ADMIN_SET_FEATURES), cdw10: [feature, 0, 0, 0, 0, 0], ..Sqe::default() };
        for feature in (0..=0xFFu32).filter(|&f| f != FEATURE_QUEUE_COUNT) {
            assert_eq!(admin.submit(&dev, 0, features(feature), true), Err(HalError::Unsupported), "Set Features {feature:#04x} is refused");
        }
        assert_eq!(admin.submit(&dev, 0, Sqe { cdw0: u32::from(NVM_READ), ..Sqe::default() }, false), Err(HalError::Unsupported), "an NVM command on the admin queue is refused");
        assert_eq!(io.submit(&dev, 0, Sqe { cdw0: u32::from(ADMIN_IDENTIFY), ..Sqe::default() }, true), Err(HalError::Unsupported), "an admin command on the I/O queue is refused");
        assert!(io.submit(&dev, 0, Sqe { cdw0: u32::from(NVM_READ), ..Sqe::default() }, false).is_ok(), "a first Read is taken");
        assert_eq!(io.submit(&dev, 0, Sqe { cdw0: u32::from(NVM_READ), ..Sqe::default() }, false), Err(HalError::Io), "a second command while one is in flight is refused");
        let seen = dev.dev.borrow().seen.clone();
        assert!(seen.is_empty(), "the stalled mock ran nothing: {seen:?}");
    }

    #[test]
    fn nvme_write_sqe_needs_window_and_stays_inside() {
        let w = examine_disk(&mut test_disk()).expect("the test disk has a window");
        assert_eq!((w.first_lba(), w.last_lba()), (STORE_FIRST, STORE_LAST), "the window is the store partition");

        let sqe = sqe_write(&w, STORE_FIRST + 8, 16, 0x1000, 0x2000).expect("a write inside the window");
        assert_eq!((sqe.opcode(), sqe.nsid, sqe.prp1, sqe.prp2), (0x01, 1, 0x1000, 0x2000), "opcode Write, the namespace and both PRPs");
        assert_eq!(sqe.cdw10, [(STORE_FIRST + 8) as u32, 0, 15, 0, 0, 0], "SLBA in CDW10/11, the zero-based count in CDW12, no other bit");
        assert!(sqe_write(&w, STORE_FIRST, (STORE_LAST - STORE_FIRST + 1) as u32, 0, 0).is_some(), "the whole window in one write");
        assert!(sqe_write(&w, STORE_LAST, 1, 0, 0).is_some(), "the last LBA of the window");

        for (slba, nlb, why) in [
            (STORE_FIRST - 1, 1, "the LBA before the window"),
            (STORE_FIRST - 1, 2, "a range that starts before the window"),
            (STORE_LAST, 2, "a range that ends after the window"),
            (STORE_LAST + 1, 1, "the LBA after the window"),
            (0, 1, "the protective MBR"),
            (1, 1, "the primary GPT header"),
            (2048, 8, "another partition"),
            (LBAS - 1, 1, "the backup GPT header"),
            (STORE_FIRST, 0, "an empty write"),
            (STORE_FIRST, MAX_NLB + 1, "more LBAs than a command holds"),
            (u64::MAX, 1, "the last LBA there is"),
            (u64::MAX - 3, 8, "a range that wraps around"),
        ] {
            assert!(sqe_write(&w, slba, nlb, 0x1000, 0).is_none(), "{why}: no Write entry is built");
        }

        let read = sqe_read(1, 0x1_0000_0002, MAX_NLB, 0x3000, 0);
        assert_eq!((read.opcode(), read.cdw10), (0x02, [2, 1, 0xFFFF, 0, 0, 0]), "a Read of 65536 LBAs above 4 G LBAs");
        let flush = sqe_flush(&w).expect("a Flush of the window's namespace");
        assert_eq!((flush.opcode(), flush.nsid, flush.prp1, flush.cdw10), (0x00, 1, 0, [0; 6]), "a Flush names only its namespace");
    }

    #[test]
    fn nvme_write_and_flush_name_only_the_windows_namespace() {
        // The namespace is the window's: neither builder takes one from its caller.
        let on_7 = examine_disk_as(&mut test_disk(), 7).expect("the test disk as namespace 7");
        assert_eq!(sqe_write(&on_7, STORE_FIRST, 8, 0x1000, 0).map(|sqe| sqe.nsid), Some(7), "a Write goes to the namespace its window was found on");
        assert_eq!(sqe_flush(&on_7).map(|sqe| sqe.nsid), Some(7), "and so does a Flush");
        // A window that is on no namespace, or on all of them, builds nothing.
        let (mut disk, mut scratch) = (test_disk(), [0u8; 1024]);
        let ns = disk.geometry();
        let image = examine(&mut disk, &ns, &mut scratch).expect("the test disk as an image");
        let every = examine_disk_as(&mut test_disk(), 0xFFFF_FFFF).expect("the test disk under the broadcast id");
        for (w, why) in [(&image, "an image's window"), (&every, "the broadcast namespace id")] {
            assert!(sqe_write(w, STORE_FIRST, 8, 0x1000, 0).is_none() && sqe_flush(w).is_none(), "{why}: no Write and no Flush is built");
        }

        // On a controller: the mock's only namespace is 1, with the same table on it as the
        // disk the windows above were found on. A window of another namespace cannot be
        // pointed at it.
        let r = rig();
        let (mut dma, clock) = (r.dma, r.clock);
        let mut ctrl = Controller::start(MockNvme::new(&r.arena, test_disk(), 0), &mut dma, &clock).expect("the mock controller starts");
        let data = dma.alloc(PAGE_SIZE, false).expect("a data page");
        data.write(0, &pattern(PAGE_SIZE, 0x77));
        let before = ctrl.mmio.dev.borrow().disk.clone();
        assert_eq!(ctrl.write(&clock, &on_7, STORE_FIRST, 8, data.bus(), 0), Err(HalError::Io), "the controller has no namespace 7");
        assert_eq!(ctrl.flush(&clock, &on_7), Err(HalError::Io), "nor one to flush");
        for w in [&image, &every] {
            assert_eq!(ctrl.write(&clock, w, STORE_FIRST, 8, data.bus(), 0), Err(HalError::InvalidArg), "a window on no namespace sends no Write");
            assert_eq!(ctrl.flush(&clock, w), Err(HalError::InvalidArg), "and no Flush");
        }
        {
            let dev = ctrl.mmio.dev.borrow();
            assert_eq!(dev.io_nsids, [(NVM_WRITE, 7), (NVM_FLUSH, 7)], "only the window's own namespace was ever named");
            assert!(dev.disk.bytes == before.bytes && dev.flushes == 0, "namespace 1 was neither written nor flushed");
        }
        let on_1 = examine_disk(&mut test_disk()).expect("the test disk as namespace 1");
        ctrl.write(&clock, &on_1, STORE_FIRST, 8, data.bus(), 0).expect("the window of namespace 1 writes it");
        assert_eq!(ctrl.mmio.dev.borrow().io_nsids.last(), Some(&(NVM_WRITE, 1)), "that Write names namespace 1");
        assert!(ctrl.release(&mut dma, &clock), "the controller stopped");
        dma.free(data);
        assert_eq!(r.arena.live.get(), 0, "every buffer was given back");
    }

    #[test]
    fn nvme_format_index_above_15_and_stuck_controller_ok() {
        // 18 LBA formats, the current one is 17: FLBAS 0x21 (index bits 3:0 = 1, bits 6:5 = 1).
        // Format 1 is a 4 KiB one with metadata, which a decode of the low bits alone lands on.
        let r = rig();
        let (mut dma, clock) = (r.dma, r.clock);
        let dev = MockNvme::new(&r.arena, test_disk(), 0);
        dev.dev.borrow_mut().format = 17;
        let mut ctrl = Controller::start(dev, &mut dma, &clock).expect("the mock controller starts");
        let mut found = Vec::new();
        ctrl.namespaces(&clock, |nsid, ns| found.push((nsid, ns))).expect("the namespaces are listed");
        let (nsid, ns) = &found[0];
        assert_eq!((*nsid, ns.lba_shift, ns.metadata_bytes), (1, 9, 0), "format 17 is the current one: 512 B LBAs, no metadata");
        let geometry = ns_geometry(ns).expect("format 17 is taken");
        let bounce = dma.alloc(PAGE_SIZE, false).expect("a bounce page");
        let mut scratch = vec![0u8; 1024];
        let w = examine_namespace(&mut NsReader { ctrl: &mut ctrl, clock: &clock, nsid: 1, lba_shift: 9, bounce: &bounce }, 1, &geometry, &mut scratch).expect("the namespace is granted a window");
        assert_eq!((w.first_lba(), w.last_lba(), w.nsid()), (STORE_FIRST, STORE_LAST, 1), "the window found through format 17");

        // 16 formats or fewer: bits 6:5 of FLBAS are not part of the index.
        let mut page = vec![0u8; PAGE_SIZE];
        page[25] = 15;
        page[26] = 0x63;
        page[128 + 12..128 + 16].copy_from_slice(&(9u32 << 16).to_le_bytes());
        bounce.write(0, &page);
        assert_eq!(IdentifyNamespace::decode(&bounce).lba_shift, 9, "format 3 of 16, whatever bits 6:5 hold");

        // A transfer size the page size cannot be shifted by: the limit, not zero.
        for (mdts, bytes) in [(0u8, MAX_TRANSFER_BYTES), (1, 2 * PAGE_SIZE), (9, MAX_TRANSFER_BYTES), (10, MAX_TRANSFER_BYTES), (52, MAX_TRANSFER_BYTES), (64, MAX_TRANSFER_BYTES), (255, MAX_TRANSFER_BYTES)] {
            ctrl.ident.mdts_shift = mdts;
            assert_eq!(ctrl.max_transfer_bytes(), bytes, "MDTS {mdts}");
        }

        // The controller never confirms it stopped: its buffers are kept from the allocator.
        ctrl.mmio.dev.borrow_mut().fault = Fault::StuckReady;
        let held = r.arena.live.get();
        assert!(!ctrl.release(&mut dma, &clock), "a controller that stays ready did not stop");
        assert_eq!(r.arena.live.get(), held, "none of its six buffers was freed");
        dma.free(bounce);
        assert_eq!(r.arena.live.get(), 6, "only the caller's own page went back");
    }

    #[test]
    fn nvme_prp_one_two_and_list_pages() {
        let r = rig();
        let mut dma = r.dma;
        let list = dma.alloc(PAGE_SIZE, false).expect("a list page");
        let pages: Vec<u64> = (0..513u64).map(|i| 0x4000_0000 + i * 0x3000).collect();

        assert_eq!(build_prps(&pages[..1], 0, &list), Ok((0x4000_0000, 0)), "one page: PRP1 alone");
        assert_eq!(build_prps(&pages[..1], 0x200, &list), Ok((0x4000_0200, 0)), "one page from an offset");
        assert_eq!(build_prps(&pages[..2], 0xE00, &list), Ok((0x4000_0E00, 0x4000_3000)), "two pages: PRP2 is the second page");
        assert_eq!(list.r64(0), 0, "one and two pages write no list");

        assert_eq!(build_prps(&pages[..3], 0x200, &list), Ok((0x4000_0200, list.bus())), "three pages: PRP2 is the list");
        assert_eq!((list.r64(0), list.r64(8), list.r64(16)), (0x4000_3000, 0x4000_6000, 0), "the list holds the pages after the first");

        assert_eq!(build_prps(&pages, 0x800, &list), Ok((0x4000_0800, list.bus())), "513 pages: a 2 MiB transfer from mid-page fills the list");
        assert_eq!((list.r64(0), list.r64(511 * 8)), (pages[1], pages[512]), "the list's first and last entry");

        let mut too_many = pages.clone();
        too_many.push(0x5000_0000);
        assert_eq!(build_prps(&too_many, 0, &list), Err(HalError::InvalidArg), "514 pages do not fit one list page");
        assert_eq!(build_prps(&[], 0, &list), Err(HalError::InvalidArg), "no pages");
        assert_eq!(build_prps(&pages[..1], 4096, &list), Err(HalError::InvalidArg), "an offset of a whole page");
        assert_eq!(build_prps(&pages[..1], 0x201, &list), Err(HalError::InvalidArg), "an offset that is not a multiple of 4");
        assert_eq!(build_prps(&[0x4000_0000, 0x4000_3004], 0, &list), Err(HalError::InvalidArg), "a page address inside a page");
        let short = MockBuf { arena: r.arena.clone(), bus: list.bus(), len: 16 };
        assert_eq!(build_prps(&pages[..4], 0, &short), Err(HalError::InvalidArg), "a list buffer too short for the pages");
    }

    #[test]
    fn nvme_mock_start_identify_read_write_flush_roundtrip() {
        let r = rig();
        let (mut dma, clock) = (r.dma, r.clock);
        let before = test_disk();
        // A 16-byte doorbell stride, so a driver that assumed 4 would miss every doorbell.
        let mut ctrl = Controller::start(MockNvme::new(&r.arena, before.clone(), 2), &mut dma, &clock).expect("the controller starts");
        assert!(ctrl.is_live() && ctrl.version() == 0x0001_0400, "the controller is up and reports NVMe 1.4");
        assert_eq!((ctrl.identity().mdts_shift, ctrl.identity().nn, ctrl.identity().volatile_write_cache), (5, 1, true), "Identify Controller was read");
        assert_eq!(ctrl.max_transfer_bytes(), 128 << 10, "MDTS 5 is 128 KiB a command");
        assert_eq!(r.arena.live.get(), 6, "two queue pairs, the identify page and the PRP list");
        {
            let dev = ctrl.mmio.dev.borrow();
            assert_eq!(dev.queue_count_asked, Some(0), "one submission and one completion queue were asked for");
            assert_eq!((dev.queues[0].entries, dev.queues[1].entries), (64, 256), "64 admin entries; I/O queues of min(MQES + 1, 256)");
            assert_eq!((dev.queues[1].sq, dev.queues[1].cq), (ctrl.io.sq.bus(), ctrl.io.cq.bus()), "the I/O queues are where the driver put them");
            assert_eq!(dev.seen, [(true, ADMIN_IDENTIFY), (true, ADMIN_SET_FEATURES), (true, ADMIN_CREATE_CQ), (true, ADMIN_CREATE_SQ)], "the start sequence, the completion queue before the submission queue");
        }

        let mut found = Vec::new();
        ctrl.namespaces(&clock, |nsid, ns| found.push((nsid, ns))).expect("the namespaces are listed");
        assert_eq!(found.len(), 1, "one active namespace");
        let (nsid, ns) = &found[0];
        assert_eq!((*nsid, ns.nsze, ns.lba_shift, ns.metadata_bytes, ns.protection), (1, LBAS, 9, 0, 0), "namespace 1 in its current LBA format");
        let geometry = ns_geometry(ns).expect("512 B LBAs without metadata");

        // The GPT is examined through Read commands, and the window is the store partition.
        let bounce = dma.alloc(PAGE_SIZE, false).expect("a bounce page");
        let mut scratch = vec![0u8; 1024];
        let w = examine_namespace(&mut NsReader { ctrl: &mut ctrl, clock: &clock, nsid: 1, lba_shift: 9, bounce: &bounce }, 1, &geometry, &mut scratch).expect("the namespace is granted a window");
        assert_eq!((w.first_lba(), w.last_lba(), w.blocks_4k()), (STORE_FIRST, STORE_LAST, 506), "the window found on the device");
        assert!(ctrl.mmio.dev.borrow().seen.iter().all(|&(admin, opcode)| admin || opcode == NVM_READ), "examining the disk only reads it");

        // Three pages from mid-page: PRP1 with an offset and a list. 8 KiB + 512 B at block 3.
        let data = dma.alloc(3 * PAGE_SIZE, false).expect("data pages");
        let back = dma.alloc(3 * PAGE_SIZE, false).expect("read-back pages");
        let len = 2 * PAGE_SIZE + 512;
        let sent = pattern(len, 0x5A);
        data.write(0xE00, &sent);
        let pages = |buf: &MockBuf| [buf.bus(), buf.bus() + PAGE_SIZE as u64, buf.bus() + 2 * PAGE_SIZE as u64];
        let slba = w.lba_of_block(3);
        let (prp1, prp2) = build_prps(&pages(&data), 0xE00, ctrl.prp_list()).expect("PRPs for three pages");
        ctrl.write(&clock, &w, slba, (len >> 9) as u32, prp1, prp2).expect("a write inside the window");
        ctrl.flush(&clock, &w).expect("a flush");
        assert_eq!(ctrl.mmio.dev.borrow().flushes, 1, "the controller flushed once");
        let (prp1, prp2) = build_prps(&pages(&back), 0x200, ctrl.prp_list()).expect("PRPs for the read");
        ctrl.read(&clock, 1, slba, (len >> 9) as u32, prp1, prp2).expect("the read back");
        let mut got = vec![0u8; len];
        back.read(0x200, &mut got);
        assert!(got == sent, "what was written is read back through another PRP layout");

        // Two pages, then one: PRP2 as a page, PRP1 alone.
        let two = pattern(2 * PAGE_SIZE, 0x11);
        data.write(0, &two);
        ctrl.write(&clock, &w, w.lba_of_block(10), 16, data.bus(), data.bus() + PAGE_SIZE as u64).expect("a two-page write");
        ctrl.read(&clock, 1, w.lba_of_block(11), 8, back.bus(), 0).expect("a one-page read");
        let mut got = vec![0u8; PAGE_SIZE];
        back.read(0, &mut got);
        assert!(got == two[PAGE_SIZE..], "the second block of the two-page write, read through PRP1 alone");

        // Writes outside the window never reach the controller.
        let commands = ctrl.mmio.dev.borrow().seen.len();
        for (slba, nlb) in [(0, 1), (2048, 8), (STORE_FIRST - 8, 16), (STORE_LAST, 2), (LBAS - 1, 1)] {
            assert_eq!(ctrl.write(&clock, &w, slba, nlb, data.bus(), 0), Err(HalError::InvalidArg), "a write of {nlb} LBAs at {slba} is refused");
        }
        assert_eq!(ctrl.read(&clock, 1, 0, 0, back.bus(), 0), Err(HalError::InvalidArg), "an empty read is refused");
        assert_eq!(ctrl.mmio.dev.borrow().seen.len(), commands, "none of the refused commands was sent");
        assert_eq!(ctrl.read(&clock, 1, LBAS, 1, back.bus(), 0), Err(HalError::Io), "a read past the namespace is the controller's error");
        assert!(ctrl.is_live(), "an error status leaves the controller up");

        // More commands than the I/O queue has slots: both queues wrap and the phase flips.
        for round in 0..300u32 {
            ctrl.read(&clock, 1, 2048 + u64::from(round % 64), 1, back.bus(), 0).expect("a read after the queue wrapped");
        }
        back.read(0, &mut got[..512]);
        let lba = (2048 + 299 % 64) * 512;
        assert!(got[..512] == before.bytes[lba..lba + 512], "the last of 300 reads returned its LBA");

        // Everything outside the window is as it was; inside, only what was written changed.
        {
            let dev = ctrl.mmio.dev.borrow();
            let window = STORE_FIRST as usize * 512..(STORE_LAST as usize + 1) * 512;
            assert!(dev.disk.bytes[..window.start] == before.bytes[..window.start], "no byte before the window changed");
            assert!(dev.disk.bytes[window.end..] == before.bytes[window.end..], "no byte after the window changed");
            let at = slba as usize * 512;
            assert!(dev.disk.bytes[at..at + len] == sent, "the written LBAs hold the data");
            assert!(dev.seen.iter().all(|&(admin, opcode)| opcode_allowed(opcode, admin)), "every command the controller saw is on the allowlist");
            assert_eq!(dev.seen.iter().filter(|&&(admin, opcode)| !admin && opcode == NVM_WRITE).count(), 2, "exactly the two writes inside the window were sent");
        }

        ctrl.shutdown(&clock);
        {
            let dev = ctrl.mmio.dev.borrow();
            assert_eq!((dev.cc & CC_EN, dev.cc & CC_SHN_MASK, dev.csts & CSTS_RDY), (0, CC_SHN_NORMAL, 0), "shutdown was notified, then the controller disabled");
        }
        assert_eq!(ctrl.read(&clock, 1, 0, 1, back.bus(), 0), Err(HalError::Io), "a shut-down controller takes no command");
        ctrl.release(&mut dma, &clock);
        for buf in [bounce, data, back] {
            dma.free(buf);
        }
        assert_eq!(r.arena.live.get(), 0, "every buffer was given back");
    }

    #[test]
    fn nvme_timeout_and_cfs_are_errors_not_hangs() {
        let r = rig();
        let (mut dma, clock) = (r.dma, r.clock);
        let start = |fault: Fault, dma: &mut MockDma| {
            let dev = MockNvme::new(&r.arena, test_disk(), 0);
            dev.dev.borrow_mut().fault = fault;
            Controller::start(dev, dma, &clock)
        };

        // A controller that never becomes ready: an error after CAP.TO (1.5 s), nothing leaked.
        let t0 = clock.now_ns();
        assert_eq!(start(Fault::NeverReady, &mut dma).err(), Some(HalError::Io), "a controller that never becomes ready is an error");
        let waited = clock.now_ns() - t0;
        assert!((1_500_000_000..1_600_000_000).contains(&waited), "the wait for RDY took CAP.TO, not {waited} ns");
        assert_eq!(r.arena.live.get(), 0, "a failed start gives its buffers back");

        let t0 = clock.now_ns();
        assert_eq!(start(Fault::FatalOnEnable, &mut dma).err(), Some(HalError::Io), "a fatal status on enable is an error");
        assert!(clock.now_ns() - t0 < 10_000_000, "a fatal status is seen at once");
        assert_eq!(r.arena.live.get(), 0, "a failed start gives its buffers back");

        // Capabilities this driver does not take: no NVM command set, a larger minimum page.
        for (cap, why) in [(mock_cap(0) & !(1 << 37), "no NVM command set"), (mock_cap(0) | 1 << 48, "a minimum page of 8 KiB")] {
            let dev = MockNvme::new(&r.arena, test_disk(), 0);
            dev.dev.borrow_mut().cap = cap;
            assert_eq!(Controller::start(dev, &mut dma, &clock).err(), Some(HalError::Unsupported), "{why}: unsupported");
        }
        dma.budget = 3;
        assert_eq!(start(Fault::None, &mut dma).err(), Some(HalError::OutOfMemory), "no memory for the queues is an error");
        assert_eq!(r.arena.live.get(), 0, "the buffers it did get were given back");
        dma.budget = usize::MAX;

        let mut ctrl = start(Fault::None, &mut dma).expect("a healthy controller starts");
        let page = dma.alloc(PAGE_SIZE, false).expect("a page");

        // A command that is never answered: an error after 30 s, and the controller is stopped
        // before the error is returned, so it cannot write into the buffer later.
        ctrl.mmio.dev.borrow_mut().fault = Fault::Stall;
        let t0 = clock.now_ns();
        assert_eq!(ctrl.read(&clock, 1, 0, 1, page.bus(), 0), Err(HalError::Io), "an unanswered command is an error");
        let waited = clock.now_ns() - t0;
        assert!((COMMAND_TIMEOUT_NS..COMMAND_TIMEOUT_NS + 100_000_000).contains(&waited), "the command waited 30 s, not {waited} ns");
        assert!(!ctrl.is_live(), "a timed-out controller is not live");
        assert_eq!(ctrl.mmio.dev.borrow().cc & CC_EN, 0, "a timed-out controller was disabled");
        let t0 = clock.now_ns();
        assert_eq!(ctrl.read(&clock, 1, 0, 1, page.bus(), 0), Err(HalError::Io), "a controller that is not live takes no command");
        assert_eq!(clock.now_ns(), t0, "and refuses it without waiting");

        // A restart while it still stalls fails in bounded time; once it answers, it works.
        assert_eq!(ctrl.restart(&clock), Err(HalError::Io), "a restart of a controller that still stalls fails");
        assert!(!ctrl.is_live(), "and leaves it stopped");
        ctrl.mmio.dev.borrow_mut().fault = Fault::None;
        ctrl.restart(&clock).expect("the restart of a controller that answers again");
        assert_eq!(ctrl.mmio.dev.borrow().enables, 3, "each restart enabled the controller again");
        ctrl.read(&clock, 1, 0, 1, page.bus(), 0).expect("a read after the restart");
        let mut got = [0u8; 2];
        page.read(510, &mut got);
        assert_eq!(got, [0x55, 0xAA], "the read after the restart returned LBA 0");

        // A fatal status while a command is out: an error at once, not after 30 s.
        ctrl.mmio.dev.borrow_mut().fault = Fault::FatalOnCommand;
        let t0 = clock.now_ns();
        assert_eq!(ctrl.read(&clock, 1, 0, 1, page.bus(), 0), Err(HalError::Io), "a fatal status during a command is an error");
        assert!(clock.now_ns() - t0 < POLL_NS, "it is seen before the first sleep");
        assert!(!ctrl.is_live(), "a failed controller is not live");

        // A completion for another command: the controller is not trusted further.
        ctrl.mmio.dev.borrow_mut().fault = Fault::None;
        ctrl.restart(&clock).expect("a restart after the fatal status");
        ctrl.mmio.dev.borrow_mut().fault = Fault::WrongCid;
        assert_eq!(ctrl.read(&clock, 1, 0, 1, page.bus(), 0), Err(HalError::Io), "a completion with the wrong command id is an error");
        assert!(!ctrl.is_live(), "and stops the controller");

        ctrl.release(&mut dma, &clock);
        dma.free(page);
        assert_eq!(r.arena.live.get(), 0, "every buffer was given back");
    }
}
