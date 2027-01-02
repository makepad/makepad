//! NVMe: independent Store and Home block devices on one verified namespace.
//! The controller logic is `makepad_os_core::nvme`; this file finds the controllers
//! on the PCIe bus, gives them their registers, DMA memory and interrupt, and decides whether
//! the machine has a partition the store may live on.
//!
//! Every controller is examined at boot. A unique Store selects the disk and
//! its optional Home partition. Commands take just the selected window, never
//! the union of the two, and cannot choose a different namespace.
//!
//! The selected controller has an I/O queue per CPU, as far as it grants them and has interrupt
//! messages for them; with fewer queues CPUs share them (`nvme::queue_of_cpu`). A transfer uses
//! the queue of the CPU it starts on. Every queue (`CpuQueue`) has its own lock, slots,
//! pages and interrupt, so transfers on two queues share no lock.
//!
//! Up to 64 commands are in flight on a queue at once, from any number of threads, each under a
//! slot (`nvme::Tags`). A page-aligned caller buffer in the direct map (every kernel heap block
//! of 4 to 64 KiB) is transferred to and from directly: its frames are the caller's until the
//! call returns, which is after every command was answered or the controller stopped. Any other
//! buffer may be paged on demand and goes through pinned pages of the slot. A transfer is split
//! into commands of up to 256 KiB that run side by side, and a slot goes out again as soon as
//! its bytes are copied, so the device is not left idle during the copies.
//!
//! A queue's lock is held to submit and to take completions, never while a thread sleeps or
//! copies. One of the threads waiting on a queue sleeps on its interrupt, the others on their own
//! slot's word, and each looks again every 10 ms in case an interrupt was lost. A command
//! without an answer for 30 s fails with `Io`, as does every other one in flight on any queue,
//! and the controller is reset: `NVME` is held for that, and every queue is taken out of its
//! lock first, so nothing is submitted meanwhile. Transfers that come then wait for the reset.
//! A successful reset allows later commands. A write with an unknown outcome is never replayed.
//!
//! Cost: nothing runs per frame. At most one data copy per command, one wake per command and
//! at most one interrupt. A queue has 20 KiB of entries and 32 to 64 slots of two pages. A slot's
//! pages grow to the largest command they copied: 256 KiB, or 16 MiB a queue if 64 large ones
//! were ever in flight there together. Boot adds one controller reset (bounded by
//! `CAP.TO`) and about 60 KiB of reads per namespace.

use super::mmio::{BarMmio, KClock, KDma, KDmaBuf};
use super::pci;
use crate::arch::x86_64::percpu;
use crate::arch::x86_64::time::SpinClock;
use crate::mm::{self, PAGE_SIZE};
use crate::sched::futex::{futex_wait, futex_wake};
use crate::sched::mutex::KMutex;
use alloc::boxed::Box;
use alloc::vec::Vec;
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, AtomicUsize, Ordering};
#[cfg(feature = "selftest")]
use makepad_os_core::abi::BootInfo;
use makepad_os_core::abi::VA_HHDM_BASE;
use makepad_os_core::drv::{Clock, DmaAlloc, DmaMem, Mmio};
use makepad_os_core::gpt::{self, GptRefusal, WriteWindow};
use makepad_os_core::hal::HalError;
use makepad_os_core::lockdep::rank;
use makepad_os_core::nvme::{self, build_prps, slots_of, Controller, IdentifyNamespace, IoQueue, Lanes, NsReader, Reaper, Tags};
use makepad_os_core::store::{BlockDevice, STORE_BLOCK_SIZE};

/// PCI class 01:08:02: mass storage, non-volatile memory, NVM Express.
const CLASS_STORAGE: u8 = 0x01;
const SUBCLASS_NVM: u8 = 0x08;
const PROG_IF_NVME: u8 = 0x02;
/// The registers up to `CAP`'s end must be there before `CAP` says how many more are.
const BAR_MIN_LEN: u64 = 0x1000;
/// The largest transfer of one command. More of them in flight, not larger ones, fill the
/// device's queue.
const COMMAND_BYTES: usize = 256 << 10;
/// Commands one transfer has in flight at most: a quarter of the slots, so that a long one
/// leaves room for others.
const BURST: usize = nvme::QUEUE_DEPTH / 4;
/// What a transfer moves before it gives its slots to others that wait for one.
const ROUND_BYTES: usize = 4 * BURST * COMMAND_BYTES;

/// The slots all queues together aim for. One has never fewer than two bursts and never more
/// than it takes.
const SLOTS: usize = 4 * nvme::QUEUE_DEPTH;

struct Ctrl {
    ctrl: Controller<BarMmio, KDma>,
    /// BAR0's kernel address, for the fatal path, which brings the controller up on its own.
    bar: u64,
    /// For single commands, at boot and in a reset: the first message's interrupt count.
    clock: KClock,
    /// The same count (`pci::irq_seq_word`), for the first queue.
    irq: &'static AtomicU32,
    function: u32,
    /// One page for namespace discovery, never shared with another controller.
    bounce: KDmaBuf,
    /// A restart failed: no command is tried again.
    dead: bool,
}

/// Verified partitions stay with their controller. The namespace is
/// the window's own (`WriteWindow::nsid`): a Write or Flush cannot be given another.
struct StorePart {
    ctrl: usize,
    windows: gpt::DiskWindows,
    /// The controller has a volatile write cache: `flush` issues a Flush.
    flush: bool,
}

/// The pages one slot's commands transfer to and from.
struct SlotMem {
    data: KDmaBuf,
    list: KDmaBuf,
}

impl SlotMem {
    fn new() -> Result<Self, HalError> {
        let data = KDma.alloc(PAGE_SIZE as usize, false)?;
        match KDma.alloc(PAGE_SIZE as usize, false) {
            Ok(list) => Ok(Self { data, list }),
            Err(e) => {
                KDma.free(data);
                Err(e)
            }
        }
    }

    /// Makes room for `want` bytes, or for as many as there is contiguous memory for: that
    /// only splits a transfer into more commands.
    fn grow(&mut self, want: usize) {
        let mut size = want.next_power_of_two();
        while size > self.data.len() {
            if let Ok(buf) = KDma.alloc(size, false) {
                KDma.free(core::mem::replace(&mut self.data, buf));
                return;
            }
            size /= 2;
        }
    }

    /// PRP1 and PRP2 for the first `len` bytes.
    fn prps(&self, len: usize) -> Result<(u64, u64), HalError> {
        contiguous_prps(self.data.bus(), len, &self.list)
    }
}

/// PRP1 and PRP2 for `len` bytes, `COMMAND_BYTES` at most, of contiguous memory from the page
/// at `bus` on. More than two pages go into `list`.
fn contiguous_prps(bus: u64, len: usize, list: &impl DmaMem) -> Result<(u64, u64), HalError> {
    let pages: [u64; COMMAND_BYTES / PAGE_SIZE as usize] = core::array::from_fn(|i| bus + i as u64 * PAGE_SIZE);
    build_prps(pages.get(..len.div_ceil(PAGE_SIZE as usize)).ok_or(HalError::InvalidArg)?, 0, list)
}

/// The bus address of a buffer the controller may transfer to and from as it is: whole pages of
/// the direct map, where frames are contiguous and stay mapped. `None` for any other address: a
/// demand-paged block may have pages without a frame.
fn direct_bus(at: *const u8, len: usize) -> Option<u64> {
    let bus = (at as u64).checked_sub(VA_HHDM_BASE)?;
    let end = bus.checked_add(len as u64)?;
    (bus % PAGE_SIZE == 0 && end <= mm::hhdm_limit()).then_some(bus)
}

/// What the lock of a `CpuQueue` guards.
struct QueueState {
    /// `None` while the controller is reset, and for good if it did not come back with it.
    pair: Option<IoQueue<BarMmio, KDmaBuf>>,
    /// The slots' pages. `None`: the slot's owner holds them.
    slots: Vec<Option<SlotMem>>,
}

/// One I/O queue of the selected controller and all its commands need.
#[repr(align(64))]
struct CpuQueue {
    /// The slots and the answers to their commands.
    tags: Tags,
    /// The queue's interrupt count.
    irq: &'static AtomicU32,
    /// Taken inside `NVME`, or alone. No thread holds two of them.
    state: KMutex<QueueState, { rank::KMUTEX_BLK_DEV - 1 }>,
    /// What `Selected::collect` found in flight.
    lost: AtomicU64,
    /// Commands submitted here.
    #[cfg(feature = "selftest")]
    sent: AtomicU64,
}

/// The selected controller's partitions and queues. Set once by `init` and never freed.
struct Selected {
    part: StorePart,
    queues: Vec<CpuQueue>,
    /// Those the controller runs: the first ones. A reset may lower it.
    running: AtomicUsize,
    /// The largest transfer of one command here.
    step: usize,
}

/// The controllers. Held at boot and to reset one, not for a transfer.
static NVME: KMutex<Option<Vec<Ctrl>>, { rank::KMUTEX_BLK_DEV }> = KMutex::new(None);
static SELECTED: AtomicPtr<Selected> = AtomicPtr::new(core::ptr::null_mut());
/// The window's size in 4 KiB blocks, 0 without one: read without the mutex.
static PART_BLOCKS: AtomicU64 = AtomicU64::new(0);
/// The address of every started controller's registers, for `quiesce`, which must not take
/// the mutex. One slot per NVMe function found; 0 is a controller that is not running.
static BARS: AtomicPtr<AtomicU64> = AtomicPtr::new(core::ptr::null_mut());
static BAR_COUNT: AtomicUsize = AtomicUsize::new(0);

/// The MakepadOS partition of the SSD in 4 KiB blocks. One exists only with a write window.
#[derive(Clone, Copy)]
pub enum PartitionBlk {
    Store,
    Home,
}

impl PartitionBlk {
    fn window(self, part: &StorePart) -> Result<&WriteWindow, HalError> {
        match self {
            Self::Store => Ok(&part.windows.store),
            Self::Home => part.windows.home.as_ref().ok_or(HalError::NotFound),
        }
    }
}

/// `NotFound` on a machine without a partition the store may live on.
fn selected() -> Result<&'static Selected, HalError> {
    // SAFETY: null, or what `init` leaked after it was complete.
    unsafe { SELECTED.load(Ordering::Acquire).as_ref() }.ok_or(HalError::NotFound)
}

impl Selected {
    /// The queue of the CPU the caller runs on. It may move to another one: any queue will do.
    fn queue(&'static self) -> &'static CpuQueue {
        &self.queues[nvme::queue_of_cpu(crate::sched::current_core(), self.running.load(Ordering::Acquire))]
    }

    fn waiting(&'static self, queue: &'static CpuQueue) -> Waiting {
        Waiting { disk: self, queue, clock: KClock::new(queue.irq) }
    }

    /// Takes the queues out of their locks, back to the controller: from then on nothing is
    /// submitted.
    fn collect(&self, c: &mut Ctrl) {
        for cpu_queue in &self.queues {
            if let Some(queue) = cpu_queue.state.lock().pair.take() {
                cpu_queue.lost.store(queue.in_flight(), Ordering::Relaxed);
                c.ctrl.put_queue(queue);
            }
        }
    }

    /// Puts the queues the controller runs behind their locks.
    fn hand_out(&self, c: &mut Ctrl) {
        let mut running = 0;
        for (index, cpu_queue) in (0u16..).zip(&self.queues) {
            let Some(queue) = c.ctrl.take_queue(index) else { break };
            cpu_queue.state.lock().pair = Some(queue);
            running += 1;
        }
        // With none, every transfer finds the first queue missing and fails.
        self.running.store(running.max(1), Ordering::Release);
    }

    /// Resets a controller that failed. The commands in flight on all queues are answered as
    /// failed and none is sent again: whether a write reached the disk is not known. Caller
    /// buffers go back to their owners then, so a controller that neither stops nor lets go of
    /// the bus is fatal.
    fn recover(&'static self, c: &mut Ctrl) {
        kprintln!("[nvme] a command failed and stops the controller, restarting");
        self.collect(c);
        let stopped = c.ctrl.stop(&c.clock);
        if !stopped || c.ctrl.restart(&c.clock).is_err() {
            kprintln!("[nvme] restart failed, controller disabled and DMA pages quarantined");
            c.dead = true;
            let masters_bus = pci::stop_device(c.function).is_err();
            // A controller that is gone from the bus reads as all ones and writes nothing.
            assert!(stopped || !masters_bus || c.ctrl.version() == u32::MAX, "nvme: a failed controller keeps writing to memory");
        } else {
            self.hand_out(c);
        }
        for cpu_queue in &self.queues {
            let on = self.waiting(cpu_queue);
            for slot in slots_of(cpu_queue.lost.swap(0, Ordering::Relaxed)) {
                cpu_queue.tags.answer(slot, false, &on);
            }
        }
    }

    /// Does the reset `cpu_queue` asks for, or waits for the one under way. `Io` if the
    /// controller does not run it afterwards. The caller holds no queue's lock.
    fn settle(&'static self, cpu_queue: &CpuQueue) -> Result<(), HalError> {
        let mut guard = NVME.lock();
        let c = guard.as_mut().and_then(|ctrls| ctrls.get_mut(self.part.ctrl)).ok_or(HalError::NotFound)?;
        let failed = cpu_queue.state.lock().pair.as_ref().is_some_and(|queue| !queue.is_live());
        if failed {
            self.recover(c);
        }
        if cpu_queue.state.lock().pair.is_some() { Ok(()) } else { Err(HalError::Io) }
    }
}

/// One thread's waits for its queue.
struct Waiting {
    disk: &'static Selected,
    queue: &'static CpuQueue,
    clock: KClock,
}

impl Waiting {
    /// Runs `with` on the queue and its slots' pages, after a reset if one is due.
    fn with_queue<R>(&self, with: impl FnOnce(&mut IoQueue<BarMmio, KDmaBuf>, &mut [Option<SlotMem>]) -> R) -> Result<R, HalError> {
        loop {
            {
                let mut state = self.queue.state.lock();
                let QueueState { pair, slots } = &mut *state;
                if let Some(queue) = pair.as_mut().filter(|queue| queue.is_live()) {
                    return Ok(with(queue, slots));
                }
            }
            self.disk.settle(self.queue)?;
        }
    }

    /// Submits a command under `slot`, whose answer the caller waits for unless this fails.
    fn submit(&self, slot: usize, send: impl FnOnce(&mut IoQueue<BarMmio, KDmaBuf>) -> Result<(), HalError>) -> Result<(), HalError> {
        self.queue.tags.expect(slot);
        let submitted = self.with_queue(|queue, _| send(queue)).and_then(|sent| sent);
        if submitted.is_err() {
            self.queue.tags.answer(slot, false, self);
        }
        #[cfg(feature = "selftest")]
        self.queue.sent.fetch_add(1, Ordering::Relaxed);
        submitted
    }
}

impl Reaper for Waiting {
    fn park(&self, word: &AtomicU32, seen: u32) {
        futex_wait(word, seen, Some(nvme::POLL_NS));
    }
    fn wake(&self, word: &AtomicU32, threads: u32) {
        futex_wake(word, threads);
    }
    fn reap(&self) {
        // While the queue is missing none of its commands is in flight, or `recover` answers them.
        let failed = self.queue.state.lock().pair.as_mut()
            .is_some_and(|queue| queue.reap(&self.clock, |slot, answer| self.queue.tags.answer(slot, answer.is_ok(), self)).is_err());
        if failed {
            let _ = self.disk.settle(self.queue); // an error is every command's own answer
        }
    }
    fn idle(&self) {
        self.clock.wait(nvme::POLL_NS);
    }
}

enum Transfer<'a> {
    Read(&'a mut [u8]),
    Write(&'a [u8]),
}

impl Transfer<'_> {
    fn direct_bus(&mut self) -> Option<u64> {
        match self {
            Transfer::Read(dst) => direct_bus(dst.as_mut_ptr(), dst.len()),
            Transfer::Write(src) => direct_bus(src.as_ptr(), src.len()),
        }
    }
}

/// One round of a transfer: the caller's bytes from `from` to `to`, in commands of `step` bytes,
/// each from the caller's pages, or from those of the slot whose lane it is.
struct Round<'a, 'b> {
    partition: PartitionBlk,
    start_block: u64,
    data: &'a mut Transfer<'b>,
    /// The bus address of `data`, if commands transfer to and from it.
    direct: Option<u64>,
    from: usize,
    to: usize,
    step: usize,
    lanes: [Option<(usize, SlotMem)>; BURST],
    on: &'a Waiting,
}

impl Round<'_, '_> {
    fn lane(&self, lane: usize) -> Result<&(usize, SlotMem), HalError> {
        self.lanes.get(lane).and_then(Option::as_ref).ok_or(HalError::Io)
    }

    fn bytes(&self, index: usize) -> core::ops::Range<usize> {
        let at = self.from + index * self.step;
        at..self.to.min(at + self.step)
    }
}

impl Lanes for Round<'_, '_> {
    fn send(&mut self, lane: usize, index: usize) -> Result<(), HalError> {
        let bytes = self.bytes(index);
        let (slot, mem) = self.lane(lane)?;
        let (prp1, prp2) = match (self.direct, &*self.data) {
            (Some(bus), _) => contiguous_prps(bus + bytes.start as u64, bytes.len(), &mem.list)?,
            (None, Transfer::Read(_)) => mem.prps(bytes.len())?,
            (None, Transfer::Write(src)) => {
                mem.data.write(0, &src[bytes.clone()]);
                mem.prps(bytes.len())?
            }
        };
        #[cfg(feature = "selftest")]
        COMMANDS[usize::from(self.direct.is_some())].fetch_add(1, Ordering::Relaxed);
        let window = self.partition.window(&self.on.disk.part)?;
        let slba = window.lba_of_block(self.start_block + (bytes.start / STORE_BLOCK_SIZE) as u64);
        let nlb = (bytes.len() >> window.lba_shift()) as u32;
        self.on.submit(*slot, |queue| {
            if let Transfer::Write(_) = self.data {
                return queue.submit_write(&self.on.clock, *slot, window, slba, nlb, prp1, prp2);
            }
            if !window.contains(slba, nlb) { return Err(HalError::InvalidArg); }
            queue.submit_read(&self.on.clock, *slot, window.nsid(), slba, nlb, prp1, prp2)
        })
    }

    fn finish(&mut self, lane: usize, index: usize, keep: bool) -> Result<(), HalError> {
        let bytes = self.bytes(index);
        let (slot, mem) = self.lanes.get(lane).and_then(Option::as_ref).ok_or(HalError::Io)?;
        if self.on.queue.tags.wait(1 << slot, self.on) != 0 {
            return Err(HalError::Io);
        }
        if let (true, None, Transfer::Read(dst)) = (keep, self.direct, &mut *self.data) {
            mem.data.read(0, &mut dst[bytes]);
        }
        Ok(())
    }
}

/// Caller buffers are used synchronously, without a lock: no command refers to one after the
/// return. After an error any part of a write may be on the disk.
fn transfer(partition: PartitionBlk, start_block: u64, mut data: Transfer<'_>) -> Result<(), HalError> {
    let len = match &data { Transfer::Read(dst) => dst.len(), Transfer::Write(src) => src.len() };
    if len % STORE_BLOCK_SIZE != 0 {
        return Err(HalError::InvalidArg);
    }
    let disk = selected()?;
    partition.window(&disk.part)?.block_range(start_block, len)?;
    let on = disk.waiting(disk.queue());
    let mut from = 0;
    while from < len {
        let to = len.min(from + ROUND_BYTES);
        let slots = on.queue.tags.claim((to - from).div_ceil(disk.step).min(BURST), &on);
        let result = round(partition, start_block, &mut data, from, to, slots, &on);
        on.queue.tags.release(slots, &on);
        result?;
        from = to;
    }
    Ok(())
}

/// Moves the bytes `from..to` through the claimed `slots`.
fn round(partition: PartitionBlk, start_block: u64, data: &mut Transfer<'_>, from: usize, to: usize, slots: u64, on: &Waiting) -> Result<(), HalError> {
    let mut lanes = [const { None }; BURST];
    on.with_queue(|_, memory| {
        // A slot without pages is left out: the lanes in use have no gaps.
        for (lane, owned) in lanes.iter_mut().zip(slots_of(slots).filter_map(|slot| Some((slot, memory[slot].take()?)))) {
            *lane = Some(owned);
        }
    })?;
    let direct = data.direct_bus();
    let want = on.disk.step.min(to - from);
    let step = if direct.is_some() { want } else {
        // Every command of a round has the same size: what the smallest slot has room for.
        lanes.iter_mut().flatten().fold(want, |step, (_, mem)| {
            mem.grow(want);
            step.min(mem.data.len())
        })
    };
    let count = lanes.iter().flatten().count();
    let mut round = Round { partition, start_block, data, direct, from, to, step, lanes, on };
    let result = nvme::pipeline(&mut round, (to - from).div_ceil(step), count);
    let mut state = on.queue.state.lock();
    for (slot, mem) in round.lanes.into_iter().flatten() {
        state.slots[slot] = Some(mem);
    }
    result
}

impl BlockDevice for PartitionBlk {
    fn block_count(&self) -> u64 {
        match self {
            Self::Store => PART_BLOCKS.load(Ordering::Acquire),
            Self::Home => selected().ok().and_then(|disk| disk.part.windows.home.as_ref()).map_or(0, WriteWindow::blocks_4k),
        }
    }
    fn read_blocks(&mut self, start_block: u64, buf: &mut [u8]) -> Result<(), HalError> {
        transfer(*self, start_block, Transfer::Read(buf))
    }
    fn write_blocks(&mut self, start_block: u64, buf: &[u8]) -> Result<(), HalError> {
        transfer(*self, start_block, Transfer::Write(buf))
    }
    /// Covers every write that was answered before the call, on whichever queue.
    fn flush(&mut self) -> Result<(), HalError> {
        let disk = selected()?;
        let window = self.window(&disk.part)?;
        let on = disk.waiting(disk.queue());
        if !disk.part.flush {
            // A controller without a volatile write cache; `Io` still tells that it is gone.
            return on.with_queue(|_, _| ());
        }
        let slots = on.queue.tags.claim(1, &on);
        for slot in slots_of(slots) {
            let _ = on.submit(slot, |queue| queue.submit_flush(&on.clock, slot, window)); // `wait` tells
        }
        let failed = on.queue.tags.wait(slots, &on);
        on.queue.tags.release(slots, &on);
        if failed == 0 { Ok(()) } else { Err(HalError::Io) }
    }
}

pub struct NvmeSummary {
    pub namespaces: u32,
    pub blocks_4k: u64,
    pub writable: bool,
}

fn try_vec<T: Clone>(len: usize, value: T) -> Result<Vec<T>, HalError> {
    let mut v = Vec::new();
    v.try_reserve_exact(len).map_err(|_| HalError::OutOfMemory)?;
    v.resize(len, value);
    Ok(v)
}

/// A `CpuQueue` for each queue of the selected controller there is memory and an interrupt for.
/// The others stay with the controller, unused. `Selected::hand_out` fills them.
fn make_queues(c: &Ctrl) -> Vec<CpuQueue> {
    let count = usize::from(c.ctrl.io_queues());
    let mut queues: Vec<CpuQueue> = Vec::new();
    if queues.try_reserve_exact(count).is_err() {
        return queues;
    }
    // The first queue shares message 0 with the admin queue; the others' go to worker cores.
    let interrupt = |queue: usize| match queue {
        0 => Some(c.irq),
        _ => pci::enable_irq(c.function, queue as u16).ok().and_then(pci::irq_seq_word),
    };
    let depth = c.ctrl.queue_depth();
    let depth = (SLOTS / count.max(1)).clamp(2 * BURST, nvme::QUEUE_DEPTH).min(depth);
    for queue in 0..count {
        // Two pages a slot to begin with. Fewer slots only mean fewer commands side by side.
        let mut slots: Vec<Option<SlotMem>> = Vec::new();
        if slots.try_reserve_exact(depth).is_err() { break; }
        while slots.len() < depth {
            let Ok(mem) = SlotMem::new() else { break };
            slots.push(Some(mem));
        }
        if slots.is_empty() { break; }
        let Some(irq) = interrupt(queue) else {
            kprintln!("[nvme] no interrupt for queue {}: the CPUs share those before it", queue);
            slots.into_iter().flatten().for_each(|mem| { KDma.free(mem.data); KDma.free(mem.list); });
            break;
        };
        let tags = Tags::new();
        tags.open(slots.len());
        queues.push(CpuQueue { tags, irq, state: KMutex::new(QueueState { pair: None, slots }), lost: AtomicU64::new(0), #[cfg(feature = "selftest")] sent: AtomicU64::new(0) });
    }
    queues
}

/// Starts the controller at PCI function `function`. Its register address is in `bar_slot`
/// from before it is enabled, so a kexec at any point stops it.
fn start_controller(function: u32, bar_slot: &AtomicU64) -> Result<Ctrl, HalError> {
    pci::enable_device(function, true, true)?;
    let (va, size) = pci::map_bar(function, 0, false)?;
    if size < BAR_MIN_LEN {
        return Err(HalError::Unsupported);
    }
    // SAFETY: `map_bar` mapped BAR0 uncached and nothing unmaps it; the registers the driver
    // touches lie below `bar_len_needed`, checked against the BAR's size before it starts.
    let mmio = unsafe { BarMmio::new(va) };
    let cap = mmio.r64(nvme::reg::CAP);
    if size < nvme::bar_len_needed(cap) {
        return Err(HalError::Unsupported);
    }
    // A queue per CPU, as far as there are messages and doorbells for them.
    let desc = pci::info(function)?;
    let messages = if desc.msix_cap != 0 { u32::from(desc.msix_table_size) } else { 1 };
    let mut queues = percpu::cpu_count().min(messages).max(1) as u16;
    while queues > 1 && size < nvme::bar_len_needed_for(cap, queues) {
        queues -= 1;
    }
    let handle = pci::enable_irq(function, 0)?;
    let irq = pci::irq_seq_word(handle).ok_or(HalError::Io)?;
    let clock = KClock::new(irq);
    let bounce = KDma.alloc(PAGE_SIZE as usize, false)?;
    bar_slot.store(va, Ordering::Release);
    match Controller::start_queues(mmio, &mut KDma, &clock, queues) {
        Ok(ctrl) => Ok(Ctrl { ctrl, bar: va, clock, irq, function, bounce, dead: false }),
        Err(e) => {
            // `start` disabled it, or it did not confirm that and `start` kept its buffers
            // from the allocator. Either way the function loses bus mastering and its
            // interrupt: a controller that is not driven is given no memory to touch.
            KDma.free(bounce);
            bar_slot.store(0, Ordering::Release);
            Err(e)
        }
    }
}

fn refusal_text(refusal: &GptRefusal) -> &'static str {
    match refusal {
        GptRefusal::NoProtectiveMbr => "no GPT (no protective MBR)",
        GptRefusal::HybridMbr => "a hybrid MBR",
        GptRefusal::PrimaryHeader => "the primary GPT header is not valid",
        GptRefusal::BackupHeader => "the backup GPT header is not valid",
        GptRefusal::HeadersDisagree => "the two GPT headers disagree",
        GptRefusal::EntriesCrc => "a GPT entry array fails its CRC",
        GptRefusal::EntrySize => "a GPT entry size this driver does not read",
        GptRefusal::EntryCount => "a GPT that claims more entries than any table has",
        GptRefusal::NoStorePartition => "no MakepadOS partition",
        GptRefusal::AmbiguousStorePartitions(_) => "more than one MakepadOS partition",
        GptRefusal::AmbiguousHomePartitions(_) => "more than one MakepadOS Home partition",
        GptRefusal::OutOfUsableRange => "a partition outside the GPT's usable range",
        GptRefusal::BeyondNamespace => "the GPT reaches beyond the namespace",
        GptRefusal::Overlap => "the MakepadOS partition overlaps another",
        GptRefusal::TooSmall => "the MakepadOS partition is too small",
        GptRefusal::Geometry => "LBAs that are not 512 B or 4 KiB, or carry metadata",
    }
}

/// Examines every namespace of controller `index`. Windows found go to `windows`; the return
/// value is how many MakepadOS partitions its tables hold.
fn examine_controller(index: usize, c: &mut Ctrl, scratch: &mut [u8], summary: &mut NvmeSummary, windows: &mut Vec<StorePart>) -> u32 {
    let mut list: Vec<(u32, IdentifyNamespace)> = Vec::new();
    let mut unlisted = 0u32;
    let listed = c.ctrl.namespaces(&c.clock, |nsid, ns| {
        if list.try_reserve(1).is_ok() {
            list.push((nsid, ns));
        } else {
            unlisted += 1;
        }
    });
    if let Err(e) = listed {
        kprintln!("[nvme] controller {}: its namespaces were not listed: {:?}", index, e);
    }
    if unlisted != 0 {
        kprintln!("[nvme] controller {}: no memory to list {} more namespaces, they stay read-only", index, unlisted);
    }
    let mut store_partitions = 0;
    for (nsid, ns) in list {
        summary.namespaces += 1;
        if ns.lba_shift < 32 {
            summary.blocks_4k = summary.blocks_4k.saturating_add(ns.nsze.saturating_mul(1 << ns.lba_shift) / STORE_BLOCK_SIZE as u64);
        }
        let granted = nvme::ns_geometry(&ns).and_then(|geometry| {
            let mut reader = NsReader { ctrl: &mut c.ctrl, clock: &c.clock, nsid, lba_shift: geometry.lba_shift, bounce: &c.bounce };
            gpt::examine_namespace_windows(&mut reader, nsid, &geometry, scratch)
        });
        if !c.ctrl.is_live() {
            // A read got no answer, so whatever `examine` said is not about the disk.
            kprintln!("[nvme] ns {}: the controller stopped answering, read-only", nsid);
            if c.ctrl.restart(&c.clock).is_err() {
                kprintln!("[nvme] controller {}: it does not restart, its other namespaces are skipped", index);
                c.dead = true;
                let _ = pci::stop_device(c.function);
                break;
            }
            continue;
        }
        match granted {
            Ok(grant) => {
                kprintln!("[nvme] ns {}: MakepadOS partition of {} blocks of 4 KiB", nsid, grant.store.blocks_4k());
                store_partitions += 1;
                if windows.try_reserve(1).is_ok() {
                    windows.push(StorePart { ctrl: index, windows: grant, flush: c.ctrl.identity().volatile_write_cache });
                }
            }
            Err(GptRefusal::AmbiguousStorePartitions(count)) => {
                kprintln!("[nvme] ns {}: {} MakepadOS partitions, read-only", nsid, count);
                store_partitions += count;
            }
            Err(GptRefusal::AmbiguousHomePartitions(count)) => {
                // This namespace still contains a Store. Do not select a second one.
                kprintln!("[nvme] ns {}: {} Home partitions, read-only", nsid, count);
                store_partitions += 1;
            }
            Err(refusal) => kprintln!("[nvme] ns {}: {}, read-only", nsid, refusal_text(&refusal)),
        }
    }
    store_partitions
}

/// Finds and starts the controllers. `NotFound` on a machine without one.
pub fn init() -> Result<NvmeSummary, HalError> {
    let mut functions = 0u32;
    while pci::find_class(CLASS_STORAGE, SUBCLASS_NVM, Some(PROG_IF_NVME), functions).is_some() {
        functions += 1;
    }
    if functions == 0 {
        return Err(HalError::NotFound);
    }
    // Finish required allocations before enabling any controller.
    let mut scratch = try_vec(2 * PAGE_SIZE as usize, 0u8)?;
    let mut ctrls: Vec<Ctrl> = Vec::new();
    ctrls.try_reserve_exact(functions as usize).map_err(|_| HalError::OutOfMemory)?;
    let mut bars: Vec<AtomicU64> = Vec::new();
    bars.try_reserve_exact(functions as usize).map_err(|_| HalError::OutOfMemory)?;
    bars.resize_with(functions as usize, || AtomicU64::new(0));
    let bars = bars.leak();
    BAR_COUNT.store(bars.len(), Ordering::Relaxed);
    BARS.store(bars.as_mut_ptr(), Ordering::Release);

    let mut last_error = HalError::NotFound;
    for (nth, bar_slot) in bars.iter().enumerate() {
        let Some(function) = pci::find_class(CLASS_STORAGE, SUBCLASS_NVM, Some(PROG_IF_NVME), nth as u32) else { break };
        match start_controller(function, bar_slot) {
            Ok(c) => {
                let version = c.ctrl.version();
                kprintln!(
                    "[nvme] controller {}: PCI function {}, NVMe {}.{}, {} KiB a command, write cache {}",
                    ctrls.len(),
                    function,
                    version >> 16,
                    (version >> 8) & 0xFF,
                    c.ctrl.max_transfer_bytes() >> 10,
                    if c.ctrl.identity().volatile_write_cache { "volatile" } else { "none" }
                );
                ctrls.push(c);
            }
            Err(e) => {
                let _ = pci::stop_device(function);
                kprintln!("[nvme] the controller at PCI function {} was not started: {:?}", function, e);
                last_error = e;
            }
        }
    }
    if ctrls.is_empty() {
        return Err(last_error);
    }

    let mut summary = NvmeSummary { namespaces: 0, blocks_4k: 0, writable: false };
    let mut windows: Vec<StorePart> = Vec::new();
    let mut store_partitions = 0;
    for (index, c) in ctrls.iter_mut().enumerate() {
        store_partitions += examine_controller(index, c, &mut scratch, &mut summary, &mut windows);
    }
    // Exactly one MakepadOS partition on the whole machine, or nothing is written anywhere.
    let part = match (store_partitions, windows.pop()) {
        (1, Some(part)) if !ctrls[part.ctrl].dead && ctrls[part.ctrl].ctrl.is_live() => Some(part),
        (0, _) => None,
        (count, _) => {
            kprintln!("[nvme] {} MakepadOS partitions on this machine: none is written, all stay read-only", count);
            None
        }
    };
    let mut blocks = 0;
    if let Some(part) = part {
        let c = &mut ctrls[part.ctrl];
        let queues = make_queues(c);
        if queues.is_empty() {
            kprintln!("[nvme] no memory for a command's pages: the MakepadOS partition is not used");
        } else {
            blocks = part.windows.store.blocks_4k();
            let step = c.ctrl.max_transfer_bytes().min(COMMAND_BYTES);
            let disk = Box::leak(Box::new(Selected { part, queues, running: AtomicUsize::new(1), step }));
            disk.hand_out(c);
            kprintln!("[nvme] {} I/O queues of {} commands for {} CPUs", disk.queues.len(), disk.queues[0].state.lock().slots.len(), percpu::cpu_count());
            SELECTED.store(disk, Ordering::Release);
        }
    }
    summary.writable = blocks != 0;
    *NVME.lock() = Some(ctrls);
    PART_BLOCKS.store(blocks, Ordering::Release);
    Ok(summary)
}

/// The partition the store may live on: `Some` only with a write window.
pub fn store_partition() -> Option<PartitionBlk> {
    (PART_BLOCKS.load(Ordering::Acquire) != 0).then_some(PartitionBlk::Store)
}

/// A valid format request block for that window is on the disk: in the window's first 4 KiB
/// block, naming this disk and this partition. A format overwrites it.
pub fn format_requested() -> bool {
    let Some(mut partition) = store_partition() else { return false };
    let Ok(mut block) = try_vec(STORE_BLOCK_SIZE, 0u8) else { return false };
    if partition.read_blocks(0, &mut block).is_err() {
        return false;
    }
    selected().is_ok_and(|disk| gpt::decode_format_request(&block, &disk.part.windows.store))
}

// ---------------------------------------------------------------------------------------------
// The crash extent's terminal path
// ---------------------------------------------------------------------------------------------

/// Pages the fatal path brings the selected controller up in, allocated when the crash extent
/// is published: what `Controller::start` asks for (admin and I/O queues, Identify page, PRP
/// list) and the data pages of one crash slot.
const FATAL_POOL: [usize; 7] = [
    nvme::PAGE_SIZE,
    nvme::PAGE_SIZE,
    (nvme::IO_QUEUE_ENTRIES_MAX as usize * nvme::SQE_LEN).next_multiple_of(nvme::PAGE_SIZE),
    (nvme::IO_QUEUE_ENTRIES_MAX as usize * nvme::CQE_LEN).next_multiple_of(nvme::PAGE_SIZE),
    nvme::PAGE_SIZE,
    nvme::PAGE_SIZE,
    makepad_os_core::crash_slot::CRASH_SLOT_LEN,
];
const _: () = assert!(nvme::ADMIN_QUEUE_ENTRIES as usize * nvme::SQE_LEN <= nvme::PAGE_SIZE);

/// The pool, set once by `publish_crash_extent` before `FATAL_READY`, then only touched by the
/// holder of `FATAL_LEASE`.
struct FatalPool(UnsafeCell<[Option<KDmaBuf>; 7]>);

// SAFETY: written once under `NVME` before `FATAL_READY` is published, and afterwards reached
// only by the single holder of `FATAL_LEASE`.
unsafe impl Sync for FatalPool {}

static FATAL_POOL_BUFS: FatalPool = FatalPool(UnsafeCell::new([const { None }; 7]));
static FATAL_READY: AtomicBool = AtomicBool::new(false);
static FATAL_LEASE: AtomicBool = AtomicBool::new(false);
static FATAL_BAR: AtomicU64 = AtomicU64::new(0);
/// The store window inside `SELECTED`, which `init` leaked and nothing changes.
static FATAL_WINDOW: AtomicPtr<WriteWindow> = AtomicPtr::new(core::ptr::null_mut());
static CRASH_START: AtomicU64 = AtomicU64::new(0);
static CRASH_BLOCKS: AtomicU64 = AtomicU64::new(0);

/// `DmaAlloc` over the pre-allocated pool: the smallest free buffer that fits.
struct FatalDma<'a>(&'a mut [Option<KDmaBuf>; 7]);

impl DmaAlloc for FatalDma<'_> {
    type Buf = KDmaBuf;

    fn alloc(&mut self, bytes: usize, _below_4g: bool) -> Result<KDmaBuf, HalError> {
        let best = self.0.iter().enumerate()
            .filter(|(_, b)| b.as_ref().is_some_and(|b| b.len() >= bytes))
            .min_by_key(|(_, b)| b.as_ref().map_or(usize::MAX, DmaMem::len)).map(|(i, _)| i);
        best.and_then(|i| self.0[i].take()).ok_or(HalError::OutOfMemory)
    }

    fn free(&mut self, buf: KDmaBuf) {
        if let Some(slot) = self.0.iter_mut().find(|b| b.is_none()) {
            *slot = Some(buf);
        }
    }
}

/// Gives the fatal path the crash extent: `block_count` store blocks from `start_block`, inside
/// the store's window. Allocates the pages the fatal path will bring the controller up in.
pub fn publish_crash_extent(start_block: u64, block_count: u64) -> Result<(), HalError> {
    let part = &selected()?.part;
    let guard = NVME.lock();
    let c = guard.as_ref().and_then(|ctrls| ctrls.get(part.ctrl)).ok_or(HalError::NotFound)?;
    if c.dead || !c.ctrl.is_live() { return Err(HalError::Io); }
    part.windows.store.block_range(start_block, block_count as usize * STORE_BLOCK_SIZE)?;
    if !FATAL_READY.load(Ordering::Acquire) {
        let mut bufs: [Option<KDmaBuf>; 7] = [const { None }; 7];
        for (slot, bytes) in bufs.iter_mut().zip(FATAL_POOL) {
            match KDma.alloc(bytes, false) {
                Ok(buf) if buf.bus() % nvme::PAGE_SIZE as u64 == 0 => *slot = Some(buf),
                Ok(buf) => KDma.free(buf),
                Err(_) => {}
            }
        }
        if bufs.iter().any(Option::is_none) {
            bufs.into_iter().flatten().for_each(|b| KDma.free(b));
            return Err(HalError::OutOfMemory);
        }
        // SAFETY: `FATAL_READY` is still clear, so no fatal path reads the pool, and `NVME` is
        // held, so no other publisher writes it.
        unsafe { *FATAL_POOL_BUFS.0.get() = bufs };
    }
    FATAL_BAR.store(c.bar, Ordering::Relaxed);
    FATAL_WINDOW.store(&part.windows.store as *const WriteWindow as *mut WriteWindow, Ordering::Relaxed);
    CRASH_START.store(start_block, Ordering::Relaxed);
    CRASH_BLOCKS.store(block_count, Ordering::Relaxed);
    FATAL_READY.store(true, Ordering::Release);
    Ok(())
}

/// Whether the fatal path may write the crash extent here.
pub fn crash_extent_published() -> bool {
    FATAL_READY.load(Ordering::Acquire) && PART_BLOCKS.load(Ordering::Acquire) != 0
}

/// The terminal lease on the controller: the first caller of the boot gets it, without waiting.
pub fn try_acquire_fatal() -> bool {
    !FATAL_LEASE.swap(true, Ordering::AcqRel)
}

/// Writes `data` (whole 4 KiB blocks) at `slot_offset_blocks` into the crash extent and flushes
/// it, polled, with interrupts off, never taking a lock or sleeping. The controller is reset and
/// brought up again with one I/O queue in the pool (`Controller::start`), so commands other cores
/// left in flight on any queue are dropped instead of raced; every other core must be parked. The commands go one
/// at a time on a spinning clock, each bounded by the controller's own timeouts.
pub fn fatal_write_crash_slot(slot_offset_blocks: u64, data: &[u8]) -> bool {
    let blocks = CRASH_BLOCKS.load(Ordering::Relaxed);
    if !crash_extent_published() || data.len() % STORE_BLOCK_SIZE != 0
        || slot_offset_blocks.checked_add((data.len() / STORE_BLOCK_SIZE) as u64).is_none_or(|end| end > blocks) || !try_acquire_fatal() {
        return false;
    }
    // SAFETY: published with `FATAL_READY`: the window lives in what `init` leaked for
    // `SELECTED`, which nothing replaces or changes.
    let Some(window) = (unsafe { FATAL_WINDOW.load(Ordering::Relaxed).as_ref() }) else { return false };
    // SAFETY: the lease above makes this the pool's only user for the rest of the boot.
    let pool = unsafe { &mut *FATAL_POOL_BUFS.0.get() };
    let Some(data_buf) = pool[6].take() else { return false };
    let clock = SpinClock::default();
    // SAFETY: the BAR `start_controller` mapped uncached and checked; nothing unmaps it.
    let mmio = unsafe { BarMmio::new(FATAL_BAR.load(Ordering::Relaxed)) };
    let Ok(mut ctrl) = Controller::start(mmio, &mut FatalDma(pool), &clock) else { return false };
    let step = ctrl.max_transfer_bytes().min(data_buf.len()) / STORE_BLOCK_SIZE * STORE_BLOCK_SIZE;
    if step == 0 {
        return false;
    }
    let mut block = CRASH_START.load(Ordering::Relaxed) + slot_offset_blocks;
    for src in data.chunks(step) {
        data_buf.write(0, src);
        let pages: [u64; makepad_os_core::crash_slot::CRASH_SLOT_LEN / PAGE_SIZE as usize] =
            core::array::from_fn(|i| data_buf.bus() + i as u64 * PAGE_SIZE);
        let Ok((prp1, prp2)) = build_prps(&pages[..src.len().div_ceil(PAGE_SIZE as usize)], 0, ctrl.prp_list()) else { return false };
        let nlb = (src.len() >> window.lba_shift()) as u32;
        if ctrl.write(&clock, window, window.lba_of_block(block), nlb, prp1, prp2).is_err() {
            return false;
        }
        block += (src.len() / STORE_BLOCK_SIZE) as u64;
    }
    !ctrl.identity().volatile_write_cache || ctrl.flush(&clock, window).is_ok()
}

/// Shuts the controllers down cleanly (kexec): nothing of theirs touches memory afterwards.
/// Runs with interrupts off and every other core parked, so it takes no mutex and never
/// sleeps: the shutdown `Controller::shutdown` does, through the registers alone.
pub fn quiesce() {
    PART_BLOCKS.store(0, Ordering::Release);
    let bars = BARS.load(Ordering::Acquire);
    if bars.is_null() { return; }
    // SAFETY: init publishes the leaked slice once, after publishing its length.
    let bars = unsafe { core::slice::from_raw_parts(bars, BAR_COUNT.load(Ordering::Relaxed)) };
    for slot in bars {
        let va = slot.swap(0, Ordering::AcqRel);
        if va != 0 {
            // SAFETY: the address `start_controller` got from `map_bar` and checked.
            nvme::shutdown_registers(&unsafe { BarMmio::new(va) }, &SpinClock::default());
        }
    }
}

/// Commands sent through a slot's pages, and straight to or from the caller's.
#[cfg(feature = "selftest")]
static COMMANDS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

#[cfg(feature = "selftest")]
#[path = "../selftest/store_nvme.rs"]
mod store_nvme;

#[cfg(feature = "selftest")]
mod tests {
    use super::*;
    use crate::{sched, store};
    use makepad_os_core::abi::crc32_ieee;
    use makepad_os_core::store::EXTENT_KIND_JIT_CACHE;

    type TestResult = Result<(), &'static str>;

    /// "MKPNVMET": the extent the transfer test borrows from the store and gives back.
    const TEST_EXTENT_ID: u64 = 0x4D4B_504E_564D_4554;
    const TEST_EXTENT_LEN: usize = 4 << 20;
    const TEST_BLOCKS: u64 = (TEST_EXTENT_LEN / STORE_BLOCK_SIZE) as u64;
    const READERS: usize = 8;
    /// Where the readers find the test extent, and how many of them read something else there.
    static READ_START: AtomicU64 = AtomicU64::new(0);
    static READ_FAILURES: AtomicUsize = AtomicUsize::new(0);
    const PERSIST_KEY: &[u8] = b"/selftest/nvme_persist";
    const PERSIST_VALUE: &[u8] = b"MakepadOS NVMe persist v1\n";

    fn fill_pattern(buf: &mut [u8], seed: u64) {
        let mut x = seed | 1;
        for b in buf {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            *b = (x >> 24) as u8;
        }
    }

    /// `len` bytes that start `offset` bytes after a page boundary.
    fn offset_buf(len: usize, offset: usize) -> Result<(Vec<u8>, usize), &'static str> {
        let buf = try_vec(len + 2 * PAGE_SIZE as usize, 0u8).map_err(|_| "no memory for a test buffer")?;
        let start = (PAGE_SIZE as usize - buf.as_ptr() as usize % PAGE_SIZE as usize) % PAGE_SIZE as usize + offset;
        Ok((buf, start))
    }

    fn interrupts() -> u32 {
        selected().map_or(0, |disk| disk.queues.iter().fold(0u32, |sum, queue| sum.wrapping_add(queue.irq.load(Ordering::Acquire))))
    }

    /// Every controller answers Identify, and LBA 0 of each namespace reads the same through
    /// two commands.
    fn identify_and_read() -> TestResult {
        let mut guard = NVME.lock();
        for (index, c) in guard.as_mut().ok_or("no controller")?.iter_mut().enumerate() {
            // Single commands need the first queue, which is a `CpuQueue`'s on the selected one.
            let disk = selected().ok().filter(|disk| disk.part.ctrl == index);
            if let Some(disk) = disk { disk.collect(c); }
            let result = identify_and_read_one(c);
            if let Some(disk) = disk { disk.hand_out(c); }
            result?;
        }
        Ok(())
    }

    fn identify_and_read_one(c: &mut Ctrl) -> TestResult {
        if !c.ctrl.is_live() || c.ctrl.max_transfer_bytes() < STORE_BLOCK_SIZE {
            return Err("a controller is not live after boot");
        }
        let mut first: Option<(u32, u8)> = None;
        c.ctrl.namespaces(&c.clock, |nsid, ns| {
            if nvme::ns_geometry(&ns).is_ok() {
                first.get_or_insert((nsid, ns.lba_shift));
            }
        })
        .map_err(|_| "Identify failed")?;
        let Some((nsid, lba_shift)) = first else { return Ok(()) };
        let bounce = &c.bounce;
        let mut a = [0u8; 512];
        let mut b = [0u8; 512];
        c.ctrl.read(&c.clock, nsid, 0, 1, bounce.bus(), 0).map_err(|_| "a read of LBA 0 failed")?;
        bounce.read(0, &mut a);
        bounce.write(0, &[0xA5; 512]);
        c.ctrl.read(&c.clock, nsid, 0, 8 >> (lba_shift - 9), bounce.bus(), 0).map_err(|_| "a read of the first 4 KiB failed")?;
        bounce.read(0, &mut b);
        if a != b {
            return Err("LBA 0 read twice gave two answers");
        }
        Ok(())
    }

    /// Writes `len` bytes of the test extent from a buffer at `write_offset` in its page and
    /// reads them back into one at `read_offset`.
    fn roundtrip(extent: &makepad_os_core::store::ExtentEntry, len: usize, write_offset: usize, read_offset: usize, seed: u64) -> TestResult {
        let (mut out, at) = offset_buf(len, write_offset)?;
        fill_pattern(&mut out[at..at + len], seed);
        store::with(|s| s.write_extent(extent, 0, &out[at..at + len])).map_err(|_| "a write to the test extent failed")?;
        let (mut back, to) = offset_buf(len, read_offset)?;
        store::with(|s| {
            s.device().invalidate_all(); // the bytes must come from the disk
            s.read_extent(extent, 0, &mut back[to..to + len])
        })
        .map_err(|_| "a read of the test extent failed")?;
        if out[at..at + len] != back[to..to + len] {
            return Err("the test extent read back differs from what was written");
        }
        Ok(())
    }

    /// One, two and many pages, with aligned and unaligned callers, then a flush.
    /// All inside an extent the store allocated for it.
    fn prp_rw_flush() -> TestResult {
        let irqs = interrupts();
        store::with(|s| {
            if s.find_extent(TEST_EXTENT_ID)?.is_some() {
                s.free_extent(TEST_EXTENT_ID)?; // left by a run that was cut short
            }
            Ok(())
        })
        .map_err(|_| "the test extent of an earlier run was not freed")?;
        let extent = store::with(|s| s.alloc_extent(TEST_EXTENT_ID, TEST_EXTENT_LEN as u64, true, EXTENT_KIND_JIT_CACHE)).map_err(|_| "no 4 MiB extent in the store")?;
        let result = (|| {
            roundtrip(&extent, STORE_BLOCK_SIZE, 0, 0x800, 1)?; // one page
            roundtrip(&extent, 2 * STORE_BLOCK_SIZE, 0, 0, 2)?; // PRP2 as the second page
            roundtrip(&extent, 2 * STORE_BLOCK_SIZE, 0x204, 1, 3)?; // unaligned destination
            roundtrip(&extent, TEST_EXTENT_LEN, 0x200, 0xE00, 4)?; // full PRP lists, several commands
            store::with(|s| s.flush()).map_err(|_| "the flush failed")?;
            readers_share_the_queue(&extent)
        })();
        store::with(|s| s.free_extent(TEST_EXTENT_ID)).map_err(|_| "the test extent was not freed")?;
        result?;
        if interrupts() == irqs {
            return Err("no interrupt arrived: every command was found by the 10 ms re-check");
        }
        Ok(())
    }

    /// Reads runs of 1 to 128 blocks all over the test extent, whose every block names itself.
    fn read_worker(id: usize) {
        let start = READ_START.load(Ordering::Acquire);
        let ok = try_vec(128 * STORE_BLOCK_SIZE, 0u8).is_ok_and(|mut buf| {
            (0..200u64).all(|round| {
                let at = (id as u64 * 131 + round * 37) % TEST_BLOCKS;
                let blocks = (1 << ((round + id as u64) % 8)).min(TEST_BLOCKS - at);
                let buf = &mut buf[..blocks as usize * STORE_BLOCK_SIZE];
                PartitionBlk::Store.read_blocks(start + at, buf).is_ok()
                    && buf.chunks_exact(STORE_BLOCK_SIZE).zip(at..).all(|(block, n)| block.iter().all(|&b| b == (n * 7 + (n >> 5)) as u8))
            })
        });
        if !ok {
            READ_FAILURES.fetch_add(1, Ordering::AcqRel);
        }
    }

    /// Threads that read at the same time, without the store's lock, each get their own bytes.
    fn readers_share_the_queue(extent: &makepad_os_core::store::ExtentEntry) -> TestResult {
        let mut data = try_vec(TEST_EXTENT_LEN, 0u8).map_err(|_| "no memory for a test buffer")?;
        for (block, n) in data.chunks_exact_mut(STORE_BLOCK_SIZE).zip(0u64..) {
            block.fill((n * 7 + (n >> 5)) as u8);
        }
        store::with(|s| s.write_extent(extent, 0, &data)).map_err(|_| "a write to the test extent failed")?;
        READ_START.store(extent.start_block, Ordering::Release);
        READ_FAILURES.store(0, Ordering::Release);
        let mut readers = [const { None }; READERS];
        for (id, reader) in readers.iter_mut().enumerate() {
            *reader = sched::spawn(read_worker, id, None);
        }
        let started = readers.iter().flatten().count();
        for reader in readers.into_iter().flatten() {
            reader.join();
        }
        if started != READERS {
            return Err("a reader thread did not start");
        }
        match READ_FAILURES.load(Ordering::Acquire) {
            0 => Ok(()),
            _ => Err("a reader got an error or another command's bytes"),
        }
    }

    /// A pinned value is read in 256 KiB steps after one lookup, also once its key is gone.
    fn pinned_bulk_read() -> TestResult {
        const KEY: &[u8] = b"/selftest/nvme_bulk";
        const LEN: usize = 5 * COMMAND_BYTES / 2 + 3;
        let mut value = try_vec(LEN, 0u8).map_err(|_| "no memory for a test value")?;
        fill_pattern(&mut value, 5);
        let mount = store::mount_seq();
        let pinned = store::with(|s| {
            s.put_kv(KEY, &value)?;
            let snap = s.snapshot_kv(KEY)?;
            let handle = store::pins().lock().open(snap, mount, KEY).ok_or(HalError::OutOfMemory)?;
            s.delete_kv(KEY)?;
            Ok((snap, handle))
        });
        let (snap, handle) = pinned.map_err(|_| "the value was not written and pinned")?;
        let read = || -> Result<Vec<u8>, HalError> {
            let mut extent = store::kv_extent(&snap, mount)?;
            let mut step = try_vec(COMMAND_BYTES, 0u8)?;
            let mut back = Vec::new();
            back.try_reserve_exact(LEN).map_err(|_| HalError::OutOfMemory)?;
            while back.len() < snap.byte_len as usize {
                let bytes = extent.read_at(back.len() as u64, &mut step)?;
                back.extend_from_slice(&step[bytes]);
            }
            Ok(back)
        };
        let back = read();
        store::pins().lock().close(handle);
        let back = back.map_err(|_| "a bulk read failed")?;
        if back != value || crc32_ieee(&back) != snap.payload_crc32 {
            return Err("the pinned value read back differs from what was written");
        }
        Ok(())
    }

    /// A key written through the store is read back after the controller was reset; on a
    /// later boot it is still there.
    fn store_write_persist() -> TestResult {
        let mut value = [0u8; 64];
        let read = |value: &mut [u8; 64]| {
            store::with(|s| {
                s.device().invalidate_all(); // the bytes must come from the disk
                s.get_kv(PERSIST_KEY, value)
            })
        };
        match read(&mut value) {
            Ok(len) if &value[..len] == PERSIST_VALUE => kprintln!("[nvme] the key of an earlier boot is on the disk"),
            Ok(_) => return Err("the key of an earlier boot holds other bytes"),
            Err(HalError::NotFound) => {
                store::with(|s| {
                    s.put_kv(PERSIST_KEY, PERSIST_VALUE)?;
                    s.flush()
                })
                .map_err(|_| "the key was not written")?;
            }
            Err(_) => return Err("the key was not read"),
        }
        {
            let disk = selected().map_err(|_| "no store partition")?;
            let mut guard = NVME.lock();
            let c = guard.as_mut().and_then(|ctrls| ctrls.get_mut(disk.part.ctrl)).ok_or("no controller")?;
            disk.recover(c);
            if !c.ctrl.is_live() {
                return Err("the controller did not restart");
            }
        }
        value.fill(0);
        match read(&mut value) {
            Ok(len) if &value[..len] == PERSIST_VALUE => Ok(()),
            _ => Err("the key does not read back after a controller reset"),
        }
    }

    fn run_one(name: &str, test: fn() -> TestResult) -> bool {
        match test() {
            Ok(()) => {
                kprintln!("[PASS] {}", name);
                true
            }
            Err(why) => {
                kprintln!("[FAIL] {}: {}", name, why);
                false
            }
        }
    }

    pub fn run() -> Option<bool> {
        if !run_one("home_block_bounds_ok", crate::pal::test_home_bounds) { return Some(false); }
        if NVME.lock().is_none() {
            return None;
        }
        // Writes are tested only where the store itself lives on the SSD: in an extent the
        // store hands out. A machine without the partition gets the read-only half.
        if store::backend_name() != "nvme" {
            return Some(run_one("nvme_identify_and_read_only_ok", identify_and_read));
        }
        Some(store_nvme::TESTS.iter().all(|(name, test)| run_one(name, *test))
            && run_one("nvme_identify_prp_rw_flush_ok", || identify_and_read().and_then(|()| prp_rw_flush())) && run_one("nvme_pinned_bulk_read_ok", pinned_bulk_read) && run_one("nvme_store_write_persist_ok", store_write_persist))
    }
}

/// The driver's self-test on the machine's own device: `None` without one.
#[cfg(feature = "selftest")]
pub fn selftest(_bi: &BootInfo) -> Option<bool> {
    tests::run()
}
