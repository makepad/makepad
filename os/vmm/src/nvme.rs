//! An NVMe 1.4 controller with one namespace, as a PCI Express endpoint.
//!
//! Written from the NVM Express Base Specification 1.4. Guests drive it with the driver they
//! ship: Windows with `stornvme`, Linux with `nvme`. Interrupts are MSI-X only.
//!
//! Doorbells are handled where they are written: the controller reads the new commands, checks
//! them and hands each transfer to its one disk worker. The worker moves the data between the
//! disk and guest RAM and wakes the event loop, whose [`NvmeController::poll`] posts the
//! completion. So a vCPU never waits for the disk, and the PCI lock is never held for a copy.
//!
//! The worker may touch guest RAM only while [`Dma`] is open. A controller reset, a function
//! level reset and the loss of bus mastering close it, and closing waits for at most the one
//! copy in progress: no transfer lands in memory the guest has taken back.
//!
//! State is saved when the worker is idle ([`NvmeController::settle`]). Commands still in a
//! submission queue stay there and run after the restore.

use std::collections::VecDeque;
use std::sync::atomic::{fence, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};

use crate::guest_mem::GuestMemory;
use crate::irqchip::ApicMessage;
use crate::pci::{update, Bar, Identity, PciFunction, NVME_BAR};
use crate::snapshot::{save_bytes, save_count, state_fields, SaveState, SnapError, StateReader};
use crate::virtio_blk::BlockBackend;
use crate::virtio_mmio::Segment;

pub const CLASS_NVME: u32 = 0x0108_0200;
/// I/O queue pairs: one for each vCPU a VM can have.
const IO_QUEUES: usize = 32;
/// One vector for each completion queue.
const VECTORS: usize = IO_QUEUES + 1;
const QUEUE_ENTRIES: u32 = 1024;
/// Commands at the worker at once. More wait in the guest's queues.
const DEPTH: usize = 256;
const PAGE: u64 = 4096;
/// MDTS: the largest transfer, 2^8 pages.
const MAX_TRANSFER_LOG2: u8 = 8;
const MAX_TRANSFER: u64 = PAGE << MAX_TRANSFER_LOG2;
const CHUNK: usize = 256 * 1024;
const ASYNC_EVENTS: usize = 4;
const NSID: u32 = 1;
const ALL_NAMESPACES: u32 = u32::MAX;

const DOORBELLS: u64 = 0x1000;
const MSIX_TABLE: u64 = 0x2000;
const MSIX_PENDING: u64 = 0x3000;

// The vendor id is a placeholder: MakepadOS has none assigned. Drivers bind to the class.
const IDENTITY: Identity = Identity {
    vendor: 0x4D50, device: 0x4E56, class: CLASS_NVME | 1, subsystem: 1,
    bars: &[Bar { index: 0, size: 0x4000, wide: true, base: NVME_BAR }],
    msix_table: MSIX_TABLE as u32, msix_pending: MSIX_PENDING as u32,
};
const _: () = assert!(DOORBELLS + 8 * (IO_QUEUES as u64 + 1) <= MSIX_TABLE && MSIX_TABLE + 16 * VECTORS as u64 <= MSIX_PENDING);

const CSTS_READY: u32 = 1;
const CSTS_FATAL: u32 = 1 << 1;
const CC_ENABLE: u32 = 1;

/// A status code type and code, as the completion's status field holds them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Status(u16);

impl Status {
    const SUCCESS: Self = Self(0);
    const INVALID_OPCODE: Self = Self(0x01);
    const INVALID_FIELD: Self = Self(0x02);
    const DATA_TRANSFER: Self = Self(0x04);
    const INTERNAL: Self = Self(0x06);
    const INVALID_NAMESPACE: Self = Self(0x0B);
    const SEQUENCE: Self = Self(0x0C);
    const PRP_OFFSET: Self = Self(0x13);
    const LBA_RANGE: Self = Self(0x80);
    const CAPACITY: Self = Self(0x81);
    const CQ_INVALID: Self = Self(0x100);
    const QUEUE_ID: Self = Self(0x101);
    const QUEUE_SIZE: Self = Self(0x102);
    const ASYNC_LIMIT: Self = Self(0x105);
    const VECTOR: Self = Self(0x108);
    const LOG_PAGE: Self = Self(0x109);
    const QUEUE_DELETION: Self = Self(0x10C);
    const NOT_SAVEABLE: Self = Self(0x10D);
    const WRITE_FAULT: Self = Self(0x280);
    const READ_ERROR: Self = Self(0x281);

    /// The 15-bit status field. An error that a retry cannot cure says so.
    fn field(self) -> u16 {
        let retry = matches!(self, Self::SUCCESS | Self::DATA_TRANSFER | Self::INTERNAL | Self::WRITE_FAULT | Self::READ_ERROR);
        self.0 | u16::from(!retry) << 14
    }
}

/// A submission queue entry.
struct Command([u8; 64]);

impl Command {
    fn dword(&self, n: usize) -> u32 {
        self.0[4 * n..4 * n + 4].try_into().map_or(0, u32::from_le_bytes)
    }
    fn qword(&self, n: usize) -> u64 {
        u64::from(self.dword(n)) | u64::from(self.dword(n + 1)) << 32
    }
    fn opcode(&self) -> u8 {
        self.0[0]
    }
    fn id(&self) -> u16 {
        (self.dword(0) >> 16) as u16
    }
    fn nsid(&self) -> u32 {
        self.dword(1)
    }
    fn prps(&self) -> (u64, u64) {
        (self.qword(6), self.qword(8))
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Completion {
    result: u32,
    sq: u16,
    sq_head: u16,
    command: u16,
    status: u16,
}

state_fields!(Completion { result, sq, sq_head, command, status });

#[derive(Default)]
struct SubmissionQueue {
    base: u64,
    entries: u32,
    head: u32,
    tail: u32,
    cq: u16,
    /// Commands at the worker.
    active: u32,
    /// The Delete command that waits for those.
    deletion: Option<u16>,
}

#[derive(Default)]
struct CompletionQueue {
    base: u64,
    entries: u32,
    head: u32,
    tail: u32,
    phase: bool,
    /// `None` while the queue's interrupts are off.
    vector: Option<u16>,
    /// Completions the full queue has no room for.
    waiting: VecDeque<Completion>,
}

state_fields!(SubmissionQueue { base, entries, head, tail, cq, active, deletion });

impl SaveState for CompletionQueue {
    fn save(&self, out: &mut Vec<u8>) -> Result<(), SnapError> {
        self.base.save(out)?;
        self.entries.save(out)?;
        self.head.save(out)?;
        self.tail.save(out)?;
        self.phase.save(out)?;
        self.vector.save(out)?;
        save_count(out, self.waiting.len())?;
        self.waiting.iter().try_for_each(|c| c.save(out))
    }

    fn load(&mut self, r: &mut StateReader<'_>) -> Result<(), SnapError> {
        self.base.load(r)?;
        self.entries.load(r)?;
        self.head.load(r)?;
        self.tail.load(r)?;
        self.phase.load(r)?;
        self.vector.load(r)?;
        self.waiting = (0..r.count(usize::MAX)?).map(|_| r.read()).collect::<Result<_, _>>()?;
        Ok(())
    }
}

impl SubmissionQueue {
    fn is_valid(&self) -> bool {
        (2..=4096).contains(&self.entries) && self.head < self.entries && self.tail < self.entries
    }
}

impl CompletionQueue {
    fn is_valid(&self) -> bool {
        (2..=4096).contains(&self.entries) && self.head < self.entries && self.tail < self.entries
            && self.vector.is_none_or(|v| usize::from(v) < VECTORS)
    }

    fn is_full(&self) -> bool {
        (self.tail + 1) % self.entries == self.head
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Shutdown {
    #[default]
    None = 0,
    /// The final flush waits for its turn at the worker.
    Requested = 1,
    Flushing = 2,
    Complete = 3,
}

impl SaveState for Shutdown {
    fn save(&self, out: &mut Vec<u8>) -> Result<(), SnapError> {
        (*self as u8).save(out)
    }

    fn load(&mut self, r: &mut StateReader<'_>) -> Result<(), SnapError> {
        *self = match r.read::<u8>()? {
            0 => Self::None,
            1 => Self::Requested,
            3 => Self::Complete,
            _ => return Err(SnapError::Invalid),
        };
        Ok(())
    }
}

/// Everything a controller reset clears but the admin queue registers.
struct Queues {
    submission: [Option<SubmissionQueue>; VECTORS],
    completion: [Option<CompletionQueue>; VECTORS],
    /// Asynchronous Event Request commands the guest left with us.
    event_requests: Vec<u16>,
    /// An event (its completion dword 0) nobody has asked for yet.
    event: Option<u32>,
    features: Features,
}

impl Default for Queues {
    fn default() -> Self {
        Self {
            submission: std::array::from_fn(|_| None), completion: std::array::from_fn(|_| None),
            event_requests: Vec::new(), event: None, features: Features::default(),
        }
    }
}

/// Feature values by identifier. The ones without a field here are constant.
struct Features {
    plain: [u32; 16],
    /// Vectors whose coalescing the guest turned off.
    vectors: u64,
}

const FEATURE_POWER: u8 = 0x02;
const FEATURE_WRITE_CACHE: u8 = 0x06;
const FEATURE_QUEUES: u8 = 0x07;
const FEATURE_VECTOR: u8 = 0x09;

impl Default for Features {
    fn default() -> Self {
        let mut plain = [0; 16];
        plain[0x04] = 343; // over-temperature threshold in kelvin
        plain[usize::from(FEATURE_WRITE_CACHE)] = 1;
        Self { plain, vectors: 0 }
    }
}

state_fields!(Features { plain, vectors });

impl SaveState for Queues {
    fn save(&self, out: &mut Vec<u8>) -> Result<(), SnapError> {
        self.submission.save(out)?;
        self.completion.save(out)?;
        save_count(out, self.event_requests.len())?;
        self.event_requests.iter().try_for_each(|id| id.save(out))?;
        self.event.save(out)?;
        self.features.save(out)
    }

    fn load(&mut self, r: &mut StateReader<'_>) -> Result<(), SnapError> {
        self.submission.load(r)?;
        self.completion.load(r)?;
        self.event_requests = (0..r.count(ASYNC_EVENTS)?).map(|_| r.read()).collect::<Result<_, _>>()?;
        self.event.load(r)?;
        self.features.load(r)?;
        let completion = |q: &SubmissionQueue| self.completion.get(usize::from(q.cq)).is_some_and(Option::is_some);
        if self.completion.iter().flatten().any(|q| !q.is_valid())
            || self.submission.iter().flatten().any(|q| !q.is_valid() || q.active != 0 || !completion(q)) {
            return Err(SnapError::Invalid);
        }
        Ok(())
    }
}

#[derive(Debug)]
enum Work {
    Read,
    /// `durable` also flushes: forced unit access, or the volatile cache is off.
    Write { durable: bool },
    Flush,
    WriteZeroes { durable: bool },
    /// Byte ranges.
    Discard(Vec<(u64, u64)>),
    Save,
    Load,
}

/// One transfer at the worker, and its answer on the way back.
struct Job {
    work: Work,
    offset: u64,
    len: u64,
    segments: Vec<Segment>,
    sq: u16,
    command: u16,
    status: Status,
    /// The disk's own snapshot state, for `Save` and `Load`.
    state: Vec<u8>,
}

/// The worker's way into guest RAM.
#[derive(Default)]
struct Dma {
    open: bool,
    mem: GuestMemory,
}

fn lock(dma: &Mutex<Dma>) -> MutexGuard<'_, Dma> {
    dma.lock().unwrap_or_else(|e| e.into_inner())
}

impl Job {
    fn new(work: Work, sq: u16, command: u16) -> Self {
        Self { work, offset: 0, len: 0, segments: Vec::new(), sq, command, status: Status::SUCCESS, state: Vec::new() }
    }

    fn run(&mut self, disk: &mut dyn BlockBackend, dma: &Mutex<Dma>, buffer: &mut [u8]) {
        let done = match &self.work {
            Work::Read | Work::Write { .. } => self.transfer(disk, dma, buffer),
            Work::Flush => disk.flush().then_some(()).ok_or(Status::WRITE_FAULT),
            Work::WriteZeroes { durable } => {
                let ok = disk.write_zeroes(self.offset, self.len) && (!durable || disk.flush());
                ok.then_some(()).ok_or_else(|| write_error(disk))
            }
            Work::Discard(ranges) => ranges.iter().all(|&(offset, len)| disk.discard(offset, len)).then_some(()).ok_or(Status::WRITE_FAULT),
            Work::Save => disk.save_state(&mut self.state).map_err(|_| Status::INTERNAL),
            Work::Load => {
                let mut r = StateReader::new(&self.state);
                disk.load_state(&mut r).and_then(|()| r.finish()).map_err(|_| Status::INTERNAL)
            }
        };
        self.status = done.err().unwrap_or(Status::SUCCESS);
    }

    fn transfer(&self, disk: &mut dyn BlockBackend, dma: &Mutex<Dma>, buffer: &mut [u8]) -> Result<(), Status> {
        let mut segments = self.segments.iter().copied();
        let mut segment = Segment { gpa: 0, len: 0 };
        // Walks the guest's segments alongside `chunk`, under the lock that a reset takes.
        let mut copy = |chunk: &mut [u8], to_guest: bool| {
            let mut dma = lock(dma);
            if !dma.open {
                return Err(Status::INTERNAL);
            }
            let mut rest = chunk;
            while !rest.is_empty() {
                if segment.len == 0 {
                    segment = segments.next().ok_or(Status::DATA_TRANSFER)?;
                }
                let n = rest.len().min(segment.len as usize);
                let (now, later) = rest.split_at_mut(n);
                let copied = if to_guest { dma.mem.write_bytes(segment.gpa, now) } else { dma.mem.read_bytes(segment.gpa, now) };
                copied.map_err(|_| Status::DATA_TRANSFER)?;
                segment.gpa += n as u64;
                segment.len -= n as u32;
                rest = later;
            }
            Ok(())
        };
        let mut done = 0;
        while done < self.len {
            let chunk = &mut buffer[..(self.len - done).min(CHUNK as u64) as usize];
            if matches!(self.work, Work::Read) {
                if !disk.read_at(self.offset + done, chunk) {
                    return Err(Status::READ_ERROR);
                }
                copy(chunk, true)?;
            } else {
                copy(chunk, false)?;
                if !disk.write_at(self.offset + done, chunk) {
                    return Err(write_error(disk));
                }
            }
            done += chunk.len() as u64;
        }
        if matches!(self.work, Work::Write { durable: true }) && !disk.flush() {
            return Err(Status::WRITE_FAULT);
        }
        Ok(())
    }
}

fn write_error(disk: &dyn BlockBackend) -> Status {
    if disk.is_full() { Status::CAPACITY } else { Status::WRITE_FAULT }
}

type Wake = Arc<dyn Fn() + Send + Sync>;

/// The disk and the thread that owns it. Each job holds a place in both rings until its answer
/// is taken, so neither send can block.
struct Worker {
    jobs: Option<SyncSender<Job>>,
    answers: Receiver<Job>,
    thread: Option<JoinHandle<()>>,
    active: usize,
}

impl Worker {
    fn start(mut disk: Box<dyn BlockBackend>, dma: Arc<Mutex<Dma>>, wake: Wake) -> std::io::Result<Self> {
        let (jobs, queue) = sync_channel::<Job>(DEPTH);
        let (results, answers) = sync_channel(DEPTH);
        let thread = thread::Builder::new().name("nvme".into()).spawn(move || {
            let mut buffer = vec![0; CHUNK];
            while let Ok(mut job) = queue.recv() {
                job.run(&mut *disk, &dma, &mut buffer);
                if results.send(job).is_err() {
                    break;
                }
                wake();
            }
        })?;
        Ok(Self { jobs: Some(jobs), answers, thread: Some(thread), active: 0 })
    }

    fn has_room(&self) -> bool {
        self.active < DEPTH
    }

    /// `false` when the worker is gone.
    fn submit(&mut self, job: Job) -> bool {
        let sent = self.jobs.as_ref().is_some_and(|jobs| jobs.try_send(job).is_ok());
        self.active += usize::from(sent);
        sent
    }

    /// The disk's answer to a `Save` or `Load` while nothing else runs.
    fn ask(&self, work: Work, state: Vec<u8>) -> Result<Vec<u8>, SnapError> {
        if self.active != 0 {
            return Err(SnapError::Busy);
        }
        let jobs = self.jobs.as_ref().ok_or(SnapError::Busy)?;
        jobs.try_send(Job { state, ..Job::new(work, 0, 0) }).map_err(|_| SnapError::Busy)?;
        let job = self.answers.recv().map_err(|_| SnapError::Busy)?;
        if job.status == Status::SUCCESS { Ok(job.state) } else { Err(SnapError::Layout) }
    }

    fn stop(&mut self) {
        // Closing the producer drains submitted writes in order.
        drop(self.jobs.take());
        if self.thread.take().is_some_and(|thread| thread.join().is_err()) {
            eprintln!("nvme worker panicked");
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.stop();
    }
}

/// What the guest is told about the disk. A restored controller must match all of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NvmeConfig {
    /// At most 20 ASCII characters.
    pub serial: String,
    /// The namespace's UUID, and part of the subsystem's name.
    pub uuid: [u8; 16],
    /// 512 or 4096. It must be the block size of a [`crate::vgpt::VirtualGpt`] below.
    pub lba_size: u32,
}

pub struct NvmeController {
    config: NvmeConfig,
    pci: PciFunction<VECTORS>,
    mem: GuestMemory,
    dma: Arc<Mutex<Dma>>,
    worker: Worker,
    wake: Wake,
    disk_len: u64,
    cc: u32,
    /// The enable bit is set, but commands of the last life are still at the worker.
    enabling: bool,
    status: u32,
    shutdown: Shutdown,
    admin_sizes: u32,
    admin_submission: u64,
    admin_completion: u64,
    queues: Queues,
    /// The submission queue to look at next.
    turn: u16,
}

impl NvmeController {
    /// `wake` schedules a [`Self::poll`]. The controller has no guest RAM until
    /// [`Self::connect`]. `None` for a block size or serial number NVMe cannot express.
    pub fn new(config: NvmeConfig, disk: Box<dyn BlockBackend>, wake: Wake) -> Option<std::io::Result<Self>> {
        let lba = u64::from(config.lba_size);
        if !matches!(lba, 512 | 4096) || config.serial.len() > 20 || !config.serial.bytes().all(|b| (0x20..0x7F).contains(&b)) || disk.len() < lba {
            return None;
        }
        let disk_len = disk.len() / lba * lba;
        let dma = Arc::<Mutex<Dma>>::default();
        Some(Worker::start(disk, dma.clone(), wake.clone()).map(|worker| Self {
            config, pci: PciFunction::new(&IDENTITY), mem: GuestMemory::new(), dma, worker, wake, disk_len,
            cc: 0, enabling: false, status: 0, shutdown: Shutdown::None,
            admin_sizes: 0, admin_submission: 0, admin_completion: 0, queues: Queues::default(), turn: 0,
        }))
    }

    /// Gives the controller the guest's RAM, and lets a restored one continue.
    pub fn connect(&mut self, mem: &mut GuestMemory) {
        self.mem = mem.shared_view();
        *lock(&self.dma) = Dma { open: self.is_ready() && self.pci.bus_master(), mem: mem.shared_view() };
        (self.wake)();
    }

    fn is_ready(&self) -> bool {
        self.status & (CSTS_READY | CSTS_FATAL) == CSTS_READY
    }

    pub fn config_dword(&self, reg: u32) -> u32 {
        self.pci.config_dword(reg)
    }

    pub fn config_write(&mut self, reg: u32, size: u8, value: u32) {
        let master = self.pci.bus_master();
        if self.pci.config_write(reg, size, value) {
            self.reset();
            (self.cc, self.admin_sizes, self.admin_submission, self.admin_completion) = (0, 0, 0, 0);
            self.pci.reset(&IDENTITY);
        } else if master != self.pci.bus_master() {
            lock(&self.dma).open = !master && self.is_ready();
            if !master {
                self.service();
            }
        }
    }

    pub fn take_msix(&mut self, out: &mut Vec<ApicMessage>) {
        self.pci.take_msix(out);
    }

    /// `None` when the address is not this controller's.
    pub fn mmio_read(&self, gpa: u64, size: u8) -> Option<u64> {
        let (_, off) = self.pci.decode(gpa, size)?;
        Some(match off {
            MSIX_PENDING.. => self.pci.msix.read_pending(off - MSIX_PENDING, size),
            MSIX_TABLE.. => self.pci.msix.read_table(off - MSIX_TABLE, size),
            _ if size == 8 => self.register(off) | self.register(off + 4) << 32,
            _ if size == 4 => self.register(off),
            _ => 0,
        })
    }

    fn register(&self, off: u64) -> u64 {
        // Contiguous queues, 10 s to become ready, no doorbell stride, the NVM command set,
        // 4 KiB pages only.
        const CAP: u64 = (QUEUE_ENTRIES as u64 - 1) | 1 << 16 | 20 << 24 | 1 << 37;
        let half = |value: u64, high: bool| if high { value >> 32 } else { value & 0xFFFF_FFFF };
        match off {
            0x00 | 0x04 => half(CAP, off == 4),
            0x08 => 0x0001_0400,
            0x14 => self.cc.into(),
            0x1C => {
                let shutdown = match self.shutdown {
                    Shutdown::None => 0,
                    Shutdown::Requested | Shutdown::Flushing => 1,
                    Shutdown::Complete => 2,
                };
                u64::from(self.status | shutdown << 2)
            }
            0x24 => self.admin_sizes.into(),
            0x28 | 0x2C => half(self.admin_submission, off == 0x2C),
            0x30 | 0x34 => half(self.admin_completion, off == 0x34),
            _ => 0,
        }
    }

    /// `false` when the address is not this controller's.
    pub fn mmio_write(&mut self, gpa: u64, size: u8, value: u64) -> bool {
        let Some((_, off)) = self.pci.decode(gpa, size) else { return false };
        match (off, size) {
            (MSIX_PENDING.., _) => {}
            (MSIX_TABLE.., _) => self.pci.msix.write_table(off - MSIX_TABLE, size, value),
            (DOORBELLS.., 4) => self.doorbell(((off - DOORBELLS) / 4) as usize, value as u32),
            (0x14, 4) => self.configure(value as u32),
            (0x24, 4) => self.admin_sizes = value as u32 & 0x0FFF_0FFF,
            (0x28 | 0x2C, 4 | 8) => {
                update(&mut self.admin_submission, off == 0x2C, size, value);
                self.admin_submission &= !(PAGE - 1);
            }
            (0x30 | 0x34, 4 | 8) => {
                update(&mut self.admin_completion, off == 0x34, size, value);
                self.admin_completion &= !(PAGE - 1);
            }
            _ => {}
        }
        true
    }

    fn configure(&mut self, cc: u32) {
        let old = std::mem::replace(&mut self.cc, cc);
        if old & CC_ENABLE != 0 && cc & CC_ENABLE == 0 {
            self.reset();
            return;
        }
        if old & CC_ENABLE == 0 && cc & CC_ENABLE != 0 {
            self.enabling = true;
            self.enable();
        }
        // A normal or abrupt shutdown both leave the disk flushed.
        if cc & (3 << 14) != 0 && old & (3 << 14) == 0 && self.shutdown == Shutdown::None {
            self.shutdown = Shutdown::Requested;
            self.service();
        }
    }

    /// Ends every command. What the worker still has runs on against a closed [`Dma`], and its
    /// answers are dropped.
    fn reset(&mut self) {
        lock(&self.dma).open = false;
        self.queues = Queues::default();
        self.status = 0;
        self.enabling = false;
        self.shutdown = Shutdown::None;
        self.pci.msix.pending = 0;
    }

    /// Comes up once the worker has nothing left of the last life.
    fn enable(&mut self) {
        if !self.enabling || self.worker.active != 0 {
            return;
        }
        self.enabling = false;
        let (submission, completion) = ((self.admin_sizes & 0xFFF) + 1, (self.admin_sizes >> 16) + 1);
        let fits = |base, entries, size| entries >= 2 && self.mem.contains(base, u64::from(entries) * size);
        // Command set, page size and arbitration have one supported value each.
        if self.cc >> 4 & 0x3FF != 0 || !fits(self.admin_submission, submission, 64) || !fits(self.admin_completion, completion, 16) {
            self.status = CSTS_FATAL;
            return;
        }
        self.queues.completion[0] = Some(CompletionQueue { base: self.admin_completion, entries: completion, phase: true, vector: Some(0), ..CompletionQueue::default() });
        self.queues.submission[0] = Some(SubmissionQueue { base: self.admin_submission, entries: submission, ..SubmissionQueue::default() });
        self.status = CSTS_READY;
        lock(&self.dma).open = self.pci.bus_master();
    }

    fn doorbell(&mut self, index: usize, value: u32) {
        if !self.is_ready() {
            return;
        }
        let queue = index / 2;
        let valid = if index % 2 == 0 {
            self.queues.submission.get_mut(queue).and_then(Option::as_mut).map(|q| {
                let valid = value < q.entries;
                if valid {
                    q.tail = value;
                }
                valid
            })
        } else {
            self.queues.completion.get_mut(queue).and_then(Option::as_mut).map(|q| {
                // The head may only pass entries that were posted.
                let posted = (q.tail + q.entries - q.head) % q.entries;
                let valid = value < q.entries && (value + q.entries - q.head) % q.entries <= posted;
                if valid {
                    q.head = value;
                }
                valid
            })
        };
        match valid {
            Some(true) => self.service(),
            // Error events: a doorbell of no queue, and a value outside the queue.
            None => self.raise_event(0x00),
            Some(false) => self.raise_event(0x01),
        }
    }

    fn raise_event(&mut self, info: u32) {
        self.queues.event.get_or_insert(info << 8 | 0x01 << 16); // type 0: error, log page 1
        self.service();
    }

    /// Event-loop service: posts what the worker finished and reads more commands.
    pub fn poll(&mut self) {
        while let Ok(job) = self.worker.answers.try_recv() {
            self.finish(job);
        }
        self.enable();
        self.service();
    }

    /// Waits for the worker, without reading further commands. Only the supervisor calls it,
    /// with the vCPUs stopped.
    pub fn settle(&mut self) {
        while self.worker.active != 0 {
            let Ok(job) = self.worker.answers.recv() else { return };
            self.finish(job);
            self.enable();
        }
        self.post_waiting();
    }

    /// Lets the worker finish and stops it.
    pub fn stop(&mut self) {
        self.worker.stop();
    }

    fn finish(&mut self, job: Job) {
        self.worker.active -= 1;
        if matches!(job.work, Work::Flush) && job.sq == u16::MAX {
            if self.shutdown == Shutdown::Flushing {
                self.shutdown = Shutdown::Complete;
            }
            return;
        }
        // No queue: a reset ended the command. A new life starts only after the last answer.
        let Some(q) = self.queues.submission.get_mut(usize::from(job.sq)).and_then(Option::as_mut) else { return };
        q.active -= 1;
        let deletion = if q.active == 0 { q.deletion.take() } else { None };
        self.complete(job.sq, job.command, 0, job.status);
        if let Some(command) = deletion {
            self.queues.submission[usize::from(job.sq)] = None;
            self.complete(0, command, 0, Status::SUCCESS);
        }
    }

    /// Reads and starts commands while there is room for them and for their completions.
    fn service(&mut self) {
        if self.shutdown == Shutdown::Requested && self.worker.has_room() && self.worker.submit(Job::new(Work::Flush, u16::MAX, 0)) {
            self.shutdown = Shutdown::Flushing;
        }
        if !self.is_ready() || !self.pci.bus_master() {
            return;
        }
        self.post_waiting();
        self.report_event();
        // One command from each queue in turn, so no queue waits on a busier one.
        let mut idle = 0;
        while idle < VECTORS && self.is_ready() {
            let id = self.turn;
            self.turn = (id + 1) % VECTORS as u16;
            let Some(command) = self.fetch(id) else {
                idle += 1;
                continue;
            };
            idle = 0;
            let answer = if id == 0 { self.admin(&command) } else { self.io(id, &command) };
            match answer {
                Ok(Some(result)) => self.complete(id, command.id(), result, Status::SUCCESS),
                Ok(None) => {}
                Err(status) => self.complete(id, command.id(), 0, status),
            }
        }
        self.report_event();
    }

    fn fetch(&mut self, id: u16) -> Option<Command> {
        let q = self.queues.submission[usize::from(id)].as_mut()?;
        let congested = self.queues.completion[usize::from(q.cq)].as_ref().is_none_or(|cq| !cq.waiting.is_empty());
        if q.head == q.tail || q.deletion.is_some() || congested || (id != 0 && !self.worker.has_room()) {
            return None;
        }
        fence(Ordering::Acquire);
        let mut entry = [0; 64];
        if self.mem.read_bytes(q.base + 64 * u64::from(q.head), &mut entry).is_err() {
            self.status |= CSTS_FATAL;
            return None;
        }
        q.head = (q.head + 1) % q.entries;
        Some(Command(entry))
    }

    fn complete(&mut self, sq: u16, command: u16, result: u32, status: Status) {
        let Some(q) = &self.queues.submission[usize::from(sq)] else { return };
        let completion = Completion { result, sq, sq_head: q.head as u16, command, status: status.field() };
        let cq = q.cq;
        if let Some(queue) = &mut self.queues.completion[usize::from(cq)] {
            queue.waiting.push_back(completion);
        }
        self.post(cq);
    }

    fn post_waiting(&mut self) {
        for id in 0..VECTORS as u16 {
            self.post(id);
        }
    }

    /// Moves waiting completions to the guest's queue.
    fn post(&mut self, id: u16) {
        let Some(q) = &mut self.queues.completion[usize::from(id)] else { return };
        if !self.pci.bus_master() {
            return;
        }
        let mut posted = false;
        while !q.is_full() {
            let Some(c) = q.waiting.pop_front() else { break };
            let at = q.base + 16 * u64::from(q.tail);
            let mut head = [0; 12];
            head[..4].copy_from_slice(&c.result.to_le_bytes());
            head[8..10].copy_from_slice(&c.sq_head.to_le_bytes());
            head[10..].copy_from_slice(&c.sq.to_le_bytes());
            let last = u32::from(c.command) | u32::from(c.status) << 17 | u32::from(q.phase) << 16;
            let written = self.mem.write_bytes(at, &head);
            // The phase bit tells the guest the entry is whole.
            fence(Ordering::Release);
            if written.and_then(|()| self.mem.write_u32(at + 12, last)).is_err() {
                self.status |= CSTS_FATAL;
                return;
            }
            q.tail = (q.tail + 1) % q.entries;
            q.phase ^= q.tail == 0;
            posted = true;
        }
        if let Some(vector) = q.vector.filter(|_| posted) {
            self.pci.msix.raise(vector);
        }
    }

    fn report_event(&mut self) {
        if self.queues.event.is_some() && !self.queues.event_requests.is_empty() {
            let command = self.queues.event_requests.remove(0);
            let event = self.queues.event.take().unwrap_or(0);
            self.complete(0, command, event, Status::SUCCESS);
        }
    }

    /// The guest memory a PRP pair describes, as few segments as it allows.
    fn segments(&self, (first, second): (u64, u64), len: u64) -> Result<Vec<Segment>, Status> {
        let mut segments: Vec<Segment> = Vec::new();
        let mut left = len;
        let mut push = |gpa: u64, left: &mut u64| {
            let n = (PAGE - gpa % PAGE).min(*left);
            *left -= n;
            match segments.last_mut() {
                Some(last) if last.gpa + u64::from(last.len) == gpa => last.len += n as u32,
                _ => segments.push(Segment { gpa, len: n as u32 }),
            }
        };
        if first % 4 != 0 {
            return Err(Status::PRP_OFFSET);
        }
        push(first, &mut left);
        if left != 0 && left <= PAGE {
            if second % PAGE != 0 {
                return Err(Status::PRP_OFFSET);
            }
            push(second, &mut left);
        }
        let mut list = second;
        while left != 0 {
            if list % 8 != 0 {
                return Err(Status::PRP_OFFSET);
            }
            // A list ends with its page. If it does not end the transfer, its last entry is
            // the next list.
            let room = (PAGE - list % PAGE) / 8;
            let wanted = left.div_ceil(PAGE);
            let chained = wanted > room;
            let mut bytes = vec![0; 8 * wanted.min(room) as usize];
            self.mem.read_bytes(list, &mut bytes).map_err(|_| Status::DATA_TRANSFER)?;
            let mut pages = bytes.chunks_exact(8).map(|b| b.try_into().map_or(0, u64::from_le_bytes));
            // Every entry is a page, the chain too, so a list that chains to itself still ends.
            if pages.clone().any(|page| page % PAGE != 0) {
                return Err(Status::PRP_OFFSET);
            }
            for page in pages.by_ref().take((wanted.min(room) - u64::from(chained)) as usize) {
                push(page, &mut left);
            }
            list = pages.next().unwrap_or(0);
        }
        if segments.iter().any(|s| !self.mem.contains(s.gpa, u64::from(s.len))) {
            return Err(Status::DATA_TRANSFER);
        }
        Ok(segments)
    }

    /// Answers a command with up to a page of `data`, cut or zero-filled to `len`.
    fn reply(&mut self, command: &Command, data: &[u8], len: usize) -> Result<Option<u32>, Status> {
        let mut data = data[..data.len().min(len)].to_vec();
        data.resize(len, 0);
        let mut rest = &data[..];
        for segment in self.segments(command.prps(), len as u64)? {
            let (now, later) = rest.split_at(segment.len as usize);
            self.mem.write_bytes(segment.gpa, now).map_err(|_| Status::DATA_TRANSFER)?;
            rest = later;
        }
        Ok(Some(0))
    }

    /// `Ok(None)` when the completion comes later.
    fn admin(&mut self, c: &Command) -> Result<Option<u32>, Status> {
        if c.dword(0) & 0xC300 != 0 {
            return Err(Status::INVALID_FIELD); // SGLs and fused commands
        }
        match c.opcode() {
            0x00 => self.delete_submission(c),
            0x01 => self.create_submission(c),
            0x02 => self.log_page(c),
            0x04 => self.delete_completion(c),
            0x05 => self.create_completion(c),
            0x06 => self.identify(c),
            // Commands run as soon as they are read, so there is never one left to abort.
            0x08 => Ok(Some(1)),
            0x09 => self.set_feature(c),
            0x0A => self.get_feature(c),
            0x0C => {
                if self.queues.event_requests.len() >= ASYNC_EVENTS {
                    return Err(Status::ASYNC_LIMIT);
                }
                self.queues.event_requests.push(c.id());
                Ok(None)
            }
            // Keep Alive. A guest on the PCI bus cannot lose the connection the timer guards.
            0x18 => Ok(Some(0)),
            _ => Err(Status::INVALID_OPCODE),
        }
    }

    /// The queue a Create command describes: its number, base and size.
    fn new_queue(&self, c: &Command, entry: u64) -> Result<(usize, u64, u32), Status> {
        let (id, entries) = (c.dword(10) as usize & 0xFFFF, (c.dword(10) >> 16) + 1);
        if !(1..VECTORS).contains(&id) {
            return Err(Status::QUEUE_ID);
        }
        if !(2..=QUEUE_ENTRIES).contains(&entries) {
            return Err(Status::QUEUE_SIZE);
        }
        if c.dword(11) & 1 == 0 {
            return Err(Status::INVALID_FIELD); // not contiguous
        }
        let base = c.prps().0;
        if base % PAGE != 0 {
            return Err(Status::PRP_OFFSET);
        }
        if !self.mem.contains(base, u64::from(entries) * entry) {
            return Err(Status::DATA_TRANSFER);
        }
        Ok((id, base, entries))
    }

    fn create_completion(&mut self, c: &Command) -> Result<Option<u32>, Status> {
        let (id, base, entries) = self.new_queue(c, 16)?;
        if self.queues.completion[id].is_some() {
            return Err(Status::QUEUE_ID);
        }
        if self.cc >> 20 & 15 != 4 {
            return Err(Status::QUEUE_SIZE); // entry size
        }
        let vector = (c.dword(11) >> 16) as u16;
        if usize::from(vector) >= VECTORS {
            return Err(Status::VECTOR);
        }
        let vector = (c.dword(11) & 2 != 0).then_some(vector);
        self.queues.completion[id] = Some(CompletionQueue { base, entries, phase: true, vector, ..CompletionQueue::default() });
        Ok(Some(0))
    }

    fn create_submission(&mut self, c: &Command) -> Result<Option<u32>, Status> {
        let (id, base, entries) = self.new_queue(c, 64)?;
        if self.queues.submission[id].is_some() {
            return Err(Status::QUEUE_ID);
        }
        if self.cc >> 16 & 15 != 6 {
            return Err(Status::QUEUE_SIZE);
        }
        let cq = (c.dword(11) >> 16) as u16;
        if !(1..VECTORS as u16).contains(&cq) {
            return Err(Status::QUEUE_ID);
        }
        if self.queues.completion[usize::from(cq)].is_none() {
            return Err(Status::CQ_INVALID);
        }
        self.queues.submission[id] = Some(SubmissionQueue { base, entries, cq, ..SubmissionQueue::default() });
        Ok(Some(0))
    }

    fn delete_submission(&mut self, c: &Command) -> Result<Option<u32>, Status> {
        let id = c.dword(10) as usize & 0xFFFF;
        let q = self.queues.submission.get_mut(id).filter(|_| id != 0).and_then(Option::as_mut).ok_or(Status::QUEUE_ID)?;
        if q.deletion.is_some() {
            return Err(Status::QUEUE_ID);
        }
        if q.active != 0 {
            // Its commands complete first.
            q.deletion = Some(c.id());
            return Ok(None);
        }
        self.queues.submission[id] = None;
        Ok(Some(0))
    }

    fn delete_completion(&mut self, c: &Command) -> Result<Option<u32>, Status> {
        let id = c.dword(10) as usize & 0xFFFF;
        if id == 0 || self.queues.completion.get(id).is_none_or(Option::is_none) {
            return Err(Status::QUEUE_ID);
        }
        if self.queues.submission.iter().flatten().any(|q| usize::from(q.cq) == id) {
            return Err(Status::QUEUE_DELETION);
        }
        self.queues.completion[id] = None;
        Ok(Some(0))
    }

    fn identify(&mut self, c: &Command) -> Result<Option<u32>, Status> {
        let mut data = [0; PAGE as usize];
        match (c.dword(10) as u8, c.nsid()) {
            (0x00 | 0x03, nsid) if nsid != NSID => return Err(Status::INVALID_NAMESPACE),
            (0x00, _) => {
                let blocks = self.disk_len / u64::from(self.config.lba_size);
                for at in [0, 8, 16] {
                    data[at..at + 8].copy_from_slice(&blocks.to_le_bytes());
                }
                data[24] = 1; // thinly provisioned: an overlay can run out of room
                data[48..56].copy_from_slice(&self.disk_len.to_le_bytes());
                data[130] = self.config.lba_size.trailing_zeros() as u8;
            }
            (0x01, _) => self.identify_controller(&mut data),
            (0x02, 0xFFFF_FFFE..) => return Err(Status::INVALID_NAMESPACE),
            (0x02, after) => if after < NSID {
                data[..4].copy_from_slice(&NSID.to_le_bytes());
            },
            (0x03, _) => {
                data[..2].copy_from_slice(&[3, 16]); // a UUID
                data[4..20].copy_from_slice(&self.config.uuid);
            }
            _ => return Err(Status::INVALID_FIELD),
        }
        self.reply(c, &data, data.len())
    }

    fn identify_controller(&self, data: &mut [u8]) {
        let mut put = |at: usize, bytes: &[u8]| data[at..at + bytes.len()].copy_from_slice(bytes);
        put(0, &IDENTITY.vendor.to_le_bytes());
        put(2, &IDENTITY.vendor.to_le_bytes());
        put(4, format!("{:<20}", self.config.serial).as_bytes());
        put(24, format!("{:<40}", "Makepad Virtual NVMe").as_bytes());
        put(64, b"1.0     ");
        put(77, &[MAX_TRANSFER_LOG2]);
        put(80, &0x0001_0400u32.to_le_bytes());
        put(111, &[1]); // an I/O controller
        put(259, &[ASYNC_EVENTS as u8 - 1, 0x03, 0x04]); // one read-only firmware slot, log offsets
        put(266, &343u16.to_le_bytes()); // warning and critical temperature
        put(268, &353u16.to_le_bytes());
        put(320, &1u16.to_le_bytes()); // keep alive, in 100 ms
        put(512, &[0x66, 0x44]); // queue entry sizes
        put(514, &(DEPTH as u16).to_le_bytes());
        put(516, &1u32.to_le_bytes()); // namespaces
        put(520, &0x000Cu16.to_le_bytes()); // dataset management, write zeroes
        put(525, &[0x07]); // a volatile write cache; flush takes all namespaces
        let u = self.config.uuid.map(|b| format!("{b:02x}")).concat();
        put(768, format!("nqn.2014-08.org.nvmexpress:uuid:{}-{}-{}-{}-{}", &u[..8], &u[8..12], &u[12..16], &u[16..20], &u[20..]).as_bytes());
        put(2048, &500u16.to_le_bytes()); // power state 0: 5 W
    }

    fn log_page(&mut self, c: &Command) -> Result<Option<u32>, Status> {
        let len = ((u64::from(c.dword(11) as u16) << 16 | u64::from(c.dword(10) >> 16)) + 1) * 4;
        let offset = c.qword(12);
        if len > MAX_TRANSFER || offset % 4 != 0 {
            return Err(Status::INVALID_FIELD);
        }
        let mut page = vec![0; 512];
        match c.dword(10) as u8 {
            0x01 => page.resize(64, 0), // no errors
            0x02 => {
                page[1..3].copy_from_slice(&298u16.to_le_bytes());
                page[3..5].copy_from_slice(&[100, 10]); // spare capacity and its threshold
            }
            0x03 => {
                page[0] = 1;
                page[8..16].copy_from_slice(b"1.0     ");
            }
            _ => return Err(Status::LOG_PAGE),
        }
        if offset > page.len() as u64 {
            return Err(Status::INVALID_FIELD);
        }
        self.reply(c, &page[offset as usize..], len as usize)
    }

    fn get_feature(&mut self, c: &Command) -> Result<Option<u32>, Status> {
        let id = c.dword(10) as u8;
        Ok(Some(match id {
            FEATURE_QUEUES => (IO_QUEUES as u32 - 1) * 0x1_0001,
            FEATURE_VECTOR => {
                let vector = c.dword(11) & 0xFFFF;
                if vector as usize >= VECTORS {
                    return Err(Status::INVALID_FIELD);
                }
                vector | ((self.queues.features.vectors >> vector) as u32 & 1) << 16
            }
            0x01 | FEATURE_POWER | 0x04 | 0x05 | FEATURE_WRITE_CACHE | 0x08 | 0x0A | 0x0B | 0x0F => self.queues.features.plain[usize::from(id)],
            _ => return Err(Status::INVALID_FIELD),
        }))
    }

    fn set_feature(&mut self, c: &Command) -> Result<Option<u32>, Status> {
        let (id, value) = (c.dword(10) as u8, c.dword(11));
        if c.dword(10) & 1 << 31 != 0 {
            return Err(Status::NOT_SAVEABLE);
        }
        match id {
            FEATURE_QUEUES => {
                if value & 0xFFFF == 0xFFFF || value >> 16 == 0xFFFF {
                    return Err(Status::INVALID_FIELD);
                }
                if self.queues.completion[1..].iter().any(Option::is_some) {
                    return Err(Status::SEQUENCE);
                }
                return Ok(Some((IO_QUEUES as u32 - 1) * 0x1_0001));
            }
            FEATURE_VECTOR => {
                let vector = value & 0xFFFF;
                if vector as usize >= VECTORS {
                    return Err(Status::INVALID_FIELD);
                }
                let vectors = &mut self.queues.features.vectors;
                *vectors = *vectors & !(1 << vector) | u64::from(value >> 16 & 1) << vector;
            }
            FEATURE_POWER if value & 0x1F != 0 => return Err(Status::INVALID_FIELD),
            FEATURE_WRITE_CACHE => self.queues.features.plain[usize::from(id)] = value & 1,
            0x01 | FEATURE_POWER | 0x04 | 0x05 | 0x08 | 0x0A | 0x0B | 0x0F => self.queues.features.plain[usize::from(id)] = value,
            _ => return Err(Status::INVALID_FIELD),
        }
        Ok(Some(0))
    }

    /// The bytes of `blocks` logical blocks from `start`.
    fn range(&self, start: u64, blocks: u64) -> Result<(u64, u64), Status> {
        let lba = u64::from(self.config.lba_size);
        let end = start.checked_add(blocks).filter(|&end| end <= self.disk_len / lba).ok_or(Status::LBA_RANGE)?;
        Ok((start * lba, (end - start) * lba))
    }

    fn io(&mut self, sq: u16, c: &Command) -> Result<Option<u32>, Status> {
        if c.dword(0) & 0xC300 != 0 {
            return Err(Status::INVALID_FIELD);
        }
        if c.nsid() != NSID && !(c.opcode() == 0 && c.nsid() == ALL_NAMESPACES) {
            return Err(Status::INVALID_NAMESPACE);
        }
        let durable = c.dword(12) & 1 << 30 != 0 || self.queues.features.plain[usize::from(FEATURE_WRITE_CACHE)] & 1 == 0;
        let blocks = u64::from(c.dword(12) & 0xFFFF) + 1;
        let mut job = match c.opcode() {
            0x00 => Job::new(Work::Flush, sq, c.id()),
            0x01 => Job::new(Work::Write { durable }, sq, c.id()),
            0x02 => Job::new(Work::Read, sq, c.id()),
            0x08 => Job::new(Work::WriteZeroes { durable }, sq, c.id()),
            0x09 => Job::new(Work::Discard(Vec::new()), sq, c.id()),
            _ => return Err(Status::INVALID_OPCODE),
        };
        match &mut job.work {
            Work::Read | Work::Write { .. } => {
                (job.offset, job.len) = self.range(c.qword(10), blocks)?;
                if job.len > MAX_TRANSFER {
                    return Err(Status::INVALID_FIELD);
                }
                job.segments = self.segments(c.prps(), job.len)?;
            }
            Work::WriteZeroes { .. } => (job.offset, job.len) = self.range(c.qword(10), blocks)?,
            Work::Discard(ranges) => {
                let mut list = vec![0; 16 * (c.dword(10) as usize % 256 + 1)];
                let mut rest = &mut list[..];
                for segment in self.segments(c.prps(), rest.len() as u64)? {
                    let (now, later) = rest.split_at_mut(segment.len as usize);
                    self.mem.read_bytes(segment.gpa, now).map_err(|_| Status::DATA_TRANSFER)?;
                    rest = later;
                }
                for range in list.chunks_exact(16) {
                    let blocks = range[4..8].try_into().map_or(0, u32::from_le_bytes);
                    ranges.push(self.range(range[8..].try_into().map_or(0, u64::from_le_bytes), blocks.into())?);
                }
                if c.dword(11) & 4 == 0 {
                    return Ok(Some(0)); // access hints, not a deallocation
                }
            }
            _ => {}
        }
        if !self.worker.submit(job) {
            return Err(Status::INTERNAL);
        }
        if let Some(q) = &mut self.queues.submission[usize::from(sq)] {
            q.active += 1;
        }
        Ok(None)
    }
}

impl SaveState for NvmeController {
    fn save(&self, out: &mut Vec<u8>) -> Result<(), SnapError> {
        // Ends in the disk's state, which also proves the worker idle.
        let disk = self.worker.ask(Work::Save, Vec::new())?;
        save_bytes(out, self.config.serial.as_bytes())?;
        self.config.uuid.save(out)?;
        self.config.lba_size.save(out)?;
        self.disk_len.save(out)?;
        self.pci.save(out)?;
        self.cc.save(out)?;
        self.status.save(out)?;
        self.shutdown.save(out)?;
        self.admin_sizes.save(out)?;
        self.admin_submission.save(out)?;
        self.admin_completion.save(out)?;
        self.queues.save(out)?;
        save_bytes(out, &disk)
    }

    fn load(&mut self, r: &mut StateReader<'_>) -> Result<(), SnapError> {
        let same = r.bytes(20)? == self.config.serial.as_bytes() && r.read::<[u8; 16]>()? == self.config.uuid
            && r.read::<u32>()? == self.config.lba_size && r.read::<u64>()? == self.disk_len;
        if !same {
            return Err(SnapError::Layout);
        }
        self.pci.load(r)?;
        self.cc.load(r)?;
        self.status.load(r)?;
        self.shutdown.load(r)?;
        self.admin_sizes.load(r)?;
        self.admin_submission.load(r)?;
        self.admin_completion.load(r)?;
        self.queues.load(r)?;
        let running = self.queues.submission[0].is_some() && self.queues.completion[0].is_some();
        if self.status & !(CSTS_READY | CSTS_FATAL) != 0 || (self.is_ready() && !running) {
            return Err(SnapError::Invalid);
        }
        let disk = r.bytes(usize::MAX)?.to_vec();
        self.worker.ask(Work::Load, disk).map(drop)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::cow_block::{CowDisk, RamDelta, BLOCK_4K};
    use crate::test_bus::{self, shared_disk, GuestBus, SharedDisk, Window};
    use crate::vgpt::tests::{check_table, host_disk, windows};
    use crate::vgpt::VirtualGpt;
    use crate::virtio_blk::VecBlockBackend;
    use crate::vsock_bridge::Notify;
    use std::sync::Mutex;
    use makepad_os_core::drv::{Clock, DmaAlloc, DmaMem, Mmio};
    use makepad_os_core::nvme::{build_prps, ns_geometry, reg, Controller};

    const DEVICE: u64 = 2;
    const DELTA: u64 = 2 << 20;

    pub fn config() -> NvmeConfig {
        NvmeConfig { serial: "SNAPSHOT-1".into(), uuid: *b"makepados-vmm-01", lba_size: 512 }
    }

    /// The Windows partitions of a shared host disk under a copy-on-write overlay.
    pub fn overlay(host: &SharedDisk, delta: impl BlockBackend + 'static) -> Box<dyn BlockBackend> {
        let view = VirtualGpt::new(host.clone(), 512, &windows()).unwrap();
        Box::new(CowDisk::new(view, delta, BLOCK_4K).unwrap())
    }

    fn attach(bus: &GuestBus, notify: &Arc<Notify>, disk: Box<dyn BlockBackend>) {
        let notify = notify.clone();
        let controller = NvmeController::new(config(), disk, Arc::new(move || notify.notify())).unwrap().unwrap();
        bus.pci.borrow_mut().nvme = Some(Box::new(controller));
    }

    fn connect(bus: &GuestBus) {
        bus.pci.borrow_mut().nvme.as_mut().unwrap().connect(&mut bus.mem.borrow_mut());
    }

    fn rig(host: &SharedDisk) -> GuestBus {
        let notify = Arc::<Notify>::default();
        let bus = GuestBus::new(notify.clone());
        attach(&bus, &notify, overlay(host, RamDelta::new(DELTA)));
        connect(&bus);
        bus.enable(DEVICE);
        bus
    }

    #[derive(Clone)]
    pub struct Ring {
        id: u16,
        entries: u32,
        sq: u64,
        cq: u64,
        tail: u32,
        head: u32,
        phase: bool,
    }

    /// A guest driver that sends whatever it is told to.
    pub struct Driver<'a> {
        bus: &'a GuestBus,
        rings: [Ring; 2],
        next_id: u16,
    }

    type Words = [u32; 16];

    fn words(opcode: u32, nsid: u32, prp: (u64, u64), dwords: &[u32]) -> Words {
        let mut w = [opcode, nsid, 0, 0, 0, 0, prp.0 as u32, (prp.0 >> 32) as u32, prp.1 as u32, (prp.1 >> 32) as u32, 0, 0, 0, 0, 0, 0];
        w[10..10 + dwords.len()].copy_from_slice(dwords);
        w
    }

    impl<'a> Driver<'a> {
        /// Enables the controller with an 8-entry admin queue and one I/O queue pair.
        pub fn start(bus: &'a GuestBus) -> Self {
            let ring = |id, entries: u32| Ring { id, entries, sq: bus.alloc(64 * entries as usize), cq: bus.alloc(16 * entries as usize), tail: 0, head: 0, phase: true };
            let mut this = Self { bus, rings: [ring(0, 8), ring(1, 16)], next_id: 1 };
            let regs = this.regs();
            regs.w32(reg::AQA, 7 | 7 << 16);
            regs.w64(reg::ASQ, this.rings[0].sq);
            regs.w64(reg::ACQ, this.rings[0].cq);
            regs.w32(reg::CC, 1 | 6 << 16 | 4 << 20);
            assert_eq!(regs.r32(reg::CSTS), 1);
            let (sq, cq) = (this.rings[1].sq, this.rings[1].cq);
            assert_eq!(this.run(0, words(0x05, 0, (cq, 0), &[1 | 15 << 16, 3 | 1 << 16])), Ok(0));
            assert_eq!(this.run(0, words(0x01, 0, (sq, 0), &[1 | 15 << 16, 1 | 1 << 16])), Ok(0));
            this
        }

        fn regs(&self) -> Window<'a> {
            self.bus.window(NVME_BAR)
        }

        /// The same driver in a restored guest.
        pub fn on<'b>(&self, bus: &'b GuestBus) -> Driver<'b> {
            Driver { bus, rings: self.rings.clone(), next_id: self.next_id }
        }

        fn submit(&mut self, ring: usize, mut command: Words) -> u16 {
            let id = self.next_id;
            self.next_id += 1;
            command[0] |= u32::from(id) << 16;
            let r = &mut self.rings[ring];
            let bytes: Vec<u8> = command.iter().flat_map(|w| w.to_le_bytes()).collect();
            self.bus.write(r.sq + 64 * u64::from(r.tail), &bytes);
            r.tail = (r.tail + 1) % r.entries;
            let (id_, tail) = (u32::from(r.id), r.tail);
            self.regs().w32(0x1000 + 8 * id_, tail);
            id
        }

        /// The next completion: command, status without the retry bit, result.
        fn completion(&mut self, ring: usize) -> Option<(u16, Status, u32)> {
            let r = &mut self.rings[ring];
            let entry = self.bus.read(r.cq + 16 * u64::from(r.head), 16);
            let word = |n: usize| u32::from_le_bytes(entry[4 * n..4 * n + 4].try_into().unwrap());
            if (word(3) >> 16 & 1 != 0) != r.phase {
                return None;
            }
            r.head = (r.head + 1) % r.entries;
            r.phase ^= r.head == 0;
            let (id, head) = (u32::from(r.id), r.head);
            self.regs().w32(0x1004 + 8 * id, head);
            Some((word(3) as u16, Status((word(3) >> 17) as u16 & 0x7FF), word(0)))
        }

        pub fn wait(&mut self, ring: usize) -> (u16, Status, u32) {
            let deadline = self.bus.now_ns() + 5_000_000_000;
            loop {
                if let Some(done) = self.completion(ring) {
                    return done;
                }
                assert!(self.bus.now_ns() < deadline, "no completion");
                self.bus.wait(1_000_000);
            }
        }

        fn run(&mut self, ring: usize, command: Words) -> Result<u32, Status> {
            let id = self.submit(ring, command);
            let (done, status, result) = self.wait(ring);
            assert_eq!(done, id);
            if status == Status::SUCCESS { Ok(result) } else { Err(status) }
        }

        /// Pointers to `len` bytes of fresh memory that starts `skip` bytes into a page and whose
        /// pages are not adjacent. Returns the pages too.
        fn buffer(&self, len: usize, skip: usize) -> ((u64, u64), Vec<(u64, usize)>) {
            let mut parts = Vec::new();
            let (mut left, mut at) = (len, skip);
            while left != 0 {
                let n = left.min(4096 - at);
                parts.push((self.bus.alloc(8192) + at as u64, n));
                (left, at) = (left - n, 0);
            }
            let list = self.bus.alloc(4096);
            let second = match parts.len() {
                1 => 0,
                2 => parts[1].0,
                _ => {
                    let pages: Vec<u8> = parts[1..].iter().flat_map(|p| p.0.to_le_bytes()).collect();
                    self.bus.write(list, &pages);
                    list
                }
            };
            ((parts[0].0, second), parts)
        }

        pub fn write(&mut self, offset: u64, data: &[u8], flags: u32) -> Result<u32, Status> {
            let (prp, parts) = self.buffer(data.len(), 512);
            let mut rest = data;
            for (at, n) in parts {
                let (now, later) = rest.split_at(n);
                self.bus.write(at, now);
                rest = later;
            }
            self.run(1, words(0x01, 1, prp, &[(offset / 512) as u32, 0, (data.len() / 512 - 1) as u32 | flags]))
        }

        /// Starts a read of one page and returns its command and where the data will be.
        pub fn start_read(&mut self, offset: u64) -> (u16, u64) {
            let (prp, parts) = self.buffer(4096, 0);
            (self.submit(1, words(0x02, 1, prp, &[(offset / 512) as u32, 0, 7])), parts[0].0)
        }

        pub fn read(&mut self, offset: u64, len: usize) -> Result<Vec<u8>, Status> {
            let (prp, parts) = self.buffer(len, 0);
            self.run(1, words(0x02, 1, prp, &[(offset / 512) as u32, 0, (len / 512 - 1) as u32]))?;
            Ok(parts.into_iter().flat_map(|(at, n)| self.bus.read(at, n)).collect())
        }
    }

    #[test]
    fn in_tree_driver_identifies_the_disk_and_reads_it() {
        let host = shared_disk(host_disk(512));
        let bus = rig(&host);
        assert_eq!(bus.config_read(DEVICE, 8) >> 8, CLASS_NVME >> 8);
        let mut dma = test_bus::Dma(&bus);
        let mut nvme = Controller::start(bus.window(NVME_BAR), &mut dma, &bus).unwrap();
        assert_eq!((nvme.version(), nvme.max_transfer_bytes()), (0x0001_0400, 1 << 20));
        assert!(nvme.identity().volatile_write_cache);
        let mut found = Vec::new();
        nvme.namespaces(&bus, |nsid, ns| found.push((nsid, ns_geometry(&ns).unwrap()))).unwrap();
        let [(nsid, geometry)] = &found[..] else { panic!("{} namespaces", found.len()) };
        assert_eq!(geometry.lba_shift, 9);
        // The first 20 KiB: the protective MBR and the table, through a PRP list.
        let buffer = dma.alloc(20480, false).unwrap();
        let pages: Vec<u64> = (0..5).map(|n| buffer.bus() + 4096 * n).collect();
        let (prp1, prp2) = build_prps(&pages, 0, nvme.prp_list()).unwrap();
        nvme.read(&bus, *nsid, 0, 40, prp1, prp2).unwrap();
        let mut head = [0; 1024];
        buffer.read(0, &mut head);
        assert_eq!((&head[510..512], &head[512..520]), (&[0x55, 0xAA][..], &b"EFI PART"[..]));
        nvme.shutdown(&bus);
        assert_eq!(bus.window(NVME_BAR).r32(reg::CSTS), 0);
    }

    #[test]
    fn io_goes_through_the_overlay_and_never_to_the_host() {
        let image = host_disk(512);
        let host = shared_disk(image.clone());
        let bus = rig(&host);
        let mut d = Driver::start(&bus);
        let len = bus.pci.borrow().nvme.as_ref().unwrap().disk_len;
        // Both copies of the partition table, as the guest reads them.
        const TABLE: usize = 34 * 512;
        let mut seen = d.read(0, TABLE).unwrap();
        seen.resize(len as usize - TABLE, 0);
        seen.extend(d.read(len - TABLE as u64, TABLE).unwrap());
        let table = check_table(&mut VecBlockBackend::new(seen), 512);
        let data = table[2].0.first_lba * 512;

        let pattern: Vec<u8> = (0..20 * 1024u32).map(|n| (n * 7 >> 3) as u8).collect();
        assert_eq!(d.write(data + 1536, &pattern, 1 << 30), Ok(0), "with force unit access");
        let back = d.read(data, 24 * 1024).unwrap();
        assert!(back[..1536].iter().all(|&b| b == 5) && back[1536..1536 + pattern.len()] == pattern);
        assert!(back[1536 + pattern.len()..].iter().all(|&b| b == 5));
        assert_eq!(d.write(table[0].0.first_lba * 512, &[1; 512], 0), Ok(0), "the overlay takes writes to the boot partition");
        assert_eq!(d.run(1, words(0x00, ALL_NAMESPACES, (0, 0), &[])), Ok(0));

        // Write Zeroes over half the pattern, deallocate the rest.
        let lba = (data / 512) as u32;
        assert_eq!(d.run(1, words(0x08, 1, (0, 0), &[lba, 0, 15])), Ok(0));
        assert!(d.read(data, 8192).unwrap().iter().all(|&b| b == 0));
        let list = bus.alloc(4096);
        bus.write(list, &[[0; 4], 16u32.to_le_bytes(), (lba + 16).to_le_bytes(), [0; 4]].concat());
        assert_eq!(d.run(1, words(0x09, 1, (list, 0), &[0, 4])), Ok(0));
        assert_eq!(d.read(data + 16384, 512).unwrap(), pattern[16384 - 1536..][..512], "outside the range");

        // Errors end one command, not the controller.
        let end = (len / 512) as u32;
        assert_eq!(d.run(1, words(0x02, 1, (list, 0), &[end, 0, 0])), Err(Status::LBA_RANGE));
        assert_eq!(d.run(1, words(0x02, 1, (list, 0), &[!0, !0, 0])), Err(Status::LBA_RANGE));
        assert_eq!(d.run(1, words(0x02, 2, (list, 0), &[0, 0, 0])), Err(Status::INVALID_NAMESPACE));
        assert_eq!(d.run(1, words(0x02, 1, (list + 1, 0), &[0, 0, 0])), Err(Status::PRP_OFFSET));
        assert_eq!(d.run(1, words(0x02, 1, (1 << 40, 0), &[0, 0, 0])), Err(Status::DATA_TRANSFER));
        assert_eq!(d.run(1, words(0x02, 1, (list, 0), &[0, 0, 0xFFF])), Err(Status::INVALID_FIELD), "over MDTS");
        assert_eq!(d.run(1, words(0x7F, 1, (0, 0), &[])), Err(Status::INVALID_OPCODE));

        // A full overlay says so, keeps what it has and takes writes again after a discard.
        let full = (0..=DELTA).step_by(256 << 10).find_map(|at| d.write(data + (1 << 20) + at, &[7; 256 << 10], 0).err());
        assert_eq!(full, Some(Status::CAPACITY));
        assert_eq!(d.read(data + (1 << 20), 4096).unwrap(), [7; 4096]);
        bus.write(list, &[[0; 4], 2048u32.to_le_bytes(), (lba + 2048).to_le_bytes(), [0; 4]].concat());
        assert_eq!(d.run(1, words(0x09, 1, (list, 0), &[0, 4])), Ok(0));
        assert_eq!(d.write(data, &[8; 4096], 0), Ok(0));
        assert!(host.lock().unwrap().bytes == image, "the host's disk is as it was");
    }

    #[test]
    fn admin_commands_queues_and_interrupts() {
        let bus = rig(&shared_disk(host_disk(512)));
        let mut d = Driver::start(&bus);
        bus.enable_msix(DEVICE, u64::from(NVME_BAR) + MSIX_TABLE, 2);
        bus.interrupts();
        let page = bus.alloc(4096);
        assert_eq!(d.run(0, words(0x06, 0, (page, 0), &[1])), Ok(0));
        assert_eq!(bus.interrupts(), [0x40]);
        let id = bus.read(page, 4096);
        assert_eq!((&id[4..24], id[77], &id[512..514]), (&b"SNAPSHOT-1          "[..], 8, &[0x66, 0x44][..]));
        assert!(id[768..].starts_with(b"nqn.2014-08.org.nvmexpress:uuid:6d616b65-7061-646f-732d-766d6d2d3031\0"));
        assert_eq!(d.run(0, words(0x06, 0, (page, 0), &[2])), Ok(0));
        assert_eq!(bus.read(page, 8), [1, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(d.run(0, words(0x06, 9, (page, 0), &[0])), Err(Status::INVALID_NAMESPACE));
        assert_eq!(d.run(0, words(0x06, 0, (page, 0), &[0x77])), Err(Status::INVALID_FIELD));

        assert_eq!(d.run(0, words(0x18, 0, (0, 0), &[])), Ok(0), "keep alive");
        assert_eq!(d.run(0, words(0x08, 0, (0, 0), &[1 | 99 << 16])), Ok(1), "nothing to abort");
        assert_eq!(d.run(0, words(0x0A, 0, (0, 0), &[7])), Ok(31 | 31 << 16));
        assert_eq!(d.run(0, words(0x09, 0, (0, 0), &[7, 3 | 3 << 16])), Err(Status::SEQUENCE), "queues exist");
        assert_eq!(d.run(0, words(0x09, 0, (0, 0), &[4, 0x0155])), Ok(0));
        assert_eq!(d.run(0, words(0x0A, 0, (0, 0), &[4])), Ok(0x0155));
        assert_eq!(d.run(0, words(0x02, 0, (page, 0), &[2 | 127 << 16])), Ok(0));
        assert_eq!(bus.read(page, 5), [0, 42, 1, 100, 10], "health: 298 K, all spare");
        assert_eq!(d.run(0, words(0x02, 0, (page, 0), &[0x55 | 127 << 16])), Err(Status::LOG_PAGE));

        // Queues: bad requests, the order of deletion, and a queue that is made again.
        let (sq, cq) = (d.rings[1].sq, d.rings[1].cq);
        for (words, status) in [
            (words(0x05, 0, (cq, 0), &[1 | 15 << 16, 3]), Status::QUEUE_ID),
            (words(0x05, 0, (cq, 0), &[40 | 15 << 16, 3]), Status::QUEUE_ID),
            (words(0x05, 0, (cq, 0), &[2, 3]), Status::QUEUE_SIZE),
            (words(0x05, 0, (cq, 0), &[2 | 15 << 16, 3 | 40 << 16]), Status::VECTOR),
            (words(0x01, 0, (sq, 0), &[2 | 15 << 16, 1 | 2 << 16]), Status::CQ_INVALID),
            (words(0x04, 0, (0, 0), &[1]), Status::QUEUE_DELETION),
            (words(0x00, 0, (0, 0), &[0]), Status::QUEUE_ID),
        ] {
            assert_eq!(d.run(0, words), Err(status));
        }
        d.read(0, 512).unwrap();
        assert!(bus.interrupts().contains(&0x41), "the I/O queue has a vector of its own");
        assert_eq!(d.run(0, words(0x00, 0, (0, 0), &[1])), Ok(0));
        assert_eq!(d.run(0, words(0x04, 0, (0, 0), &[1])), Ok(0));

        // A doorbell of a queue that is gone answers the waiting event request.
        let event = d.submit(0, words(0x0C, 0, (0, 0), &[]));
        assert_eq!(d.completion(0), None);
        d.regs().w32(0x1000 + 8, 1);
        assert_eq!(d.wait(0), (event, Status::SUCCESS, 0x1_0000));

        // Function level reset: everything is as at power-on.
        bus.config_write(DEVICE, 0x68, 2, 0x8000);
        assert_eq!(bus.config_read(DEVICE, 4) & 6, 0);
        bus.enable(DEVICE);
        assert_eq!((d.regs().r32(reg::CC), d.regs().r32(reg::CSTS), d.regs().r64(reg::ASQ)), (0, 0, 0));
        // Queues outside RAM are fatal, and a reset cures that.
        d.regs().w32(reg::AQA, 7 | 7 << 16);
        d.regs().w64(reg::ASQ, 1 << 40);
        d.regs().w32(reg::CC, 1);
        assert_eq!(d.regs().r32(reg::CSTS), 2);
        d.regs().w32(reg::CC, 0);
        assert_eq!(d.regs().r32(reg::CSTS), 0);
        Driver::start(&bus).read(0, 512).unwrap();
    }

    #[test]
    fn snapshot_keeps_queues_interrupts_and_the_overlay() {
        let image = host_disk(512);
        let host = shared_disk(image);
        let notify = Arc::<Notify>::default();
        let bus = GuestBus::new(notify.clone());
        // The delta's blocks are cloned beside RAM, as the kernel's template does.
        let delta = Arc::new(Mutex::new(RamDelta::new(DELTA)));
        attach(&bus, &notify, overlay(&host, delta.clone()));
        connect(&bus);
        bus.enable(DEVICE);
        let mut d = Driver::start(&bus);
        bus.enable_msix(DEVICE, u64::from(NVME_BAR) + MSIX_TABLE, 2);
        let data = 8 << 20;
        d.write(data, &[0xA1; 8192], 0).unwrap();
        let event = d.submit(0, words(0x0C, 0, (0, 0), &[]));
        // One command is on its way and its interrupt not yet taken.
        bus.interrupts();
        let read = d.start_read(data);
        let mut pci = bus.pci.borrow_mut();
        pci.settle();
        let mut saved = Vec::new();
        pci.save(&mut saved).unwrap();
        drop(pci);
        let fork = bus.fork();
        let frozen = delta.lock().unwrap().clone();
        let guest = d.on(&fork);

        // The original goes on and changes everything it can.
        assert_eq!(d.wait(1).0, read.0);
        d.write(data, &[0xEE; 8192], 0).unwrap();
        bus.window(NVME_BAR).w32(reg::CC, 0);

        attach(&fork, &notify, overlay(&host, frozen));
        fork.pci.borrow_mut().load(&mut StateReader::new(&saved)).unwrap();
        let mut again = Vec::new();
        fork.pci.borrow_mut().save(&mut again).unwrap();
        assert!(saved == again, "bit-exact");
        connect(&fork);
        let mut d = guest;
        assert_eq!(fork.interrupts(), [0x41]);
        assert_eq!(d.wait(1).0, read.0);
        assert_eq!(fork.read(read.1, 4096), [0xA1; 4096]);
        assert_eq!(d.read(data, 8192).unwrap(), [0xA1; 8192]);
        d.write(data + 4096, &[0xB2; 4096], 0).unwrap();
        assert_eq!(d.read(data, 8192).unwrap()[4096..], [0xB2; 4096]);
        d.regs().w32(0x1000 + 8 * 9, 1);
        assert_eq!(d.wait(0), (event, Status::SUCCESS, 0x1_0000), "the request for an event survives");

        // Another disk, or damaged state.
        for (config, disk) in [
            (NvmeConfig { serial: "OTHER".into(), ..config() }, overlay(&host, RamDelta::new(DELTA))),
            (config(), Box::new(host.clone()) as Box<dyn BlockBackend>),
        ] {
            let mut other = NvmeController::new(config, disk, Arc::new(|| {})).unwrap().unwrap();
            let mut r = StateReader::new(&saved[6..]); // after the host bridge's registers
            assert_eq!(other.load(&mut r), Err(SnapError::Layout));
        }
        assert!(NvmeController::new(NvmeConfig { lba_size: 520, ..config() }, Box::new(host), Arc::new(|| {})).is_none());
    }
}
