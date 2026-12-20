//! Slot 1: `virtio-fs` (device ID 26, tag `"workspace"`): a `git`-compatible
//! FUSE 7.31 server over the [`CowOverlayFs`] workspace (Plan §3.4).
//!
//! Q0 is the high-priority queue (`FORGET`, `BATCH_FORGET`), Q1 the request
//! queue. A request runs only when it is whole: the declared length must fit
//! the chain, each opcode's fixed arguments must be present, names must end
//! the body exactly, and the driver's buffer must hold the fixed-size reply,
//! so a short or truncated request changes nothing. Before a request changes
//! anything, its reply buffer is reserved and the guest pages of its reply
//! and of the used ring are made writable; the reply and the used entry are
//! then stored without allocating, so they cannot fail to land after the
//! change. `READ`/`WRITE` are capped at [`FS_MAX_IO`].
//!
//! Budget: a request starts only when the most it can cost (the request
//! read, its largest reply, and the host bytes it can copy) fits what the
//! service has left; that is worked out from its header (and, for the
//! reads, the 40-byte `fuse_read_in` naming the reply size, read once and
//! kept as the start of the body) before the rest of its body is copied,
//! and a request that does not fit waits, its body uncopied, in its queue
//! for the next service. The bytes a request reads are charged as they are
//! read, the rest at its completion. Host bytes copied before a request (a
//! host read of the workspace) are never charged to it.
//! Work that grows with the guest's data runs in bounded steps across polls,
//! its chain in flight and nothing else on this device served meanwhile: a
//! `BATCH_FORGET` of any size (at most [`FORGET_STEP`] entries a step) and
//! the resize a `WRITE` or `SETATTR` needs (at most [`FS_STEP_BYTES`] a
//! step). Each step is charged as it runs and runs only within the budget
//! left over its chain's completion, so a service never spends more than
//! its budget. Work in flight belongs to its queue's configuration: the
//! driver stopping that queue (`QUEUE_READY = 0`) or resetting the device
//! drops it, a resize rolled back, without touching guest RAM.
//!
//! When a session ends (`STATUS = 0`, `DESTROY`, a new `INIT`) its references
//! go at once and its handles are set aside whole; the handles and their
//! cursors are then freed at most [`REAP_PER_POLL`] per service and the
//! slots the references leave unreferenced swept at most [`SWEEP_PER_POLL`]
//! per service (a budget unit each), before any other request is served.
//! That maintenance runs even while the driver has the device stopped: the
//! transport keeps asking for services until it is done. Times come from
//! the VM's virtual wall clock. The handlers are in
//! `virtio_fs_ops`, the session checkpoint in `virtio_fs_state`.
use super::{
    cow_fs::{errno::*, CowOverlayFs},
    cow_fs_job::ResizeJob,
    cow_fs_vfs::MountedWorkspace,
    fallible_map::FallibleMap,
    fuse_wire::*,
    virtio_mmio::{
        chain_cost, config_bytes, ChainPoll, ChainReader, ChainWriter, DescChain, QueueError, Segment, VirtioDevice,
        Virtqueue, VIRTIO_ID_FS,
    },
};
pub use super::virtio_fs_state::{FuseServerState, OpenHandle};
use crate::{
    audit::{AuditEvent, VmAuditRing},
    GuestRam, SoftVmError,
};
use alloc::vec::Vec;

pub use super::fuse_wire::FS_MAX_IO;
pub const FS_TAG: &str = "workspace";
pub const FS_QUEUES: usize = 2;
/// Open file and directory handles the server tracks at once (`ENFILE` past it).
pub const MAX_OPEN_HANDLES: usize = 4096;
/// Directory cursors (checkpoints and latest replies) across all handles; a
/// reply that needs more stops short, or is `ENOMEM` when nothing fits.
pub const MAX_DIR_CURSORS: usize = 4096;
/// The cookie of the first real directory entry: 1 and 2 are `.` and `..`.
pub const FIRST_ENTRY_COOKIE: u64 = 3;
/// Every `MARK_EVERY`th cookie from [`FIRST_ENTRY_COOKIE`] is a checkpoint.
pub const MARK_EVERY: u64 = 32;
/// Bytes one resize step copies or zeroes.
pub const FS_STEP_BYTES: usize = 64 * 1024;
/// `BATCH_FORGET` entries one step forgets.
pub const FORGET_STEP: usize = 256;
/// Slots the reference sweep after a session visits per service (one budget unit each).
pub const SWEEP_PER_POLL: usize = 256;
/// Handles and cursors of an ended session freed per service (one budget unit each).
pub const REAP_PER_POLL: usize = 64;
/// Request bodies beyond a full `WRITE` are refused.
const MAX_REQ_BODY: u64 = FS_MAX_IO as u64 + 4096;

/// One whole request, read out of its chain.
pub(super) struct Req {
    pub opcode: u32,
    pub unique: u64,
    pub node: u64,
    pub uid: u32,
    pub gid: u32,
    pub body: Vec<u8>,
    /// Payload bytes the driver's buffer holds after the reply header.
    pub max_payload: usize,
    pub replies: bool,
    /// Chain bytes read for it.
    pub bytes_read: u64,
    /// Of `bytes_read`, the whole 64s charged as they were read (see `serve`).
    pub billed: u64,
}

impl Req {
    /// The payload its reply may carry (see `reply_room`).
    fn room(&self) -> usize {
        if self.replies {
            reply_room(self.opcode, &self.body, self.max_payload)
        } else {
            0
        }
    }

    /// See [`worst_bytes`].
    fn worst_bytes(&self) -> u64 {
        worst_bytes(self.opcode, self.room(), self.replies, self.body.len() as u64, self.unbilled_read())
    }

    /// The chain bytes read and not yet charged (less than 64).
    fn unbilled_read(&self) -> u64 {
        self.bytes_read - self.billed
    }
}

/// The most chain bytes and host bytes serving a request can move: the
/// request read, the whole reply (`room` payload bytes), and what a `READ`
/// (the provider's bytes) or a `WRITE` (the data) copies. Resize steps are
/// charged on their own.
fn worst_bytes(opcode: u32, room: usize, replies: bool, body_len: u64, bytes_read: u64) -> u64 {
    let room = room as u64;
    let reply = if replies { FUSE_OUT_HEADER as u64 + room } else { 0 };
    let work = match opcode {
        op::READ => room,
        op::WRITE => body_len.saturating_sub(40),
        _ => 0,
    };
    bytes_read.saturating_add(reply).saturating_add(work)
}

/// A `BATCH_FORGET` with entries left; its chain stays in flight.
pub(super) struct PendingBatchForget {
    queue: usize,
    generation: u64,
    head: u16,
    segments: Vec<Segment>,
    /// Chain bytes consumed so far (header, count, forgotten entries); every
    /// whole 64 of them is charged as the entries are forgotten.
    offset: u64,
    remaining: u32,
}

/// A request in flight across polls, bound to its queue's generation.
enum Parked {
    Forget(PendingBatchForget),
    Resize { queue: usize, generation: u64, chain: DescChain, req: Req, job: ResizeJob },
}

impl Parked {
    fn queue(&self) -> (usize, u64) {
        match self {
            Parked::Forget(p) => (p.queue, p.generation),
            Parked::Resize { queue, generation, .. } => (*queue, *generation),
        }
    }
}

pub struct VirtioFsDevice {
    tag: [u8; 36],
    pub(super) fs: CowOverlayFs,
    pub(super) mounted: bool,
    pub(super) proto_minor: u32,
    pub(super) flags: u32,
    pub(super) max_write: u32,
    pub(super) max_readahead: u32,
    pub(super) next_fh: u64,
    pub(super) open_files: FallibleMap<u64, OpenHandle>,
    /// Handles of ended sessions, freed a few at a time (see the module docs).
    dead_handles: Vec<FallibleMap<u64, OpenHandle>>,
    /// Cursors over every handle (`marks` and `batch`), at most [`MAX_DIR_CURSORS`].
    pub(super) cursor_count: usize,
    parked: Option<Parked>,
    /// The last request's body (its allocation reused).
    pub(super) body: Vec<u8>,
    reply: Vec<u8>,
    /// Requests answered with an error, or dropped for want of a reply buffer.
    pub errors: u64,
}

impl Default for VirtioFsDevice {
    fn default() -> Self {
        Self::new(CowOverlayFs::empty())
    }
}

pub(super) fn busy_err() -> SoftVmError {
    SoftVmError::NotQuiescent("virtio-fs is mounted")
}

impl VirtioFsDevice {
    pub fn new(fs: CowOverlayFs) -> Self {
        let mut tag = [0u8; 36];
        tag[..FS_TAG.len()].copy_from_slice(FS_TAG.as_bytes());
        Self {
            tag,
            fs,
            mounted: false,
            proto_minor: 0,
            flags: 0,
            max_write: 0,
            max_readahead: 0,
            next_fh: 1,
            open_files: FallibleMap::new(),
            dead_handles: Vec::new(),
            cursor_count: 0,
            parked: None,
            body: Vec::new(),
            reply: Vec::new(),
            errors: 0,
        }
    }

    /// A FUSE session is up (`INIT` answered, no `DESTROY` or reset since).
    pub fn is_mounted(&self) -> bool {
        self.mounted
    }
    /// A request is in flight across polls (a long `BATCH_FORGET` or resize).
    pub fn has_request_in_flight(&self) -> bool {
        self.parked.is_some()
    }
    pub fn negotiated_flags(&self) -> u32 {
        self.flags
    }
    pub fn open_handles(&self) -> usize {
        self.open_files.len()
    }
    pub fn dir_cursor_count(&self) -> usize {
        self.cursor_count
    }
    pub fn fs(&self) -> &CowOverlayFs {
        &self.fs
    }
    /// The workspace for the host to read and diff, mounted or not; host
    /// reads are not charged to the guest.
    pub fn workspace_vfs(&mut self) -> MountedWorkspace<'_> {
        MountedWorkspace::new(&mut self.fs)
    }

    pub(super) fn check_idle(&self) -> Result<(), SoftVmError> {
        if self.mounted || self.parked.is_some() {
            Err(busy_err())
        } else {
            Ok(())
        }
    }

    /// The workspace to change, only while no session is up and no request
    /// is in flight: the guest caches inode numbers, which must never reach
    /// a changed tree behind its back. Any sweep left by the last session
    /// is finished first.
    pub(crate) fn fs_mut_unmounted(&mut self) -> Result<&mut CowOverlayFs, SoftVmError> {
        self.check_idle()?;
        self.fs.finish_sweep();
        Ok(&mut self.fs)
    }

    /// Replaces the workspace (refused like [`Self::fs_mut_unmounted`]).
    pub(crate) fn set_fs(&mut self, fs: CowOverlayFs) -> Result<(), SoftVmError> {
        self.check_idle()?;
        self.fs = fs;
        self.clear_handles();
        Ok(())
    }

    /// Drops every overlay change (refused like [`Self::fs_mut_unmounted`]).
    pub(crate) fn rollback_workspace(&mut self) -> Result<(), SoftVmError> {
        self.check_idle()?;
        self.clear_handles();
        self.fs.rollback();
        Ok(())
    }

    pub(super) fn clear_handles(&mut self) {
        self.open_files.clear();
        self.cursor_count = 0;
    }

    /// Drops the request in flight, if any: a resize is rolled back (the
    /// live file untouched), entries a batch already forgot stay forgotten.
    fn cancel_parked(&mut self) {
        if let Some(Parked::Resize { req, job, .. }) = self.parked.take() {
            self.fs.cancel_resize(job);
            self.fs.settle(req.node);
            self.body = req.body;
        }
    }

    /// Room for a session's handles among the ended ones, taken when the
    /// session comes up (`INIT`, a restore): [`Self::end_session`] then sets
    /// them aside without allocating.
    pub(super) fn reserve_teardown(&mut self) -> Result<(), alloc::collections::TryReserveError> {
        self.dead_handles.try_reserve(1)
    }

    /// The session ended: a request in flight, handles, cursors and every
    /// lookup reference go. All of it in O(1), allocating nothing: the
    /// references through the session generation (see `cow_fs_refs`), the
    /// handles set aside whole, into the room [`Self::reserve_teardown`]
    /// took, for [`Self::maintain`] to free.
    pub(super) fn end_session(&mut self) {
        self.mounted = false;
        self.cancel_parked();
        let handles = core::mem::take(&mut self.open_files);
        self.cursor_count = 0;
        if !handles.is_empty() {
            // Only a session that came up holds handles, and it reserved this slot.
            debug_assert!(self.dead_handles.len() < self.dead_handles.capacity());
            if self.dead_handles.try_reserve(1).is_ok() {
                self.dead_handles.push(handles);
            }
        }
        self.fs.drop_all_refs();
    }

    /// Frees at most `max` handles or cursors of ended sessions; the number freed.
    fn reap_handles(&mut self, max: usize) -> usize {
        let mut done = 0;
        while done < max {
            let Some(map) = self.dead_handles.last_mut() else { break };
            done += 1;
            let Some(h) = map.last_mut() else {
                self.dead_handles.pop();
                continue;
            };
            if h.marks.pop().is_none() && h.batch.pop().is_none() {
                map.pop_last();
            }
        }
        done
    }

    /// Cleanup an ended session left: its handles and cursors at most
    /// [`REAP_PER_POLL`], then its unreferenced slots at most
    /// [`SWEEP_PER_POLL`], per call, a budget unit each; `false` (with more
    /// work recorded) while any remains.
    fn maintain(&mut self, poll: &mut ChainPoll) -> bool {
        if !self.dead_handles.is_empty() {
            let freed = self.reap_handles(poll.budget_left().min(REAP_PER_POLL as u64) as usize);
            poll.charge(freed as u64);
        }
        if self.dead_handles.is_empty() && self.fs.refs_sweep_pending() {
            let visited = self.fs.sweep_refs(poll.budget_left().min(SWEEP_PER_POLL as u64) as usize);
            poll.charge(visited as u64);
        }
        if self.has_maintenance() {
            poll.defer();
            return false;
        }
        true
    }

    /// Serves one popped chain; `Ok(false)` when this service must stop
    /// (the chain stays in flight, or went back to the queue for want of
    /// budget).
    #[allow(clippy::too_many_arguments)]
    fn serve(
        &mut self,
        qi: usize,
        chain: DescChain,
        queue: &mut Virtqueue,
        ram: &mut GuestRam,
        audit: &mut VmAuditRing,
        now: u64,
        poll: &mut ChainPoll,
    ) -> Result<bool, QueueError> {
        let mut reader = ChainReader::new(&chain.readable);
        let room = ChainWriter::new(&chain.writable).remaining();
        let mut header = [0u8; FUSE_IN_HEADER];
        let whole = reader.read(ram, &mut header)? == FUSE_IN_HEADER;
        let (len, opcode) = (u32_at(&header, 0), u32_at(&header, 4));
        let replies = !matches!(opcode, op::FORGET | op::BATCH_FORGET | op::INTERRUPT);
        if !whole || (replies && room < FUSE_OUT_HEADER as u64) {
            // A cut header, or no room for even an error: dropped unseen.
            self.errors = self.errors.saturating_add(1);
            poll.complete(queue, ram, chain.head, 0, reader.bytes_read())?;
            return Ok(true);
        }
        let body_len = u64::from(len).checked_sub(FUSE_IN_HEADER as u64).filter(|&b| b <= reader.remaining());
        if opcode == op::BATCH_FORGET {
            // An 8-byte count, then exactly `count` 16-byte entries; any other
            // framing (or no session) forgets nothing.
            let mut remaining = 0;
            if let Some(b) = body_len {
                let mut head = [0u8; 8];
                if b >= 8 && reader.read(ram, &mut head)? == 8 && self.mounted && b == 8 + 16 * u64::from(u32_at(&head, 0)) {
                    remaining = u32_at(&head, 0);
                }
            }
            let offset = reader.bytes_read();
            poll.charge(offset / 64);
            let generation = queue.generation();
            let p = PendingBatchForget { queue: qi, generation, head: chain.head, segments: chain.readable, offset, remaining };
            return self.step_forget(p, queue, ram, poll);
        }
        // Admission before the rest of the body is copied: the reads' size
        // comes from their fixed 40 bytes (read once, here, and kept as the
        // start of the body), everything else from the header.
        let body = body_len.filter(|&b| b <= MAX_REQ_BODY);
        let max_payload = usize::try_from(room.saturating_sub(FUSE_OUT_HEADER as u64)).unwrap_or(usize::MAX);
        let mut fixed = [0u8; 40];
        let sized_by_body = replies && matches!(opcode, op::READ | op::READDIR | op::READDIRPLUS);
        let fixed_len = if sized_by_body { body.map_or(0, |b| b.min(40) as usize) } else { 0 };
        reader.read(ram, &mut fixed[..fixed_len])?;
        let reply_payload = if replies { reply_room(opcode, &fixed[..fixed_len], max_payload) } else { 0 };
        let body_bytes = body.unwrap_or(0);
        if !poll.affords(worst_bytes(opcode, reply_payload, replies, body_bytes, FUSE_IN_HEADER as u64 + body_bytes)) {
            // Not this service: the request waits, unread, in its queue.
            if !queue.unpop() {
                return Err(QueueError::BadChain);
            }
            poll.defer();
            return Ok(false);
        }
        // Host bytes copied before this request are not its own.
        self.fs.take_work_bytes();
        let mut req = Req {
            opcode,
            unique: u64_at(&header, 8),
            node: u64_at(&header, 16),
            uid: u32_at(&header, 24),
            gid: u32_at(&header, 28),
            body: core::mem::take(&mut self.body),
            max_payload,
            replies,
            bytes_read: 0,
            billed: 0,
        };
        req.body.clear();
        let mut early = match body {
            None => Some(EINVAL),
            Some(b) => {
                if req.body.try_reserve(b as usize).is_err() {
                    self.body = req.body;
                    return Err(QueueError::OutOfMemory);
                }
                req.body.extend_from_slice(&fixed[..fixed_len]);
                req.body.resize(b as usize, 0);
                reader.read(ram, &mut req.body[fixed_len..])?;
                None
            }
        };
        // The copy is charged as it happens, each whole 64 bytes (admitted
        // above with the rest), so a request that parks has paid for its
        // input even if its queue then stops; the completion charges the rest.
        req.bytes_read = reader.bytes_read();
        req.billed = req.bytes_read / 64 * 64;
        poll.charge(req.bytes_read / 64);
        let mut job = None;
        if early.is_none() {
            match self.plan(&req) {
                Ok(planned) => job = planned,
                Err(e) => {
                    self.fs.settle(req.node);
                    early = Some(e);
                }
            }
        }
        match job {
            Some(job) => {
                let generation = queue.generation();
                self.run_job(qi, generation, chain, req, job, queue, ram, audit, now, poll)
            }
            None => self.finish(&chain, req, None, early, queue, ram, audit, now, poll).map(|_| true),
        }
    }

    /// Forgets the batch's entries while the budget left over the chain's
    /// completion covers them (at most [`FORGET_STEP`] a step), charging
    /// each whole 64 bytes consumed, then returns the chain: in all,
    /// exactly `chain_cost` of the bytes it read. The used ring is made
    /// ready before this call forgets anything, so the completion that may
    /// follow cannot fail after a reference went.
    fn step_forget(&mut self, mut p: PendingBatchForget, queue: &mut Virtqueue, ram: &mut GuestRam, poll: &mut ChainPoll) -> Result<bool, QueueError> {
        queue.prepare_used_write(ram)?;
        let mut chunk = [0u8; 16 * FORGET_STEP];
        loop {
            let spare = poll.budget_left().saturating_sub(chain_cost(0));
            let afford = spare.saturating_mul(64).saturating_add(63 - p.offset % 64) / 16;
            let n = u64::from(p.remaining).min(FORGET_STEP as u64).min(afford) as usize;
            if !poll.has_room() || (p.remaining > 0 && n == 0) {
                poll.defer();
                self.parked = Some(Parked::Forget(p));
                return Ok(false);
            }
            if p.remaining == 0 {
                break;
            }
            // Made ready above; nothing since moved `next_used`.
            let mut reader = ChainReader::new(&p.segments);
            reader.advance(p.offset);
            if reader.read(ram, &mut chunk[..16 * n])? < 16 * n {
                // The framing was checked against the chain's length.
                return Err(QueueError::BadChain);
            }
            for k in 0..n {
                self.fs.forget(u64_at(&chunk, 16 * k), u64_at(&chunk, 16 * k + 8));
            }
            let before = p.offset / 64;
            p.offset += 16 * n as u64;
            p.remaining -= n as u32;
            poll.charge(p.offset / 64 - before);
        }
        poll.complete_prepared(queue, ram, p.head, 0, 0)?;
        Ok(true)
    }

    /// Runs a resize in steps of at most [`FS_STEP_BYTES`], each within the
    /// budget left over the request's own worst cost (reserved for its
    /// completion), then finishes the request; a job with nothing to copy
    /// (a shrink) finishes with just that reserve.
    #[allow(clippy::too_many_arguments)]
    fn run_job(
        &mut self,
        qi: usize,
        generation: u64,
        chain: DescChain,
        req: Req,
        mut job: ResizeJob,
        queue: &mut Virtqueue,
        ram: &mut GuestRam,
        audit: &mut VmAuditRing,
        now: u64,
        poll: &mut ChainPoll,
    ) -> Result<bool, QueueError> {
        let reserve = chain_cost(req.worst_bytes());
        loop {
            let can_finish = poll.has_room() && poll.budget_left() >= reserve;
            if job.is_done() && can_finish {
                break;
            }
            let spare = poll.budget_left().saturating_sub(reserve);
            if !can_finish || spare == 0 {
                poll.defer();
                self.parked = Some(Parked::Resize { queue: qi, generation, chain, req, job });
                return Ok(false);
            }
            let max = spare.saturating_mul(64).min(FS_STEP_BYTES as u64) as usize;
            self.fs.take_work_bytes();
            let step = self.fs.step_resize(&mut job, max);
            poll.charge(self.fs.take_work_bytes().div_ceil(64));
            if let Err(e) = step {
                self.fs.cancel_resize(job);
                self.fs.settle(req.node);
                return self.finish(&chain, req, None, Some(e), queue, ram, audit, now, poll).map(|_| true);
            }
        }
        self.finish(&chain, req, Some(job), None, queue, ram, audit, now, poll).map(|_| true)
    }

    /// Answers `req` (with `early`'s error, else by its handler once `job`
    /// is installed) and returns its chain. The reply buffer, the reply's
    /// guest pages and the used ring are made ready before anything changes;
    /// storing the reply and the used entry afterwards allocates nothing.
    #[allow(clippy::too_many_arguments)]
    fn finish(
        &mut self,
        chain: &DescChain,
        req: Req,
        job: Option<ResizeJob>,
        early: Option<i32>,
        queue: &mut Virtqueue,
        ram: &mut GuestRam,
        audit: &mut VmAuditRing,
        now: u64,
        poll: &mut ChainPoll,
    ) -> Result<(), QueueError> {
        let mut writer = ChainWriter::new(&chain.writable);
        let room = req.room();
        let mut out = core::mem::take(&mut self.reply);
        out.clear();
        let early = early.or(out.try_reserve(room).err().map(|_| ENOMEM));
        let reply_bytes = if req.replies { (FUSE_OUT_HEADER + room) as u64 } else { 0 };
        let ready = writer.prepare_writes(ram, reply_bytes).and_then(|_| queue.prepare_used_write(ram));
        let job = match job {
            Some(job) if ready.is_err() || early.is_some() => {
                self.fs.cancel_resize(job);
                self.fs.settle(req.node);
                None
            }
            job => job,
        };
        if let Err(err) = ready {
            (self.reply, self.body) = (out, req.body);
            return Err(err);
        }
        let result = match (early, job) {
            (Some(e), _) => req.replies.then_some(Err(e)),
            (None, Some(job)) => match self.fs.commit_resize(job) {
                Ok(_) => self.handle(&req, &mut out, now),
                Err(e) => Some(Err(e)),
            },
            (None, None) => self.handle(&req, &mut out, now),
        };
        if let Some(kind) = self.fs.take_quota_hit() {
            audit.push(AuditEvent::FsQuotaHit { kind });
        }
        if let Some(result) = result {
            let error = match result {
                // Never more than the room prepared (and charged) for it.
                Ok(()) if out.len() <= room => 0,
                Ok(()) => {
                    self.undo_reply(req.opcode, &out);
                    EIO
                }
                Err(err) => err,
            };
            if error != 0 {
                out.clear();
                self.errors = self.errors.saturating_add(1);
            }
            let mut head = [0u8; FUSE_OUT_HEADER];
            head[0..4].copy_from_slice(&((FUSE_OUT_HEADER + out.len()) as u32).to_le_bytes());
            head[4..8].copy_from_slice(&error.to_le_bytes());
            head[8..16].copy_from_slice(&req.unique.to_le_bytes());
            if let Err(err) = writer.write_prepared(ram, &head).and_then(|_| writer.write_prepared(ram, &out)) {
                self.undo_reply(req.opcode, &out);
                (self.reply, self.body) = (out, req.body);
                return Err(err);
            }
        }
        let moved = req.unbilled_read().saturating_add(writer.bytes_written()).saturating_add(self.fs.take_work_bytes());
        (self.reply, self.body) = (out, req.body);
        poll.complete_prepared(queue, ram, chain.head, writer.written(), moved)
    }
}

impl VirtioDevice for VirtioFsDevice {
    fn device_id(&self) -> u32 {
        VIRTIO_ID_FS
    }

    fn features(&self) -> u64 {
        0
    }

    fn queue_count(&self) -> usize {
        FS_QUEUES
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        // tag[36], num_request_queues: u32.
        let mut config = [0u8; 40];
        config[..36].copy_from_slice(&self.tag);
        config[36..40].copy_from_slice(&1u32.to_le_bytes());
        config_bytes(&config, offset, data);
    }

    /// An ended session's cleanup goes first (see [`Self::maintain`]), then
    /// a request in flight (only while its queue is still the one it came
    /// from); until both end nothing else is served.
    fn process(
        &mut self,
        queues: &mut [Virtqueue],
        ram: &mut GuestRam,
        audit: &mut VmAuditRing,
        wall_ns: u64,
        _features: u64,
        poll: &mut ChainPoll,
    ) -> Result<(), QueueError> {
        if !self.maintain(poll) {
            return Ok(());
        }
        if let Some(parked) = self.parked.take() {
            let (qi, generation) = parked.queue();
            match queues.get_mut(qi).filter(|q| q.ready && q.generation() == generation) {
                None => {
                    // Its queue was stopped or set up anew: drop it, no DMA.
                    self.parked = Some(parked);
                    self.cancel_parked();
                }
                Some(queue) => {
                    let done = match parked {
                        Parked::Forget(p) => self.step_forget(p, queue, ram, poll)?,
                        Parked::Resize { chain, req, job, .. } => {
                            self.run_job(qi, generation, chain, req, job, queue, ram, audit, wall_ns, poll)?
                        }
                    };
                    if !done {
                        return Ok(());
                    }
                }
            }
        }
        for (qi, queue) in queues.iter_mut().enumerate() {
            loop {
                if !self.maintain(poll) {
                    return Ok(());
                }
                let Some(chain) = poll.next(queue, ram)? else { break };
                if !self.serve(qi, chain, queue, ram, audit, wall_ns, poll)? {
                    return Ok(());
                }
            }
        }
        Ok(())
    }

    /// The driver is gone, and with it the FUSE session and any request in flight.
    fn reset(&mut self) {
        self.end_session();
    }

    /// Visits nothing on a spent budget (the work stays pending).
    fn maintenance(&mut self, poll: &mut ChainPoll) -> bool {
        if poll.budget_left() == 0 {
            return self.has_maintenance();
        }
        !self.maintain(poll)
    }

    fn has_maintenance(&self) -> bool {
        !self.dead_handles.is_empty() || self.fs.refs_sweep_pending()
    }

    /// A request in flight on a stopped queue is dropped (its resize rolled back).
    fn on_queue_reset(&mut self, queue: usize) {
        if self.parked.as_ref().is_some_and(|p| p.queue().0 == queue) {
            self.cancel_parked();
        }
    }
}
