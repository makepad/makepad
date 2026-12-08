//! NVMe: the SSD as the store's block device, inside the one partition MakepadOS may write
//! (lane 5A). The controller logic is `makepad_os_core::nvme`; this file finds the controllers
//! on the PCIe bus, gives them their registers, DMA memory and interrupt, and decides whether
//! the machine has a partition the store may live on.
//!
//! The SSD holds other operating systems. Nothing is written unless `gpt::examine` granted a
//! `WriteWindow`, and only one may exist on the whole machine: every namespace of every
//! controller is examined at boot, and two or more MakepadOS partitions leave them all
//! read-only. The window is kept beside the controller and namespace it was read from
//! (`StorePart`, built in one place), and every Write and Flush is made from it.
//!
//! A transfer names the caller's own memory by physical address (no bounce copy): the buffer
//! is walked page by page into a PRP list. The caller sleeps on the controller's interrupt
//! and looks again every 10 ms in case one was lost. A command without an answer for 30 s
//! stops the controller; it is re-initialised once and the command retried, then the error is
//! `Io` and the controller stays off.
//!
//! Cost: nothing runs per frame. One interrupt and one wake per command of up to 2 MiB; one
//! page-table walk per 4 KiB. Boot adds one controller reset (bounded by `CAP.TO`) and about
//! 40 KiB of reads per namespace.

use super::mmio::{BarMmio, KClock, KDma, KDmaBuf};
use super::pci;
use crate::arch::x86_64::time::{delay_us, monotonic_ns};
use crate::arch::x86_64::KLock;
use crate::mm::{vmm, PAGE_SIZE};
use crate::sched::mutex::KMutex;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
#[cfg(feature = "selftest")]
use makepad_os_core::abi::BootInfo;
use makepad_os_core::drv::{Clock, DmaAlloc, DmaMem, Mmio};
use makepad_os_core::gpt::{self, GptRefusal, WriteWindow};
use makepad_os_core::hal::HalError;
use makepad_os_core::nvme::{self, build_prps, Controller, IdentifyNamespace, NsReader, PRP_LIST_ENTRIES};
use makepad_os_core::paging::PTE_WRITABLE;
use makepad_os_core::store::{BlockDevice, STORE_BLOCK_SIZE};

/// PCI class 01:08:02: mass storage, non-volatile memory, NVM Express.
const CLASS_STORAGE: u8 = 0x01;
const SUBCLASS_NVM: u8 = 0x08;
const PROG_IF_NVME: u8 = 0x02;
/// The registers up to `CAP`'s end must be there before `CAP` says how many more are.
const BAR_MIN_LEN: u64 = 0x1000;

struct Ctrl {
    ctrl: Controller<BarMmio, KDma>,
    clock: KClock,
    /// The controller's interrupt count (`pci::irq_seq_word`).
    #[cfg_attr(not(feature = "selftest"), allow(dead_code))]
    irq: &'static AtomicU32,
    /// A restart failed: no command is tried again.
    dead: bool,
}

/// The one partition writes go to: its window with the controller it is on. The namespace is
/// the window's own (`WriteWindow::nsid`): a Write or Flush cannot be given another.
struct StorePart {
    ctrl: usize,
    window: WriteWindow,
    /// The controller has a volatile write cache: `flush` issues a Flush.
    flush: bool,
}

struct Nvme {
    ctrls: Vec<Ctrl>,
    part: Option<StorePart>,
    /// The page addresses of the transfer in flight (room for 2 MiB from mid-page).
    pages: Vec<u64>,
    /// One page of DMA memory: the GPT reads at boot, and a buffer whose address the
    /// controller cannot take.
    bounce: KDmaBuf,
}

static NVME: KMutex<Option<Nvme>, { makepad_os_core::lockdep::rank::KMUTEX_BLK_DEV }> = KMutex::new(None);
/// The window's size in 4 KiB blocks, 0 without one: read without the mutex.
static PART_BLOCKS: AtomicU64 = AtomicU64::new(0);
/// The address of every started controller's registers, for `quiesce`, which must not take
/// the mutex. One slot per NVMe function found; 0 is a controller that is not running.
static BARS: KLock<&'static [AtomicU64]> = KLock::new(&[]);

/// The monotonic clock with a busy wait: for `quiesce`, where nothing may sleep.
struct SpinClock;

impl Clock for SpinClock {
    fn now_ns(&self) -> u64 {
        monotonic_ns()
    }
    fn wait(&self, ns: u64) {
        delay_us((ns / 1000).max(1));
    }
}

/// The MakepadOS partition of the SSD in 4 KiB blocks. One exists only with a write window.
#[derive(Clone, Copy)]
pub struct PartitionBlk {
    _p: (),
}

enum Op {
    Read { slba: u64, nlb: u32, prp1: u64, prp2: u64 },
    Write { slba: u64, nlb: u32, prp1: u64, prp2: u64 },
    Flush,
}

/// One command on the store's namespace. A controller that gave no answer was stopped by the
/// core driver; it is re-initialised once and the command sent again.
fn command(c: &mut Ctrl, part: &StorePart, op: &Op) -> Result<(), HalError> {
    if c.dead {
        return Err(HalError::Io);
    }
    let run = |c: &mut Ctrl| match *op {
        Op::Read { slba, nlb, prp1, prp2 } => c.ctrl.read(&c.clock, part.window.nsid(), slba, nlb, prp1, prp2),
        Op::Write { slba, nlb, prp1, prp2 } => c.ctrl.write(&c.clock, &part.window, slba, nlb, prp1, prp2),
        Op::Flush => c.ctrl.flush(&c.clock, &part.window),
    };
    let first = run(c);
    if first.is_ok() || c.ctrl.is_live() {
        return first;
    }
    kprintln!("[nvme] the controller gave no answer in {} s: restarting it once", nvme::COMMAND_TIMEOUT_NS / 1_000_000_000);
    let retried = c.ctrl.restart(&c.clock).and_then(|()| run(c));
    if retried.is_err() && !c.ctrl.is_live() {
        kprintln!("[nvme] the controller does not answer after its restart: it stays off");
        c.dead = true;
        return Err(HalError::Io);
    }
    retried
}

/// Reads or writes `len` bytes at `ptr`, from 4 KiB block `start_block` of the window.
fn transfer(write: bool, start_block: u64, ptr: *mut u8, len: usize) -> Result<(), HalError> {
    if len % STORE_BLOCK_SIZE != 0 {
        return Err(HalError::InvalidArg);
    }
    let mut guard = NVME.lock();
    let Nvme { ctrls, part, pages, bounce } = guard.as_mut().ok_or(HalError::NotFound)?;
    let part = part.as_ref().ok_or(HalError::NotFound)?;
    if start_block.checked_add((len / STORE_BLOCK_SIZE) as u64).is_none_or(|end| end > part.window.blocks_4k()) {
        return Err(HalError::InvalidArg);
    }
    let c = ctrls.get_mut(part.ctrl).ok_or(HalError::NotFound)?;
    let lba_shift = part.window.lba_shift();
    // The first PRP may start inside a page, on a 4-byte boundary. A buffer that starts
    // anywhere else goes through the bounce page, a block at a time.
    let direct = ptr as u64 & 3 == 0;
    let step = if direct { c.ctrl.max_transfer_bytes() / STORE_BLOCK_SIZE * STORE_BLOCK_SIZE } else { STORE_BLOCK_SIZE };
    let mut done = 0;
    while done < len {
        let chunk = (len - done).min(step);
        let va = ptr as u64 + done as u64;
        let slba = part.window.lba_of_block(start_block + (done / STORE_BLOCK_SIZE) as u64);
        let nlb = (chunk >> lba_shift) as u32;
        let (prp1, prp2) = if direct {
            pages.clear();
            let mut page_va = va & !(PAGE_SIZE - 1);
            while page_va < va + chunk as u64 {
                let at = page_va.max(va);
                // Touch the page: a demand-paged buffer gets its frame now, before the
                // controller is told the frame's address.
                let _ = unsafe { (at as *const u8).read_volatile() };
                let (pa, pte_bits, _) = vmm::translate(at).ok_or(HalError::InvalidArg)?;
                // The controller writes a read straight into the frame: only through a
                // mapping the caller itself may write.
                if (!write && pte_bits & PTE_WRITABLE == 0) || pages.len() == pages.capacity() {
                    return Err(HalError::InvalidArg);
                }
                pages.push(pa.0 & !(PAGE_SIZE - 1));
                page_va += PAGE_SIZE;
            }
            build_prps(&pages[..], (va % PAGE_SIZE) as u32, c.ctrl.prp_list())?
        } else {
            if write {
                bounce.write(0, unsafe { core::slice::from_raw_parts(va as *const u8, chunk) });
            }
            (bounce.bus(), 0)
        };
        let op = if write { Op::Write { slba, nlb, prp1, prp2 } } else { Op::Read { slba, nlb, prp1, prp2 } };
        command(c, part, &op)?;
        if !direct && !write {
            bounce.read(0, unsafe { core::slice::from_raw_parts_mut(va as *mut u8, chunk) });
        }
        done += chunk;
    }
    Ok(())
}

impl BlockDevice for PartitionBlk {
    fn block_count(&self) -> u64 {
        PART_BLOCKS.load(Ordering::Acquire)
    }
    fn read_blocks(&mut self, start_block: u64, buf: &mut [u8]) -> Result<(), HalError> {
        transfer(false, start_block, buf.as_mut_ptr(), buf.len())
    }
    fn write_blocks(&mut self, start_block: u64, buf: &[u8]) -> Result<(), HalError> {
        transfer(true, start_block, buf.as_ptr() as *mut u8, buf.len())
    }
    fn flush(&mut self) -> Result<(), HalError> {
        let mut guard = NVME.lock();
        let Nvme { ctrls, part, .. } = guard.as_mut().ok_or(HalError::NotFound)?;
        let part = part.as_ref().ok_or(HalError::NotFound)?;
        if !part.flush {
            return Ok(()); // a controller without a volatile write cache
        }
        command(ctrls.get_mut(part.ctrl).ok_or(HalError::NotFound)?, part, &Op::Flush)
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
    if size < nvme::bar_len_needed(mmio.r64(nvme::reg::CAP)) {
        return Err(HalError::Unsupported);
    }
    let handle = pci::enable_irq(function, 0)?;
    let irq = pci::irq_seq_word(handle).ok_or(HalError::Io)?;
    let clock = KClock::new(irq);
    bar_slot.store(va, Ordering::Release);
    match Controller::start(mmio, &mut KDma, &clock) {
        Ok(ctrl) => Ok(Ctrl { ctrl, clock, irq, dead: false }),
        Err(e) => {
            // `start` disabled it, or it did not confirm that and `start` kept its buffers
            // from the allocator. Either way the function loses bus mastering and its
            // interrupt: a controller that is not driven is given no memory to touch.
            bar_slot.store(0, Ordering::Release);
            let _ = pci::stop_device(function);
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
        GptRefusal::OutOfUsableRange => "a partition outside the GPT's usable range",
        GptRefusal::BeyondNamespace => "the GPT reaches beyond the namespace",
        GptRefusal::Overlap => "the MakepadOS partition overlaps another",
        GptRefusal::TooSmall => "the MakepadOS partition is too small",
        GptRefusal::Geometry => "LBAs that are not 512 B or 4 KiB, or carry metadata",
    }
}

/// Examines every namespace of controller `index`. Windows found go to `windows`; the return
/// value is how many MakepadOS partitions its tables hold.
fn examine_controller(index: usize, c: &mut Ctrl, bounce: &KDmaBuf, scratch: &mut [u8], summary: &mut NvmeSummary, windows: &mut Vec<StorePart>) -> u32 {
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
            let mut reader = NsReader { ctrl: &mut c.ctrl, clock: &c.clock, nsid, lba_shift: geometry.lba_shift, bounce };
            gpt::examine_namespace(&mut reader, nsid, &geometry, scratch)
        });
        if !c.ctrl.is_live() {
            // A read got no answer, so whatever `examine` said is not about the disk.
            kprintln!("[nvme] ns {}: the controller stopped answering, read-only", nsid);
            if c.ctrl.restart(&c.clock).is_err() {
                kprintln!("[nvme] controller {}: it does not restart, its other namespaces are skipped", index);
                c.dead = true;
                break;
            }
            continue;
        }
        match granted {
            Ok(window) => {
                kprintln!("[nvme] ns {}: MakepadOS partition of {} blocks of 4 KiB", nsid, window.blocks_4k());
                store_partitions += 1;
                if windows.try_reserve(1).is_ok() {
                    windows.push(StorePart { ctrl: index, window, flush: c.ctrl.identity().volatile_write_cache });
                }
            }
            Err(GptRefusal::AmbiguousStorePartitions(count)) => {
                kprintln!("[nvme] ns {}: {} MakepadOS partitions, read-only", nsid, count);
                store_partitions += count;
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
    let mut bars: Vec<AtomicU64> = Vec::new();
    bars.try_reserve_exact(functions as usize).map_err(|_| HalError::OutOfMemory)?;
    bars.resize_with(functions as usize, || AtomicU64::new(0));
    let bars: &'static [AtomicU64] = bars.leak();
    *BARS.lock() = bars;

    let mut ctrls: Vec<Ctrl> = Vec::new();
    ctrls.try_reserve_exact(functions as usize).map_err(|_| HalError::OutOfMemory)?;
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
                kprintln!("[nvme] the controller at PCI function {} was not started: {:?}", function, e);
                last_error = e;
            }
        }
    }
    if ctrls.is_empty() {
        return Err(last_error);
    }

    let bounce = KDma.alloc(PAGE_SIZE as usize, false)?;
    let mut scratch = try_vec(2 * PAGE_SIZE as usize, 0u8)?;
    let mut summary = NvmeSummary { namespaces: 0, blocks_4k: 0, writable: false };
    let mut windows: Vec<StorePart> = Vec::new();
    let mut store_partitions = 0;
    for (index, c) in ctrls.iter_mut().enumerate() {
        store_partitions += examine_controller(index, c, &bounce, &mut scratch, &mut summary, &mut windows);
    }
    // Exactly one MakepadOS partition on the whole machine, or nothing is written anywhere.
    let part = match (store_partitions, windows.pop()) {
        (1, Some(part)) => Some(part),
        (0, _) => None,
        (count, _) => {
            kprintln!("[nvme] {} MakepadOS partitions on this machine: none is written, all stay read-only", count);
            None
        }
    };
    let mut pages = Vec::new();
    pages.try_reserve_exact(PRP_LIST_ENTRIES + 1).map_err(|_| HalError::OutOfMemory)?;
    summary.writable = part.is_some();
    let blocks = part.as_ref().map_or(0, |part| part.window.blocks_4k());
    *NVME.lock() = Some(Nvme { ctrls, part, pages, bounce });
    PART_BLOCKS.store(blocks, Ordering::Release);
    Ok(summary)
}

/// The partition the store may live on: `Some` only with a write window.
pub fn store_partition() -> Option<PartitionBlk> {
    (PART_BLOCKS.load(Ordering::Acquire) != 0).then_some(PartitionBlk { _p: () })
}

/// A valid format request block for that window is on the disk: in the window's first 4 KiB
/// block, naming this disk and this partition. A format overwrites it.
pub fn format_requested() -> bool {
    let Some(mut partition) = store_partition() else { return false };
    let Ok(mut block) = try_vec(STORE_BLOCK_SIZE, 0u8) else { return false };
    if partition.read_blocks(0, &mut block).is_err() {
        return false;
    }
    NVME.lock().as_ref().and_then(|state| state.part.as_ref()).is_some_and(|part| gpt::decode_format_request(&block, &part.window))
}

/// Shuts the controllers down cleanly (kexec): nothing of theirs touches memory afterwards.
/// Runs with interrupts off and every other core parked, so it takes no mutex and never
/// sleeps: the shutdown `Controller::shutdown` does, through the registers alone.
pub fn quiesce() {
    PART_BLOCKS.store(0, Ordering::Release);
    let bars: &'static [AtomicU64] = *BARS.lock();
    for slot in bars {
        let va = slot.swap(0, Ordering::AcqRel);
        if va != 0 {
            // SAFETY: the address `start_controller` got from `map_bar` and checked.
            nvme::shutdown_registers(&unsafe { BarMmio::new(va) }, &SpinClock);
        }
    }
}

#[cfg(feature = "selftest")]
mod tests {
    use super::*;
    use crate::store;
    use makepad_os_core::store::EXTENT_KIND_JIT_CACHE;

    type TestResult = Result<(), &'static str>;

    /// "MKPNVMET": the extent the transfer test borrows from the store and gives back.
    const TEST_EXTENT_ID: u64 = 0x4D4B_504E_564D_4554;
    const TEST_EXTENT_LEN: usize = 4 << 20;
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
        NVME.lock().as_ref().map_or(0, |state| state.ctrls.iter().fold(0u32, |sum, c| sum.wrapping_add(c.irq.load(Ordering::Acquire))))
    }

    /// Every controller answers Identify, and LBA 0 of each namespace reads the same through
    /// two commands.
    fn identify_and_read() -> TestResult {
        let mut guard = NVME.lock();
        let Nvme { ctrls, bounce, .. } = guard.as_mut().ok_or("no controller")?;
        for c in ctrls.iter_mut() {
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
            let Some((nsid, lba_shift)) = first else { continue };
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
        store::with(|s| s.read_extent(extent, 0, &mut back[to..to + len])).map_err(|_| "a read of the test extent failed")?;
        if out[at..at + len] != back[to..to + len] {
            return Err("the test extent read back differs from what was written");
        }
        Ok(())
    }

    /// One, two and many pages, from page starts and from inside a page, and a buffer the
    /// controller cannot be given directly; then a flush. All inside an extent the store
    /// allocated for it.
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
            roundtrip(&extent, STORE_BLOCK_SIZE, 0, 0x800, 1)?; // PRP1 alone, then two pages
            roundtrip(&extent, 2 * STORE_BLOCK_SIZE, 0, 0, 2)?; // PRP2 as the second page
            roundtrip(&extent, 2 * STORE_BLOCK_SIZE, 0x204, 1, 3)?; // three pages; the bounce page
            roundtrip(&extent, TEST_EXTENT_LEN, 0x200, 0xE00, 4)?; // full PRP lists, several commands
            store::with(|s| s.flush()).map_err(|_| "the flush failed")
        })();
        store::with(|s| s.free_extent(TEST_EXTENT_ID)).map_err(|_| "the test extent was not freed")?;
        result?;
        if interrupts() == irqs {
            return Err("no interrupt arrived: every command was found by the 10 ms re-check");
        }
        Ok(())
    }

    /// A key written through the store is read back after the controller was reset; on a
    /// later boot it is still there.
    fn store_write_persist() -> TestResult {
        let mut value = [0u8; 64];
        let read = |value: &mut [u8; 64]| store::with(|s| s.get_kv(PERSIST_KEY, value));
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
            let mut guard = NVME.lock();
            let Nvme { ctrls, part, .. } = guard.as_mut().ok_or("no controller")?;
            let c = part.as_ref().and_then(|part| ctrls.get_mut(part.ctrl)).ok_or("no store partition")?;
            c.ctrl.restart(&c.clock).map_err(|_| "the controller did not restart")?;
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
        if NVME.lock().is_none() {
            return None;
        }
        // Writes are tested only where the store itself lives on the SSD: in an extent the
        // store hands out. A machine without the partition gets the read-only half.
        if store::backend_name() != "nvme" {
            return Some(run_one("nvme_identify_and_read_only_ok", identify_and_read));
        }
        Some(run_one("nvme_identify_prp_rw_flush_ok", || identify_and_read().and_then(|()| prp_rw_flush())) && run_one("nvme_store_write_persist_ok", store_write_persist))
    }
}

/// The driver's self-test on the machine's own device: `None` without one.
#[cfg(feature = "selftest")]
pub fn selftest(_bi: &BootInfo) -> Option<bool> {
    tests::run()
}
