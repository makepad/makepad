//! NVMe controller logic over `drv::{Mmio, DmaAlloc, Clock}`: lane 5A.
//!
//! One admin queue pair and one or more I/O queue pairs, PRP data pointers. The kernel binds
//! this to a mapped BAR0, the DMA pool and the interrupts' wake words
//! (`kernel/src/dev/nvme.rs`); the tests below run it against a mock controller.
//!
//! I/O queues are used in one of two ways:
//! - `Controller::read`, `write` and `flush` send one command on the first queue and wait for
//!   it. They need that queue to themselves.
//! - `Controller::take_queue` hands out a queue as an `IoQueue`, which its owner uses without
//!   the controller, so each queue can have its own lock. `submit_read`, `submit_write` and
//!   `submit_flush` send a command under one of `QUEUE_DEPTH` slots and return; `reap` hands
//!   out the answers in whatever order the controller gives them. `Tags` lets many threads
//!   share a queue: each sleeps on the word of its own slot, and one of those that wait reaps
//!   for all. `restart` needs every queue back (`put_queue`).
//!
//! What can reach a device is closed twice over:
//! - `QueuePair::submit` takes only the opcodes of `ADMIN_OPCODES` and `NVM_OPCODES` (and, of
//!   Set Features, only the queue count). Format, Sanitize, Dataset Management (TRIM), Write
//!   Zeroes, firmware, security and namespace management have no path to a doorbell.
//! - A Write or a Flush is built only by `sqe_write` and `sqe_flush`, which take a
//!   `gpt::WriteWindow`; `sqe_write` refuses any LBA range that is not wholly inside it. A
//!   queue pair is built only inside `Controller`, and an `IoQueue` has no other way to
//!   submit, so no other code can submit an entry of its own making.
//!
//! No wait here is unbounded: enabling and disabling wait `CAP.TO`, a command waits
//! `COMMAND_TIMEOUT_NS`. A controller that times out, reports a fatal status or answers with
//! the wrong command id is disabled before the error is returned, so it writes into no buffer
//! afterwards; `restart` brings it back. With tagged commands `reap` reports such a controller
//! and the caller stops it (`stop`) before it gives up the buffers of any queue's commands.
//!
//! Cost: a command is one 64-byte entry, one doorbell write, and one wait per `POLL_NS` until
//! its completion; completions found together share one doorbell write; nothing allocates after
//! `start`, and `start` with one queue takes nothing from the heap (a fatal path may call it).
#![deny(unsafe_code)]

use crate::drv::{Clock, DmaAlloc, DmaMem, Mmio};
use crate::gpt::{self, GptRefusal, LbaRead, NsGeometry, WriteWindow};
use crate::hal::HalError;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::SeqCst};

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
/// The commands one queue has in flight at most: the slots a command id can name.
pub const QUEUE_DEPTH: usize = 64;
const SLOT_BITS: u32 = QUEUE_DEPTH.trailing_zeros();
/// Sequence numbers of one slot. One fewer than the bits hold: command id 0xFFFF is reserved.
const CID_SEQUENCES: u16 = (1 << (16 - SLOT_BITS)) - 1;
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

/// The register block a controller with this `CAP` needs for one I/O queue: up to its doorbells.
pub const fn bar_len_needed(cap: u64) -> u64 {
    bar_len_needed_for(cap, 1)
}

/// The same for `queues` I/O queues.
pub const fn bar_len_needed_for(cap: u64, queues: u16) -> u64 {
    reg::DOORBELLS as u64 + (2 * queues as u64 + 1) * (4 << Cap::decode(cap).dstrd) + 4
}

/// The I/O queue, of `queues`, that a thread on `cpu` uses.
pub fn queue_of_cpu(cpu: u32, queues: usize) -> usize {
    cpu as usize % queues.max(1)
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

/// One submission queue with its completion queue, and the commands in flight on it.
pub struct QueuePair<B: DmaMem> {
    sq: B,
    cq: B,
    entries: u16,
    sq_tail: u16,
    cq_head: u16,
    /// The phase bit the next new completion carries.
    phase: bool,
    qid: u16,
    /// Bit per slot: a command is in flight.
    busy: u64,
    /// The id of each slot's latest command: the slot in the low `SLOT_BITS`, a sequence
    /// number above, so that a repeated completion does not pass for a later command's.
    cids: [u16; QUEUE_DEPTH],
    /// When each slot's latest command was sent.
    sent_ns: [u64; QUEUE_DEPTH],
}

impl<B: DmaMem> QueuePair<B> {
    fn new(sq: B, cq: B, entries: u16, qid: u16) -> Self {
        Self { sq, cq, entries, sq_tail: 0, cq_head: 0, phase: true, qid, busy: 0, cids: core::array::from_fn(|slot| slot as u16), sent_ns: [0; QUEUE_DEPTH] }
    }

    /// Empties both queues: the controller was reset and starts at entry 0 again.
    fn reset(&mut self) {
        let zero = [0u8; SQE_LEN];
        for slot in 0..usize::from(self.entries) {
            self.sq.write(slot * SQE_LEN, &zero);
            self.cq.write(slot * CQE_LEN, &zero[..CQE_LEN]);
        }
        self.sq_tail = 0;
        self.cq_head = 0;
        self.phase = true;
        self.busy = 0;
    }

    /// Slots a command may be sent under. One entry of a queue always stays empty, so neither
    /// queue can fill up: a slot is busy until its completion was taken.
    pub fn depth(&self) -> usize {
        QUEUE_DEPTH.min(usize::from(self.entries) - 1)
    }

    /// Writes `sqe` to the next entry and rings the doorbell; its completion will name `slot`.
    /// Refuses opcodes off the allowlist (`Unsupported`), and a slot that is in flight or
    /// beyond `depth` (`Io`).
    pub fn submit(&mut self, mmio: &impl Mmio, dstrd: u8, slot: usize, now_ns: u64, mut sqe: Sqe, admin: bool) -> Result<(), HalError> {
        let opcode = sqe.opcode();
        if admin != (self.qid == 0) || !opcode_allowed(opcode, admin) {
            return Err(HalError::Unsupported);
        }
        if admin && opcode == ADMIN_SET_FEATURES && sqe.cdw10[0] & 0xFF != FEATURE_QUEUE_COUNT {
            return Err(HalError::Unsupported);
        }
        if slot >= self.depth() || self.busy & 1 << slot != 0 {
            return Err(HalError::Io);
        }
        let cid = ((self.cids[slot] >> SLOT_BITS) + 1) % CID_SEQUENCES << SLOT_BITS | slot as u16;
        self.cids[slot] = cid;
        self.sent_ns[slot] = now_ns;
        self.busy |= 1 << slot;
        sqe.cdw0 = u32::from(opcode) | u32::from(cid) << 16;
        sqe.put(&self.sq, usize::from(self.sq_tail) * SQE_LEN);
        self.sq_tail = (self.sq_tail + 1) % self.entries;
        core::sync::atomic::fence(core::sync::atomic::Ordering::Release);
        mmio.w32(sq_tail_doorbell(self.qid, dstrd), u32::from(self.sq_tail));
        Ok(())
    }

    /// The next completion, if the controller posted one.
    fn next_completion(&mut self) -> Option<Cqe> {
        let at = usize::from(self.cq_head) * CQE_LEN;
        // The controller writes the word with the phase bit last.
        let dw3 = self.cq.r32(at + 12);
        if (dw3 >> 16) & 1 != u32::from(self.phase) {
            return None;
        }
        core::sync::atomic::fence(core::sync::atomic::Ordering::Acquire);
        let dw2 = self.cq.r32(at + 8);
        let cqe = Cqe { dw0: self.cq.r32(at), rsvd: self.cq.r32(at + 4), sq_head: dw2 as u16, sq_id: (dw2 >> 16) as u16, cid: dw3 as u16, status: (dw3 >> 16) as u16 };
        self.cq_head += 1;
        if self.cq_head == self.entries {
            self.cq_head = 0;
            self.phase = !self.phase;
        }
        Some(cqe)
    }

    /// Takes every completion the controller posted and calls `done` with its slot, which is
    /// free again. `Io` for a completion that names no command in flight. At most `depth`
    /// turns: each one frees a slot.
    pub fn drain(&mut self, mmio: &impl Mmio, dstrd: u8, mut done: impl FnMut(usize, Cqe)) -> Result<(), HalError> {
        let mut result = Ok(());
        let head = self.cq_head;
        while let Some(cqe) = self.next_completion() {
            let slot = usize::from(cqe.cid) % QUEUE_DEPTH;
            if self.busy & 1 << slot == 0 || self.cids[slot] != cqe.cid {
                result = Err(HalError::Io);
                break;
            }
            self.busy &= !(1 << slot);
            done(slot, cqe);
        }
        if self.cq_head != head {
            mmio.w32(cq_head_doorbell(self.qid, dstrd), u32::from(self.cq_head));
        }
        result
    }

    /// A command in flight was sent more than `COMMAND_TIMEOUT_NS` ago.
    fn overdue(&self, now_ns: u64) -> bool {
        slots_of(self.busy).any(|slot| now_ns > self.sent_ns[slot].saturating_add(COMMAND_TIMEOUT_NS))
    }
}

/// The slots whose bit is set, lowest first.
pub fn slots_of(mut mask: u64) -> impl Iterator<Item = usize> {
    core::iter::from_fn(move || {
        let slot = (mask != 0).then(|| mask.trailing_zeros() as usize)?;
        mask &= mask - 1;
        Some(slot)
    })
}

/// What `Tags` needs from the thread that calls it.
pub trait Reaper {
    /// Sleeps until `word` is woken, or at once if it no longer holds `seen`; `POLL_NS` at most.
    fn park(&self, word: &AtomicU32, seen: u32);
    /// Wakes up to `threads` threads parked on `word`.
    fn wake(&self, word: &AtomicU32, threads: u32);
    /// Takes the completions there are and calls `Tags::answer` for each. A controller that
    /// failed is stopped, and every command that was in flight is answered as failed.
    fn reap(&self);
    /// Sleeps until the controller may have posted a completion since the last `reap` began;
    /// `POLL_NS` at most.
    fn idle(&self);
}

/// The slots of one queue's tagged commands, shared by the threads that use it: `claim` slots,
/// `expect` an answer and submit the command for each, `wait` for the answers, `release`.
///
/// A slot's answer is a word its owner sleeps on. No thread is set aside for reaping: the first
/// one that waits leads, which is to reap for everyone and to sleep on the interrupt, and when
/// its own commands are answered it hands the lead to a thread that still waits. The device is
/// therefore looked at by one thread, and a thread sleeps without any lock held.
///
/// No wake is lost: a thread marks its word `WAITED` and then looks for a leader, the leader
/// steps down and then looks for a `WAITED` word, and every change gives a word a value it did
/// not have, so `park` returns at once if the change came first.
pub struct Tags {
    /// Bit per slot: no thread owns it.
    free: AtomicU64,
    /// Counts `release`: what a thread without a slot sleeps on.
    released: AtomicU32,
    words: [AtomicU32; QUEUE_DEPTH],
    led: AtomicBool,
}

/// The state of a slot's word; a change count is above it.
const ANSWER_STATE: u32 = 3;
const ANSWER_OK: u32 = 0;
const ANSWER_FAILED: u32 = 1;
const ANSWER_PENDING: u32 = 2;
/// Pending, and its owner is about to sleep or asleep.
const ANSWER_WAITED: u32 = 3;

const fn answer_word(old: u32, state: u32) -> u32 {
    (old | ANSWER_STATE).wrapping_add(1) | state
}

impl Tags {
    /// Without slots until `open`.
    pub const fn new() -> Self {
        Self { free: AtomicU64::new(0), released: AtomicU32::new(0), words: [const { AtomicU32::new(ANSWER_OK) }; QUEUE_DEPTH], led: AtomicBool::new(false) }
    }

    /// Gives out the slots `0..depth` from now on. Called once, with at most the queue's `depth()`.
    pub fn open(&self, depth: usize) {
        self.free.store(u64::MAX >> (QUEUE_DEPTH - depth.clamp(1, QUEUE_DEPTH)), SeqCst);
    }

    /// Takes the lowest free slots, `want` at most, and sleeps until there is one. A thread
    /// that owns slots must not ask for more: two of them could wait for each other.
    pub fn claim(&self, want: usize, on: &impl Reaper) -> u64 {
        loop {
            let seen = self.released.load(SeqCst);
            let free = self.free.load(SeqCst);
            if free == 0 {
                on.park(&self.released, seen);
                continue;
            }
            let claimed = slots_of(free).take(want.max(1)).fold(0, |mask, slot| mask | 1 << slot);
            if self.free.compare_exchange(free, free & !claimed, SeqCst, SeqCst).is_ok() {
                return claimed;
            }
        }
    }

    /// Gives `slots` back. None of them has a command in flight.
    pub fn release(&self, slots: u64, on: &impl Reaper) {
        self.free.fetch_or(slots, SeqCst);
        self.released.fetch_add(1, SeqCst);
        on.wake(&self.released, slots.count_ones());
    }

    /// The owner of `slot` is about to submit a command under it.
    pub fn expect(&self, slot: usize) {
        let word = &self.words[slot];
        word.store(answer_word(word.load(SeqCst), ANSWER_PENDING), SeqCst);
    }

    /// The command of `slot` was answered, or will never be.
    pub fn answer(&self, slot: usize, ok: bool, on: &impl Reaper) {
        let word = &self.words[slot];
        let state = if ok { ANSWER_OK } else { ANSWER_FAILED };
        let mut old = word.load(SeqCst);
        while let Err(now) = word.compare_exchange(old, answer_word(old, state), SeqCst, SeqCst) {
            old = now;
        }
        if old & ANSWER_STATE == ANSWER_WAITED {
            on.wake(word, 1);
        }
    }

    /// Waits until every command of `slots` is answered. Returns the slots whose command
    /// failed.
    pub fn wait(&self, slots: u64, on: &impl Reaper) -> u64 {
        let (mut left, mut failed, mut leads) = (slots, 0, false);
        loop {
            for slot in slots_of(left) {
                let state = self.words[slot].load(SeqCst) & ANSWER_STATE;
                if state == ANSWER_OK || state == ANSWER_FAILED {
                    left &= !(1 << slot);
                    failed |= u64::from(state == ANSWER_FAILED) << slot;
                }
            }
            if left == 0 {
                break;
            }
            if leads {
                on.idle();
                on.reap();
                continue;
            }
            let word = &self.words[left.trailing_zeros() as usize];
            let mut seen = word.load(SeqCst);
            if seen & ANSWER_STATE == ANSWER_PENDING {
                let waited = answer_word(seen, ANSWER_WAITED);
                if word.compare_exchange(seen, waited, SeqCst, SeqCst).is_err() {
                    continue;
                }
                seen = waited;
            }
            leads = self.led.compare_exchange(false, true, SeqCst, SeqCst).is_ok();
            if leads {
                on.reap();
            } else if seen & ANSWER_STATE == ANSWER_WAITED {
                on.park(word, seen);
            }
        }
        if leads {
            self.led.store(false, SeqCst);
            self.hand_over(on);
        }
        failed
    }

    /// Wakes one thread that still waits, to lead. One that takes the lead by itself first
    /// will do the same when it is done.
    fn hand_over(&self, on: &impl Reaper) {
        for word in &self.words {
            if self.led.load(SeqCst) {
                return;
            }
            let seen = word.load(SeqCst);
            if seen & ANSWER_STATE == ANSWER_WAITED && word.compare_exchange(seen, answer_word(seen, ANSWER_WAITED), SeqCst, SeqCst).is_ok() {
                on.wake(word, 1);
                return;
            }
        }
    }
}

impl Default for Tags {
    fn default() -> Self {
        Self::new()
    }
}

/// One transfer cut into numbered commands, for `pipeline`. A lane is one slot the caller owns.
pub trait Lanes {
    /// Submits command `index` from `lane`, whose previous command has finished.
    fn send(&mut self, lane: usize, index: usize) -> Result<(), HalError>;
    /// Waits for the answer to command `index`. With `keep`, takes the bytes it read.
    fn finish(&mut self, lane: usize, index: usize, keep: bool) -> Result<(), HalError>;
}

/// Runs `commands` commands with up to `lanes` of them in flight. A lane is filled again as soon
/// as its answer is taken, so the device keeps a queue while the caller copies. After an error
/// nothing more is sent, and the commands in flight are still waited for: on return no lane has
/// one. The error is the first one.
pub fn pipeline(work: &mut impl Lanes, commands: usize, lanes: usize) -> Result<(), HalError> {
    if lanes == 0 {
        return if commands == 0 { Ok(()) } else { Err(HalError::OutOfMemory) };
    }
    let (mut sent, mut done, mut result) = (0, 0, Ok(()));
    loop {
        while result.is_ok() && sent < commands && sent - done < lanes {
            result = work.send(sent % lanes, sent);
            sent += usize::from(result.is_ok());
        }
        if done == sent {
            return result;
        }
        result = result.and(work.finish(done % lanes, done, result.is_ok()));
        done += 1;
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

/// One I/O queue pair of a running controller, for an owner that uses it without the
/// controller: queues share no state, so each can be under a lock of its own.
///
/// Every queue goes back (`Controller::put_queue`) before the controller is restarted. A queue
/// whose `reap` failed sends nothing more until then.
pub struct IoQueue<M: Mmio, B: DmaMem> {
    mmio: M,
    dstrd: u8,
    pair: QueuePair<B>,
    live: bool,
}

impl<M: Mmio, B: DmaMem> IoQueue<M, B> {
    /// The slots `submit_read`, `submit_write` and `submit_flush` take: `0..depth()`.
    pub fn depth(&self) -> usize {
        self.pair.depth()
    }

    /// False once `reap` failed.
    pub fn is_live(&self) -> bool {
        self.live
    }

    fn submit(&mut self, clock: &impl Clock, slot: usize, sqe: Sqe) -> Result<(), HalError> {
        if !self.live {
            return Err(HalError::Io);
        }
        self.pair.submit(&self.mmio, self.dstrd, slot, clock.now_ns(), sqe, false)
    }

    /// Sends the Read `Controller::read` describes under `slot` and returns. The pages belong to
    /// the controller until `reap` gives the slot back or `Controller::stop` says it stopped.
    pub fn submit_read(&mut self, clock: &impl Clock, slot: usize, nsid: u32, slba: u64, nlb: u32, prp1: u64, prp2: u64) -> Result<(), HalError> {
        if nlb == 0 || nlb > MAX_NLB {
            return Err(HalError::InvalidArg);
        }
        self.submit(clock, slot, sqe_read(nsid, slba, nlb, prp1, prp2))
    }

    /// Sends the Write `Controller::write` describes under `slot` and returns, as `submit_read`
    /// does. `InvalidArg` for a range that is not inside `w`.
    pub fn submit_write(&mut self, clock: &impl Clock, slot: usize, w: &WriteWindow, slba: u64, nlb: u32, prp1: u64, prp2: u64) -> Result<(), HalError> {
        let sqe = sqe_write(w, slba, nlb, prp1, prp2).ok_or(HalError::InvalidArg)?;
        self.submit(clock, slot, sqe)
    }

    /// Sends the Flush `Controller::flush` describes under `slot` and returns. It covers the
    /// writes that were answered on any queue before it was sent, not those still in flight.
    pub fn submit_flush(&mut self, clock: &impl Clock, slot: usize, w: &WriteWindow) -> Result<(), HalError> {
        let sqe = sqe_flush(w).ok_or(HalError::InvalidArg)?;
        self.submit(clock, slot, sqe)
    }

    /// Calls `done` for every command of this queue the controller has answered. `Io` when the
    /// controller can no longer be trusted with those in flight: a fatal status, a completion
    /// for no command, or one unanswered for `COMMAND_TIMEOUT_NS`. The caller then collects
    /// every queue and calls `Controller::stop`.
    pub fn reap(&mut self, clock: &impl Clock, mut done: impl FnMut(usize, Result<(), HalError>)) -> Result<(), HalError> {
        if !self.live {
            return Err(HalError::Io);
        }
        let drained = self.pair.drain(&self.mmio, self.dstrd, |slot, cqe| done(slot, if cqe.status >> 1 == 0 { Ok(()) } else { Err(HalError::Io) }));
        if drained.is_err() || (self.pair.busy != 0 && (self.mmio.r32(reg::CSTS) & CSTS_CFS != 0 || self.pair.overdue(clock.now_ns()))) {
            self.live = false;
            return Err(HalError::Io);
        }
        Ok(())
    }

    /// The slots of the submitted commands `reap` has not handed an answer out for.
    pub fn in_flight(&self) -> u64 {
        self.pair.busy
    }
}

/// `bytes` of DMA memory in whole pages: queues and PRP lists start on a page boundary.
fn page_buf<A: DmaAlloc>(dma: &mut A, bytes: usize) -> Option<A::Buf> {
    let buf = dma.alloc(bytes.next_multiple_of(PAGE_SIZE), false).ok()?;
    if buf.bus() % PAGE_SIZE as u64 == 0 {
        return Some(buf);
    }
    dma.free(buf);
    None
}

/// The I/O queue pairs after the first; `None` for one that is handed out. Without a heap there
/// are none, and a controller runs one I/O queue.
#[cfg(any(test, feature = "alloc"))]
type MorePairs<B> = alloc::vec::Vec<Option<QueuePair<B>>>;
#[cfg(not(any(test, feature = "alloc")))]
type MorePairs<B> = [Option<QueuePair<B>>; 0];

/// Adds I/O queue pair `qid` to `more`. False without memory for it.
#[cfg(any(test, feature = "alloc"))]
fn add_pair<A: DmaAlloc>(more: &mut MorePairs<A::Buf>, dma: &mut A, entries: u16, qid: u16) -> bool {
    if more.try_reserve(1).is_err() {
        return false;
    }
    let pair = io_pair(dma, entries, qid);
    let added = pair.is_some();
    more.extend(pair.map(Some));
    added
}
#[cfg(not(any(test, feature = "alloc")))]
fn add_pair<A: DmaAlloc>(_more: &mut MorePairs<A::Buf>, _dma: &mut A, _entries: u16, _qid: u16) -> bool {
    false
}

/// The memory of I/O queue pair `qid`.
#[cfg(any(test, feature = "alloc"))]
fn io_pair<A: DmaAlloc>(dma: &mut A, entries: u16, qid: u16) -> Option<QueuePair<A::Buf>> {
    let sq = page_buf(dma, usize::from(entries) * SQE_LEN)?;
    match page_buf(dma, usize::from(entries) * CQE_LEN) {
        Some(cq) => Some(QueuePair::new(sq, cq, entries, qid)),
        None => {
            dma.free(sq);
            None
        }
    }
}

pub struct Controller<M: Mmio, A: DmaAlloc> {
    mmio: M,
    admin: QueuePair<A::Buf>,
    /// The first I/O queue; `None` while it is handed out.
    io: Option<QueuePair<A::Buf>>,
    /// The others, likewise. Those from `opened - 1` on exist in memory only.
    more: MorePairs<A::Buf>,
    io_entries: u16,
    /// The I/O queues to ask the controller for, and those it runs.
    wanted: u16,
    opened: u16,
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
    /// Resets the controller, gives it its admin queue and one I/O queue and identifies it.
    pub fn start(mmio: M, dma: &mut A, clock: &impl Clock) -> Result<Self, HalError> {
        Self::start_queues(mmio, dma, clock, 1)
    }

    /// As `start`, with up to `wanted` I/O queues: as many of them as the controller grants and
    /// creates and there is memory for (`io_queues`), and never fewer than one. More than one
    /// needs the `alloc` feature. The caller checked `bar_len_needed_for(CAP, wanted)`, and has an
    /// interrupt vector for each queue: queue `n`, from 0, completes on vector `n`.
    pub fn start_queues(mmio: M, dma: &mut A, clock: &impl Clock, wanted: u16) -> Result<Self, HalError> {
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
            *slot = page_buf(dma, bytes);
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
            io: Some(QueuePair::new(io_sq, io_cq, io_entries, 1)),
            more: MorePairs::<A::Buf>::default(),
            io_entries,
            // The count is sent zero-based in 16 bits, and 0xFFFF is reserved.
            wanted: wanted.clamp(1, u16::MAX - 1),
            opened: 0,
            dstrd: cap.dstrd,
            timeout_ns: cap.timeout_ns,
            ident: IdentifyController { mdts_shift: 0, nn: 0, volatile_write_cache: false },
            ident_buf,
            prp_list,
            live: false,
        };
        match this.bring_up(clock, Some(dma)) {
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
    /// and the answer is false. The caller takes bus mastering from such a device. A queue
    /// that is still handed out keeps its buffers.
    pub fn release(mut self, dma: &mut A, clock: &impl Clock) -> bool {
        let quiet = self.fail(clock);
        let queues = self.io.into_iter().chain(self.more.into_iter().flatten()).chain([self.admin]);
        for buf in queues.flat_map(|pair| [pair.sq, pair.cq]).chain([self.ident_buf, self.prp_list]) {
            if quiet {
                dma.free(buf);
            } else {
                core::mem::forget(buf);
            }
        }
        quiet
    }

    /// Resets the controller and brings it up again with the queues it already has: after a
    /// command timed out. Nothing is allocated. It may come back with fewer I/O queues than
    /// before (`io_queues`). `Io`, and nothing is done, while a queue is handed out.
    pub fn restart(&mut self, clock: &impl Clock) -> Result<(), HalError> {
        if self.io.is_none() || self.more.iter().any(Option::is_none) {
            return Err(HalError::Io);
        }
        self.bring_up(clock, None)
    }

    /// With `dma`, queues that do not exist yet are allocated.
    fn bring_up(&mut self, clock: &impl Clock, dma: Option<&mut A>) -> Result<(), HalError> {
        self.enable(clock)?;
        let mut configured = self.configure(clock, dma);
        if configured.is_err() && self.wanted > 1 {
            // More queues than one are a gain, not a need: from now on without them.
            self.wanted = 1;
            self.enable(clock)?;
            configured = self.configure(clock, None);
        }
        if configured.is_err() {
            self.fail(clock);
        }
        configured
    }

    /// Resets the controller and enables it with empty queues.
    fn enable(&mut self, clock: &impl Clock) -> Result<(), HalError> {
        self.live = false;
        self.opened = 0;
        disable(&self.mmio, clock, self.timeout_ns)?;
        self.admin.reset();
        self.io.iter_mut().chain(self.more.iter_mut().flatten()).for_each(QueuePair::reset);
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
        Ok(())
    }

    /// Identify Controller, then the I/O queues: their number is asked for, which has to come
    /// before the first is created. Only the first has to work. After one that does not, no
    /// other is tried; its memory is kept, as the controller may have taken half of the pair.
    fn configure(&mut self, clock: &impl Clock, mut dma: Option<&mut A>) -> Result<(), HalError> {
        self.identify(clock, IDENTIFY_CNS_CONTROLLER, 0)?;
        self.ident = IdentifyController::decode(&self.ident_buf);
        // Zero-based, submission queues in the low half and completion queues in the high one.
        // The answer has the same form and may be more or less than what was asked for.
        let last = u32::from(self.wanted) - 1;
        let granted = self.exec(clock, false, Sqe { cdw0: u32::from(ADMIN_SET_FEATURES), cdw10: [FEATURE_QUEUE_COUNT, last << 16 | last, 0, 0, 0, 0], ..Sqe::default() })?.dw0;
        let last = last.min(granted & 0xFFFF).min(granted >> 16) as u16;
        self.create_queue(clock, 0)?;
        self.opened = 1;
        for index in 1..=last {
            if self.more.len() < usize::from(index) && !dma.as_deref_mut().is_some_and(|dma| add_pair(&mut self.more, dma, self.io_entries, index + 1)) {
                break;
            }
            match self.create_queue(clock, index) {
                Ok(()) => self.opened += 1,
                Err(e) if !self.live => return Err(e),
                Err(_) => break,
            }
        }
        Ok(())
    }

    /// The place of I/O queue `index`, which the controller knows as queue `index + 1`.
    fn place(&mut self, index: u16) -> Option<&mut Option<QueuePair<A::Buf>>> {
        match index.checked_sub(1) {
            None => Some(&mut self.io),
            Some(n) => self.more.get_mut(usize::from(n)),
        }
    }

    /// The completion queue first, with its interrupt on vector `index`.
    fn create_queue(&mut self, clock: &impl Clock, index: u16) -> Result<(), HalError> {
        let pair = self.place(index).and_then(|place| place.as_ref()).ok_or(HalError::Io)?;
        let (qid, sq, cq) = (u32::from(pair.qid), pair.sq.bus(), pair.cq.bus());
        let size = (u32::from(pair.entries) - 1) << 16 | qid;
        // Physically contiguous (bit 0) and interrupts enabled (bit 1).
        self.exec(clock, false, Sqe { cdw0: u32::from(ADMIN_CREATE_CQ), prp1: cq, cdw10: [size, u32::from(index) << 16 | 0b11, 0, 0, 0, 0], ..Sqe::default() })?;
        // Physically contiguous, completions to the queue of the same number.
        self.exec(clock, false, Sqe { cdw0: u32::from(ADMIN_CREATE_SQ), prp1: sq, cdw10: [size, qid << 16 | 1, 0, 0, 0, 0], ..Sqe::default() })?;
        Ok(())
    }

    /// The commands one I/O queue has in flight at most (`IoQueue::depth`).
    pub fn queue_depth(&self) -> usize {
        QUEUE_DEPTH.min(usize::from(self.io_entries) - 1)
    }

    /// The I/O queues the controller runs.
    pub fn io_queues(&self) -> u16 {
        self.opened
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

    /// One command and its completion, on a queue with nothing else in flight. An error status
    /// is `Io` and the controller stays up; no answer in `COMMAND_TIMEOUT_NS`, a fatal status
    /// or a wrong command id is `Io` with the controller disabled (`is_live` is false).
    fn exec(&mut self, clock: &impl Clock, io: bool, sqe: Sqe) -> Result<Cqe, HalError> {
        let queue = if io { self.io.as_mut().ok_or(HalError::Io)? } else { &mut self.admin };
        if !self.live || queue.busy != 0 {
            return Err(HalError::Io);
        }
        queue.submit(&self.mmio, self.dstrd, 0, clock.now_ns(), sqe, !io)?;
        let mut answer = None;
        loop {
            let drained = queue.drain(&self.mmio, self.dstrd, |_, cqe| answer = Some(cqe));
            if drained.is_err() || (answer.is_none() && (self.mmio.r32(reg::CSTS) & CSTS_CFS != 0 || queue.overdue(clock.now_ns()))) {
                self.fail(clock);
                return Err(HalError::Io);
            }
            if let Some(cqe) = answer {
                return if cqe.status >> 1 == 0 { Ok(cqe) } else { Err(HalError::Io) };
            }
            clock.wait(POLL_NS);
        }
    }

    /// Hands out I/O queue `index`. `None`: the controller does not run it, or it is out already.
    pub fn take_queue(&mut self, index: u16) -> Option<IoQueue<M, A::Buf>>
    where
        M: Clone,
    {
        if !self.live || index >= self.opened {
            return None;
        }
        let pair = self.place(index)?.take()?;
        Some(IoQueue { mmio: self.mmio.clone(), dstrd: self.dstrd, pair, live: true })
    }

    /// Takes back a queue `take_queue` of this controller handed out. Commands in flight on it
    /// get no answer any more: the caller noted them (`in_flight`) and stops the controller.
    pub fn put_queue(&mut self, queue: IoQueue<M, A::Buf>) {
        if let Some(place) = self.place(queue.pair.qid - 1) {
            *place = Some(queue.pair);
        }
    }

    /// Disables the controller and with it every queue; `restart` brings it back. No queue may be
    /// in use elsewhere. True: it stopped, and the buffers of the commands in flight are the
    /// caller's again. False: it did not confirm that, and they
    /// must never be used for anything else.
    pub fn stop(&mut self, clock: &impl Clock) -> bool {
        self.fail(clock)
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
    use std::sync::{mpsc, Arc, Condvar, Mutex};
    use std::time::Duration;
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

    const MOCK_QUEUES: usize = 5;

    #[derive(Default)]
    struct QueueState {
        /// Of the completion queue; for a submission queue, the completion queue it was given.
        vector: u32,
        completes_to: u32,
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
        /// The admin queue and `MOCK_QUEUES` I/O queues.
        queues: [QueueState; MOCK_QUEUES + 1],
        /// What Set Features answers for the queue count.
        granted: u32,
        /// The command, by opcode and queue id, that creates no queue: with a status, or without
        /// any answer.
        broken: Option<(u8, u32, bool)>,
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
        /// I/O commands taken off the queue and not run until `answer_held`, if it holds them.
        held: Option<Vec<(usize, [u32; 16])>>,
        /// Writes of the I/O completion queues' doorbells.
        cq_rings: u32,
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
                queues: Default::default(),
                granted: 63 << 16 | 63,
                broken: None,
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
                held: None,
                cq_rings: 0,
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
                        assert!(dev.queues[1..].iter().all(|q| q.cq == 0), "the queue count is asked for before a queue is created");
                        dev.queue_count_asked = Some(sqe[11]);
                        (dev.granted, 0)
                    }
                    ADMIN_CREATE_CQ | ADMIN_CREATE_SQ if (1..=MOCK_QUEUES as u32).contains(&(sqe[10] & 0xFFFF)) => {
                        let qid = sqe[10] & 0xFFFF;
                        assert!(qid - 1 <= (dev.granted & 0xFFFF).min(dev.granted >> 16), "queue {qid} was not granted");
                        if dev.broken.is_some_and(|(op, id, _)| (op, id) == (opcode, qid)) {
                            return (0, STATUS_INVALID_FIELD);
                        }
                        let q = &mut dev.queues[qid as usize];
                        q.entries = (sqe[10] >> 16) + 1;
                        if opcode == ADMIN_CREATE_CQ {
                            (q.cq, q.vector) = (prp1, sqe[11] >> 16);
                        } else {
                            assert_ne!(q.cq, 0, "the completion queue comes first");
                            (q.sq, q.completes_to) = (prp1, sqe[11] >> 16);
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
                if qid == 0 && dev.broken == Some((sqe[0] as u8, sqe[10] & 0xFFFF, true)) {
                    continue;
                }
                match &mut dev.held {
                    Some(held) if qid != 0 => held.push((qid, sqe)),
                    _ => self.complete(dev, qid, sqe),
                }
            }
        }

        /// Runs a command and posts its completion.
        fn complete(&self, dev: &mut Dev, qid: usize, sqe: [u32; 16]) {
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

        /// Answers `count` of the held commands, the latest first. Returns the last one.
        fn answer_held(&self, count: usize) -> [u32; 16] {
            let mut dev = self.dev.borrow_mut();
            let mut last = [0; 16];
            for _ in 0..count {
                let (qid, sqe) = dev.held.as_mut().and_then(Vec::pop).expect("a held command");
                self.complete(&mut dev, qid, sqe);
                last = sqe;
            }
            last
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
                assert!((off - reg::DOORBELLS) % stride == 0 && n < 2 * (MOCK_QUEUES as u32 + 1), "a write of {v:#x} to {off:#x}, which is no doorbell");
                {
                    let dev = self.dev.borrow();
                    assert!(dev.cc & CC_EN != 0 && dev.csts & CSTS_RDY != 0, "a doorbell written while the controller is not ready");
                }
                // Odd doorbells are completion queue heads: the mock only counts the I/O queues'.
                if n % 2 == 0 {
                    self.ring(n as usize / 2, v);
                } else if n != 1 {
                    self.dev.borrow_mut().cq_rings += 1;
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
                        dev.queues = core::array::from_fn(|_| QueueState { phase: true, ..QueueState::default() });
                        dev.queues[0] = QueueState { sq: dev.asq, cq: dev.acq, entries, phase: true, ..QueueState::default() };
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
        assert_eq!((bar_len_needed_for(mock_cap(0), 4), bar_len_needed_for(mock_cap(2), 4)), (0x1028, 0x1094), "and those of four queues");
        assert_eq!(bar_len_needed_for(mock_cap(15), u16::MAX), 0x1000 + 131071 * 0x2_0000 + 4, "the widest stride does not wrap");
        assert_eq!([0, 1, 3, 4, 7, 9].map(|cpu| queue_of_cpu(cpu, 4)), [0, 1, 3, 0, 3, 1], "CPUs beyond the last queue start over at the first");
        assert_eq!((queue_of_cpu(63, 1), queue_of_cpu(5, 0)), (0, 0), "one queue is everybody's");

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
        dev.dev.borrow_mut().queues[1] = QueueState { sq: io.sq.bus(), cq: io.cq.bus(), entries: 64, phase: true, ..QueueState::default() };

        let mut taken = [Vec::new(), Vec::new()];
        for opcode in 0..=255u8 {
            for (is_admin, queue) in [(true, &mut admin), (false, &mut io)] {
                // Set Features is the queue count; every other opcode goes out bare.
                let cdw10 = if is_admin && opcode == ADMIN_SET_FEATURES { [FEATURE_QUEUE_COUNT, 0, 0, 0, 0, 0] } else { [0; 6] };
                let before = dev.dev.borrow().queues[usize::from(!is_admin)].sq_head;
                match queue.submit(&dev, 0, 0, 0, Sqe { cdw0: u32::from(opcode), cdw10, ..Sqe::default() }, is_admin) {
                    Ok(()) => {
                        taken[usize::from(!is_admin)].push(opcode);
                        queue.busy = 0; // the mock never answers: free the slot by hand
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
            assert_eq!(admin.submit(&dev, 0, 0, 0, features(feature), true), Err(HalError::Unsupported), "Set Features {feature:#04x} is refused");
        }
        assert_eq!(admin.submit(&dev, 0, 0, 0, Sqe { cdw0: u32::from(NVM_READ), ..Sqe::default() }, false), Err(HalError::Unsupported), "an NVM command on the admin queue is refused");
        assert_eq!(io.submit(&dev, 0, 0, 0, Sqe { cdw0: u32::from(ADMIN_IDENTIFY), ..Sqe::default() }, true), Err(HalError::Unsupported), "an admin command on the I/O queue is refused");
        assert_eq!(io.depth(), 63, "one of the 64 entries stays empty");
        for slot in 0..63 {
            io.submit(&dev, 0, slot, 0, Sqe { cdw0: u32::from(NVM_READ), ..Sqe::default() }, false).expect("a Read for every slot");
        }
        let full = dev.dev.borrow().queues[1].sq_head;
        for slot in [0, 62, 63, 64] {
            assert_eq!(io.submit(&dev, 0, slot, 0, Sqe { cdw0: u32::from(NVM_READ), ..Sqe::default() }, false), Err(HalError::Io), "slot {slot} is in flight or there is none");
        }
        assert_eq!(dev.dev.borrow().queues[1].sq_head, full, "a command without a slot rings no doorbell");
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
            assert_eq!((dev.queues[1].sq, dev.queues[1].cq), ctrl.io.as_ref().map(|io| (io.sq.bus(), io.cq.bus())).unwrap(), "the I/O queues are where the driver put them");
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

    #[test]
    fn nvme_pipeline_refills_each_lane_and_drains_after_an_error() {
        /// The command each lane has in flight, and what was sent and taken.
        struct Row { flying: [Option<usize>; 4], most: usize, sent: usize, kept: Vec<usize>, fail_send: usize, fail_answer: usize }
        impl Lanes for Row {
            fn send(&mut self, lane: usize, index: usize) -> Result<(), HalError> {
                assert_eq!(self.flying[lane], None, "lane {lane} is reused only after its answer");
                if index == self.fail_send {
                    return Err(HalError::InvalidArg);
                }
                assert_eq!(index, self.sent, "every command is sent once, in order");
                self.flying[lane] = Some(index);
                self.sent += 1;
                self.most = self.most.max(self.flying.iter().flatten().count());
                Ok(())
            }
            fn finish(&mut self, lane: usize, index: usize, keep: bool) -> Result<(), HalError> {
                assert_eq!(self.flying[lane].take(), Some(index));
                if index == self.fail_answer {
                    return Err(HalError::Io);
                }
                if keep {
                    self.kept.push(index);
                }
                Ok(())
            }
        }
        let run = |commands, lanes, fail_send, fail_answer| {
            let mut row = Row { flying: [None; 4], most: 0, sent: 0, kept: Vec::new(), fail_send, fail_answer };
            let result = pipeline(&mut row, commands, lanes);
            assert_eq!(row.flying, [None; 4], "nothing is in flight on return");
            (result, row.sent, row.most, row.kept.len())
        };
        let never = usize::MAX;
        assert_eq!(run(11, 4, never, never), (Ok(()), 11, 4, 11));
        assert_eq!(run(3, 4, never, never), (Ok(()), 3, 3, 3));
        assert_eq!(run(0, 4, never, never), (Ok(()), 0, 0, 0));
        assert_eq!(run(11, 4, never, 2), (Err(HalError::Io), 6, 4, 2), "the four in flight are waited for, none follows");
        assert_eq!(run(11, 4, 5, never), (Err(HalError::InvalidArg), 5, 4, 2), "a refused command ends the transfer");
        assert_eq!(run(1, 0, never, never).0, Err(HalError::OutOfMemory));
    }

    #[test]
    fn nvme_sixty_four_tagged_commands_answer_in_any_order() {
        let r = rig();
        let (mut dma, clock) = (r.dma, r.clock);
        let disk = test_disk();
        let dev = MockNvme::new(&r.arena, disk.clone(), 0);
        let mut ctrl = Controller::start(&dev, &mut dma, &clock).expect("the controller starts");
        let mut queue = ctrl.take_queue(0).expect("the I/O queue");
        assert_eq!(queue.depth(), QUEUE_DEPTH, "256 entries hold 64 commands");
        dev.dev.borrow_mut().held = Some(Vec::new());
        let pages: Vec<MockBuf> = (0..QUEUE_DEPTH).map(|_| dma.alloc(PAGE_SIZE, false).expect("a data page")).collect();
        let lba = |round: usize, slot: usize| (2048 + (round * 64 + slot) * 7 % 2040) as u64;
        let mut asked = [0u64; QUEUE_DEPTH];
        let mut idle = u64::MAX;
        // Two thirds of the queue answered a round, the rest left in flight: the slots are
        // reused out of order, and both queues wrap several times.
        for round in 0..30 {
            for slot in slots_of(idle) {
                asked[slot] = lba(round, slot);
                queue.submit_read(&clock, slot, 1, asked[slot], 8, pages[slot].bus(), 0).expect("a read under a free slot");
            }
            assert_eq!(queue.submit_read(&clock, round, 1, 0, 1, pages[round].bus(), 0), Err(HalError::Io), "a slot in flight takes no second command");
            assert_eq!(queue.submit_read(&clock, QUEUE_DEPTH, 1, 0, 1, pages[0].bus(), 0), Err(HalError::Io), "there is no 65th slot");
            assert_eq!(ctrl.read(&clock, 1, 0, 1, pages[0].bus(), 0), Err(HalError::Io), "a single command needs the queue, which is handed out");
            let rings = dev.dev.borrow().cq_rings;
            queue.reap(&clock, |slot, _| panic!("slot {slot} was not answered")).expect("nothing is wrong with a slow controller");
            dev.answer_held(43);
            idle = 0;
            queue.reap(&clock, |slot, answer| {
                assert_eq!((answer, idle & 1 << slot), (Ok(()), 0), "slot {slot} is answered once");
                idle |= 1 << slot;
            })
            .expect("43 completions");
            assert_eq!((idle.count_ones(), dev.dev.borrow().cq_rings), (43, rings + 1), "all taken, with one doorbell write");
            for slot in slots_of(idle) {
                let mut got = vec![0u8; PAGE_SIZE];
                pages[slot].read(0, &mut got);
                let at = asked[slot] as usize * 512;
                assert!(got == disk.bytes[at..at + PAGE_SIZE], "round {round}: slot {slot} holds the LBAs it asked for");
            }
        }

        // A completion the driver already took, posted again after its slot went out anew.
        let repeated = dev.answer_held(21);
        queue.reap(&clock, |_, answer| assert_eq!(answer, Ok(()))).expect("the rest");
        let slot = (repeated[0] >> 16) as usize % QUEUE_DEPTH;
        queue.submit_read(&clock, slot, 1, 2048, 8, pages[slot].bus(), 0).expect("the slot's next command");
        dev.complete(&mut dev.dev.borrow_mut(), 1, repeated);
        assert_eq!(queue.reap(&clock, |slot, _| panic!("slot {slot} was not answered")), Err(HalError::Io), "an earlier command's id does not answer a later one");
        assert!(!queue.is_live(), "the queue is closed");
        assert_eq!(queue.submit_read(&clock, 0, 1, 2048, 8, pages[0].bus(), 0), Err(HalError::Io), "and takes no command");
        assert!(ctrl.stop(&clock) && !ctrl.is_live(), "the controller stopped: no page is its any more");
        assert_eq!(ctrl.restart(&clock), Err(HalError::Io), "no restart while the queue is out");
        ctrl.put_queue(queue);

        // One command of two is never answered.
        ctrl.restart(&clock).expect("the controller restarts");
        let mut queue = ctrl.take_queue(0).expect("the I/O queue");
        dev.dev.borrow_mut().held = Some(Vec::new());
        queue.submit_read(&clock, 5, 1, 2048, 8, pages[5].bus(), 0).expect("a read that is lost");
        clock.wait(COMMAND_TIMEOUT_NS / 2);
        queue.submit_read(&clock, 9, 1, 2048, 8, pages[9].bus(), 0).expect("a later read");
        dev.answer_held(1);
        let mut answered = Vec::new();
        queue.reap(&clock, |slot, answer| answered.push((slot, answer))).expect("the first still has time");
        clock.wait(COMMAND_TIMEOUT_NS / 2 + 1);
        assert_eq!(queue.reap(&clock, |slot, _| panic!("slot {slot} was not answered")), Err(HalError::Io), "a command out for 30 s is given up");
        assert_eq!(queue.in_flight(), 1 << 5, "and named, for its owner to be told");
        assert_eq!(answered, [(9, Ok(()))], "the answer in between was handed out");

        // An error status is one command's, and a window still bounds every tagged write.
        ctrl.put_queue(queue);
        ctrl.restart(&clock).expect("the controller restarts");
        let mut queue = ctrl.take_queue(0).expect("the I/O queue");
        dev.dev.borrow_mut().held = None;
        let w = examine_disk(&mut test_disk()).expect("the store's window");
        let seen = dev.dev.borrow().seen.len();
        assert_eq!(queue.submit_write(&clock, 0, &w, STORE_FIRST - 1, 2, pages[0].bus(), 0), Err(HalError::InvalidArg), "a tagged write outside the window is refused");
        assert_eq!(dev.dev.borrow().seen.len(), seen, "and not sent");
        queue.submit_write(&clock, 0, &w, STORE_FIRST, 8, pages[0].bus(), 0).expect("a write inside the window");
        queue.submit_read(&clock, 1, 1, LBAS, 1, pages[1].bus(), 0).expect("a read past the namespace");
        queue.submit_flush(&clock, 2, &w).expect("a flush");
        let mut answered = Vec::new();
        queue.reap(&clock, |slot, answer| answered.push((slot, answer))).expect("three completions");
        assert_eq!(answered, [(0, Ok(())), (1, Err(HalError::Io)), (2, Ok(()))], "each command has its own status");
        assert!(ctrl.is_live() && queue.is_live(), "an error status leaves the controller up");
    }

    #[test]
    fn nvme_queue_count_is_what_the_controller_grants_and_creates() {
        struct Case { why: &'static str, wanted: u16, granted: u32, broken: Option<(u8, u32, bool)>, pairs_in_memory: usize, queues: u16, enables: u32 }
        let case = |why, wanted, granted, broken, pairs_in_memory, queues, enables| Case { why, wanted, granted, broken, pairs_in_memory, queues, enables };
        let all = usize::MAX;
        for c in [
            case("four asked, 64 granted", 4, 63 << 16 | 63, None, all, 4, 1),
            case("one asked", 1, 63 << 16 | 63, None, all, 1, 1),
            case("none asked", 0, 63 << 16 | 63, None, all, 1, 1),
            case("one granted", 4, 0, None, all, 1, 1),
            case("two completion queues for six submission queues", 4, 1 << 16 | 5, None, all, 2, 1),
            case("two submission queues for six completion queues", 4, 5 << 16 | 1, None, all, 2, 1),
            case("the third completion queue is refused", 4, 3 << 16 | 3, Some((ADMIN_CREATE_CQ, 3, false)), all, 2, 1),
            case("the second submission queue is refused", 4, 3 << 16 | 3, Some((ADMIN_CREATE_SQ, 2, false)), all, 1, 1),
            case("the second submission queue is never answered", 4, 3 << 16 | 3, Some((ADMIN_CREATE_SQ, 2, true)), all, 1, 2),
            case("no memory for a fourth pair", 4, 3 << 16 | 3, None, 3, 3, 1),
        ] {
            let why = c.why;
            let r = rig();
            let (mut dma, clock) = (r.dma, r.clock);
            // Six buffers with the first pair, then two a pair; an odd one more is given back.
            dma.budget = c.pairs_in_memory.saturating_mul(2).saturating_add(5);
            let dev = MockNvme::new(&r.arena, test_disk(), 2);
            dev.dev.borrow_mut().granted = c.granted;
            dev.dev.borrow_mut().broken = c.broken;
            let mut ctrl = Controller::start_queues(&dev, &mut dma, &clock, c.wanted).expect(why);
            assert_eq!((ctrl.io_queues(), dev.dev.borrow().enables), (c.queues, c.enables), "{why}");
            let last = if c.enables == 1 { u32::from(c.wanted.max(1)) - 1 } else { 0 };
            assert_eq!(dev.dev.borrow().queue_count_asked, Some(last << 16 | last), "{why}: as many of both kinds, zero-based");
            for n in 0..c.queues {
                let q = &dev.dev.borrow().queues[usize::from(n) + 1];
                assert_eq!((q.vector, q.completes_to, q.entries), (u32::from(n), u32::from(n) + 1, 256), "{why}: queue {n} has its own vector and completion queue");
            }

            // The queues there are work, whatever the controller did with the others.
            let mut queues: Vec<_> = (0..c.queues).map(|n| ctrl.take_queue(n).expect(why)).collect();
            assert!(ctrl.take_queue(0).is_none() && ctrl.take_queue(c.queues).is_none(), "{why}: each queue is handed out once");
            dma.budget = all;
            let page = dma.alloc(PAGE_SIZE, false).expect("a page");
            for queue in &mut queues {
                queue.submit_read(&clock, 0, 1, 0, 1, page.bus(), 0).expect(why);
                let mut answers = 0;
                queue.reap(&clock, |slot, answer| { assert_eq!((slot, answer), (0, Ok(()))); answers += 1; }).expect(why);
                assert_eq!(answers, 1, "{why}");
            }
            queues.into_iter().for_each(|queue| ctrl.put_queue(queue));
            dma.free(page);
            assert!(ctrl.release(&mut dma, &clock));
            assert_eq!(r.arena.live.get(), 0, "{why}: every buffer was given back");
        }
    }

    #[test]
    fn nvme_queues_run_apart_and_restart_together() {
        let r = rig();
        let (mut dma, clock) = (r.dma, r.clock);
        let disk = test_disk();
        let dev = MockNvme::new(&r.arena, disk.clone(), 0);
        let mut ctrl = Controller::start_queues(&dev, &mut dma, &clock, 3).expect("the controller starts");
        let pages: Vec<MockBuf> = (0..3).map(|_| dma.alloc(PAGE_SIZE, false).expect("a page")).collect();
        let mut q: Vec<_> = (0..3).map(|n| ctrl.take_queue(n).expect("a queue")).collect();

        // The same slot on two queues, both out; meanwhile the third wraps around twice.
        dev.dev.borrow_mut().held = Some(Vec::new());
        q[0].submit_read(&clock, 7, 1, 2048, 8, pages[0].bus(), 0).expect("slot 7 of the first queue");
        q[1].submit_read(&clock, 7, 1, 2056, 8, pages[1].bus(), 0).expect("slot 7 of the second");
        let held = dev.dev.borrow_mut().held.take();
        for n in 0..600u64 {
            q[2].submit_read(&clock, (n % 64) as usize, 1, 2064 + n, 1, pages[2].bus(), 0).expect("the third queue is free");
            let mut answered = None;
            q[2].reap(&clock, |slot, answer| answered = Some((slot, answer))).expect("its own completion only");
            assert_eq!(answered, Some(((n % 64) as usize, Ok(()))), "command {n}");
        }
        assert_eq!([q[0].in_flight(), q[1].in_flight(), q[2].in_flight()], [1 << 7, 1 << 7, 0], "the others wait undisturbed");
        dev.dev.borrow_mut().held = held;
        dev.answer_held(2);
        for n in 0..2 {
            q[n].reap(&clock, |slot, answer| assert_eq!((slot, answer), (7, Ok(())))).expect("the queue's own answer");
            let mut got = vec![0u8; PAGE_SIZE];
            pages[n].read(0, &mut got);
            let at = (2048 + 8 * n) * 512;
            assert!(got == disk.bytes[at..at + PAGE_SIZE], "queue {n} read its own LBAs");
        }

        // The window bounds the writes of every queue.
        dev.dev.borrow_mut().held = None;
        let w = examine_disk(&mut test_disk()).expect("the store's window");
        let seen = dev.dev.borrow().seen.len();
        for queue in &mut q {
            assert_eq!(queue.submit_write(&clock, 0, &w, STORE_LAST, 2, pages[0].bus(), 0), Err(HalError::InvalidArg), "a write that leaves the window");
        }
        assert_eq!(dev.dev.borrow().seen.len(), seen, "none was sent");

        // One queue finds the controller failed. Its restart takes all of them.
        dev.dev.borrow_mut().held = Some(Vec::new());
        q[0].submit_read(&clock, 3, 1, 2048, 8, pages[0].bus(), 0).expect("a read that is lost");
        q[2].submit_read(&clock, 4, 1, 2048, 8, pages[2].bus(), 0).expect("another");
        clock.wait(COMMAND_TIMEOUT_NS + 1);
        assert_eq!(q[2].reap(&clock, |slot, _| panic!("slot {slot} was not answered")), Err(HalError::Io), "the command is given up");
        assert_eq!([q[0].is_live(), q[2].is_live()], [true, false], "each queue finds out for itself");
        let last = q.pop().expect("the third queue");
        assert_eq!((q[0].in_flight(), last.in_flight()), (1 << 3, 1 << 4), "the lost commands of each queue are named");
        q.into_iter().for_each(|queue| ctrl.put_queue(queue));
        assert!(ctrl.stop(&clock), "the controller stopped");
        assert_eq!(ctrl.restart(&clock), Err(HalError::Io), "not while one queue is out");
        assert!(!ctrl.is_live() && ctrl.take_queue(0).is_none(), "a stopped controller hands out none");
        ctrl.put_queue(last);
        dev.dev.borrow_mut().held = None;
        let live = r.arena.live.get();
        ctrl.restart(&clock).expect("with all of them it restarts");
        assert_eq!((ctrl.io_queues(), r.arena.live.get()), (3, live), "three queues again, and nothing allocated");
        for n in 0..3 {
            let mut queue = ctrl.take_queue(n).expect("a queue");
            assert_eq!(queue.in_flight(), 0, "queue {n} came back empty");
            queue.submit_read(&clock, 3, 1, 2048, 8, pages[0].bus(), 0).expect("a read after the restart");
            queue.reap(&clock, |slot, answer| assert_eq!((slot, answer), (3, Ok(())))).expect("its answer");
            assert_eq!(queue.in_flight(), 0);
            ctrl.put_queue(queue);
        }

        // A controller that grants fewer this time.
        dev.dev.borrow_mut().granted = 1 << 16 | 1;
        ctrl.restart(&clock).expect("a restart with two queues");
        assert!(ctrl.io_queues() == 2 && ctrl.take_queue(2).is_none(), "the third is gone");
        pages.into_iter().for_each(|page| dma.free(page));
        assert!(ctrl.release(&mut dma, &clock));
        assert_eq!(r.arena.live.get(), 0, "every buffer was given back, the third queue's too");
    }

    /// Queue memory two threads share, in words.
    #[derive(Clone)]
    struct Words(Arc<Vec<AtomicU32>>);

    impl Words {
        fn new(bytes: usize) -> Self {
            Self(Arc::new((0..bytes / 4).map(|_| AtomicU32::new(0)).collect()))
        }
    }

    impl DmaMem for Words {
        fn bus(&self) -> u64 {
            0
        }
        fn len(&self) -> usize {
            self.0.len() * 4
        }
        fn read(&self, _off: usize, _dst: &mut [u8]) {
            unreachable!("queue entries are read in words")
        }
        fn write(&self, _off: usize, _src: &[u8]) {
            unreachable!("queue entries are written in words")
        }
        fn r32(&self, off: usize) -> u32 {
            self.0[off / 4].load(SeqCst)
        }
        fn w32(&self, off: usize, v: u32) {
            self.0[off / 4].store(v, SeqCst)
        }
        fn r64(&self, off: usize) -> u64 {
            u64::from(self.r32(off)) | u64::from(self.r32(off + 4)) << 32
        }
        fn w64(&self, off: usize, v: u64) {
            self.w32(off, v as u32);
            self.w32(off + 4, (v >> 32) as u32);
        }
    }

    /// The I/O submission doorbell, as a channel to the controller's thread.
    struct Bell(mpsc::Sender<u32>);

    impl Mmio for Bell {
        fn r8(&self, _off: u32) -> u8 {
            unreachable!()
        }
        fn r16(&self, _off: u32) -> u16 {
            unreachable!()
        }
        fn r32(&self, _off: u32) -> u32 {
            unreachable!()
        }
        fn w8(&self, _off: u32, _v: u8) {
            unreachable!()
        }
        fn w16(&self, _off: u32, _v: u16) {
            unreachable!()
        }
        fn w32(&self, off: u32, v: u32) {
            if off == sq_tail_doorbell(1, 0) {
                self.0.send(v).expect("the controller runs");
            }
        }
    }

    /// A futex: a wake reaches only threads that are parked on that word.
    #[derive(Default)]
    struct Futex {
        wakes: Mutex<Vec<(usize, u64)>>,
        woken: Condvar,
        /// Parks nothing ended: in the kernel each would cost a thread `POLL_NS`.
        lost: AtomicU32,
    }

    impl Futex {
        fn count(wakes: &[(usize, u64)], key: usize) -> u64 {
            wakes.iter().find(|(word, _)| *word == key).map_or(0, |(_, count)| *count)
        }
        fn park(&self, word: &AtomicU32, seen: u32) {
            let key = word as *const AtomicU32 as usize;
            let wakes = self.wakes.lock().unwrap();
            if word.load(SeqCst) != seen {
                return;
            }
            let before = Self::count(&wakes, key);
            let (_wakes, wait) = self.woken.wait_timeout_while(wakes, Duration::from_secs(5), |wakes| Self::count(wakes, key) == before).unwrap();
            if wait.timed_out() {
                self.lost.fetch_add(1, SeqCst);
            }
        }
        fn wake(&self, word: &AtomicU32) {
            let key = word as *const AtomicU32 as usize;
            let mut wakes = self.wakes.lock().unwrap();
            match wakes.iter_mut().find(|(word, _)| *word == key) {
                Some((_, count)) => *count += 1,
                None => wakes.push((key, 1)),
            }
            self.woken.notify_all();
        }
    }

    /// What the threads of a test share: one queue, its tags, and the interrupt's word.
    struct Rack {
        queue: Mutex<(QueuePair<Words>, Bell)>,
        tags: Tags,
        futex: Futex,
        irq: AtomicU32,
        /// One word a slot that its command's answer is written to.
        pages: [AtomicU32; QUEUE_DEPTH],
        most_in_flight: AtomicU32,
    }

    struct Waiter<'a> {
        rack: &'a Rack,
        irq_seen: Cell<u32>,
    }

    impl Reaper for Waiter<'_> {
        fn park(&self, word: &AtomicU32, seen: u32) {
            self.rack.futex.park(word, seen)
        }
        fn wake(&self, word: &AtomicU32, _threads: u32) {
            self.rack.futex.wake(word)
        }
        fn reap(&self) {
            let mut guard = self.rack.queue.lock().unwrap();
            let (queue, bell) = &mut *guard;
            self.rack.most_in_flight.fetch_max(queue.busy.count_ones(), SeqCst);
            queue.drain(bell, 0, |slot, cqe| self.rack.tags.answer(slot, cqe.status >> 1 == 0, self)).expect("every completion names a command in flight");
        }
        fn idle(&self) {
            self.rack.futex.park(&self.rack.irq, self.irq_seen.get());
            self.irq_seen.set(self.rack.irq.load(SeqCst));
        }
    }

    const ENTRIES: u16 = 100;
    /// LBAs from here on answer with an error.
    const BAD_LBA: u32 = 1 << 20;

    /// A controller that answers what it has in no order and in bursts of no fixed size.
    fn run_device(rack: &Rack, sq: Words, cq: Words, bell: mpsc::Receiver<u32>) {
        let (mut head, mut tail, mut phase, mut random) = (0u32, 0usize, 1u32, 0x9E37_79B9u32);
        let mut held: Vec<(u32, u32, u32)> = Vec::new();
        loop {
            let rung = if held.is_empty() { bell.recv().ok() } else { bell.try_recv().ok() };
            match rung {
                Some(new_tail) => {
                    while head != new_tail {
                        let at = head as usize * SQE_LEN;
                        held.push((sq.r32(at) >> 16, sq.r32(at + 24), sq.r32(at + 40)));
                        head = (head + 1) % u32::from(ENTRIES);
                    }
                }
                None if held.is_empty() => return, // the driver is gone
                None => {}
            }
            random = random.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            for _ in 0..(random >> 24) as usize % (held.len() + 1) {
                random = random.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let (cid, page, lba) = held.swap_remove((random >> 8) as usize % held.len());
                rack.pages[page as usize].store(!lba, SeqCst);
                cq.w32(tail * CQE_LEN + 8, head | 1 << 16);
                cq.w32(tail * CQE_LEN + 12, cid | (u32::from(lba >= BAD_LBA) << 1 | phase) << 16);
                tail += 1;
                if tail == usize::from(ENTRIES) {
                    (tail, phase) = (0, phase ^ 1);
                }
            }
            rack.irq.fetch_add(1, SeqCst);
            rack.futex.wake(&rack.irq);
            std::thread::yield_now();
        }
    }

    #[test]
    fn nvme_threads_share_the_queue_and_lose_no_answer_or_wake() {
        let (sq, cq) = (Words::new(usize::from(ENTRIES) * SQE_LEN), Words::new(usize::from(ENTRIES) * CQE_LEN));
        let (ring, bell) = mpsc::channel();
        let rack = Rack {
            queue: Mutex::new((QueuePair::new(sq.clone(), cq.clone(), ENTRIES, 1), Bell(ring))),
            tags: Tags::new(),
            futex: Futex::default(),
            irq: AtomicU32::new(0),
            pages: [const { AtomicU32::new(0) }; QUEUE_DEPTH],
            most_in_flight: AtomicU32::new(0),
        };
        rack.tags.open(rack.queue.lock().unwrap().0.depth());
        const THREADS: u32 = 12;
        std::thread::scope(|scope| {
            let workers: Vec<_> = (0..THREADS)
                .map(|id| {
                    let rack = &rack;
                    scope.spawn(move || {
                        let on = Waiter { rack, irq_seen: Cell::new(rack.irq.load(SeqCst)) };
                        for round in 0..150u32 {
                            // Up to 16 slots a thread: 12 threads want three times what there is.
                            let slots = rack.tags.claim(1 + ((id * 5 + round) % 16) as usize, &on);
                            let lba = |slot: usize| (id * 1000 + round) * 64 + slot as u32 + if (round + slot as u32) % 11 == 0 { BAD_LBA } else { 0 };
                            for slot in slots_of(slots) {
                                rack.tags.expect(slot);
                                let mut guard = rack.queue.lock().unwrap();
                                let (queue, bell) = &mut *guard;
                                queue.submit(bell, 0, slot, 0, sqe_read(1, u64::from(lba(slot)), 1, slot as u64, 0), false).expect("a claimed slot is free");
                            }
                            let failed = rack.tags.wait(slots, &on);
                            for slot in slots_of(slots) {
                                assert_eq!(rack.pages[slot].load(SeqCst), !lba(slot), "thread {id}, round {round}: slot {slot} holds its own answer");
                                assert_eq!(failed & 1 << slot != 0, lba(slot) >= BAD_LBA, "and its own status");
                            }
                            rack.tags.release(slots, &on);
                        }
                    })
                })
                .collect();
            let device = scope.spawn(|| run_device(&rack, sq, cq, bell));
            for worker in workers {
                worker.join().expect("a worker");
            }
            // The last doorbell write is in: the device stops when its channel closes.
            let (closed, _) = mpsc::channel();
            rack.queue.lock().unwrap().1 = Bell(closed);
            device.join().expect("the device");
        });
        assert_eq!(rack.futex.lost.load(SeqCst), 0, "no thread slept through its wake");
        assert!(rack.most_in_flight.load(SeqCst) > 16, "commands of several threads were in flight at once");
        assert_eq!((rack.tags.free.load(SeqCst), rack.tags.led.load(SeqCst)), (u64::MAX, false), "every slot came back and nobody leads");
    }

    /// A thread that decided to park, and what the others do before it gets there.
    struct Late<'a> {
        tags: &'a Tags,
        meanwhile: &'a dyn Fn(&Late),
        parks: Cell<u32>,
        wakes: Cell<u32>,
    }

    impl Reaper for Late<'_> {
        fn park(&self, word: &AtomicU32, seen: u32) {
            self.parks.set(self.parks.get() + 1);
            assert_eq!(self.parks.get(), 1, "one change is enough to go on");
            (self.meanwhile)(self);
            assert_ne!(word.load(SeqCst), seen, "the wake came before the sleep, so the word must say so");
        }
        fn wake(&self, _word: &AtomicU32, threads: u32) {
            self.wakes.set(self.wakes.get() + threads);
        }
        fn reap(&self) {
            self.tags.answer(1, true, self);
        }
        fn idle(&self) {
            panic!("the first reap answers the command");
        }
    }

    #[test]
    fn nvme_tags_wake_that_comes_before_the_sleep_is_seen() {
        let tags = Tags::new();
        tags.open(2);
        let late = |meanwhile| Late { tags: &tags, meanwhile, parks: Cell::new(0), wakes: Cell::new(0) };

        // Another thread leads, and steps down: this one has to take over.
        let on = late(&|on: &Late| {
            on.tags.led.store(false, SeqCst);
            on.tags.hand_over(on);
        });
        assert_eq!(tags.claim(2, &on), 0b11);
        tags.led.store(true, SeqCst);
        tags.expect(1);
        assert_eq!((tags.wait(0b10, &on), on.parks.get()), (0, 1), "the command was answered by the thread itself");
        assert!(on.wakes.get() >= 1 && !tags.led.load(SeqCst), "it was woken to lead, and does not any more");

        // The leader answers this thread's command: with an error, which is its result.
        let on = late(&|on: &Late| on.tags.answer(1, false, on));
        tags.led.store(true, SeqCst);
        tags.expect(1);
        assert_eq!((tags.wait(0b10, &on), on.parks.get(), on.wakes.get()), (0b10, 1, 1), "the failed slot is named");
        tags.led.store(false, SeqCst);

        // Every slot is taken, then one comes back.
        let on = late(&|on: &Late| on.tags.release(0b01, on));
        assert_eq!((tags.claim(2, &on), on.parks.get(), on.wakes.get()), (0b01, 1, 1), "the slot that came back, and only that one");
    }
}
