//! Crash capture across a reset, the kernel's half of `crash_slot`.
//!
//! At boot, right after the store mounts, `harvest` makes sure the crash extent exists, saves
//! every crash the device has not reported yet as `/var/crash/<boot id>.txt` and `.bin`, and
//! arms this boot's fatal path: the sequence its crash will write, published in atomics. The
//! board then hands the extent's place on the disk to its block driver.
//!
//! At a fatal error, `capture` takes the one-per-boot lease (a compare-exchange: no lock, no
//! wait, no allocation), builds the slot image in a static buffer and gives it to the board's
//! polled writer. Everything it touches was set up at boot, so it works with the scheduler,
//! the heap and every other CPU stopped.

use alloc::{string::String, vec, vec::Vec};
use core::cell::UnsafeCell;
use core::fmt::Write;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use makepad_os_core::crash_slot::{
    index_push, next_seq, pick_newest_unharvested, report_name, write_report, write_summary, CrashDetail, Harvested, Pick, RamFatal,
    SlotBuilder, SlotCopy, CRASH_SLOT_LEN,
};
use makepad_os_core::flight_format::{FatalRecord, FATAL_RECORD_LEN};
use makepad_os_core::hal::HalError;
use makepad_os_core::safe_hw::poll_bounded;
use makepad_os_core::store::{BlockDevice, ExtentEntry, Store, STORE_BLOCK_SIZE};

pub const CRASH_DIR: &str = "/var/crash/";
const LAST_KEY: &[u8] = b"/var/crash/last_harvested_id";
/// The saved reports' names, one per line, oldest first.
pub(crate) const INDEX_KEY: &[u8] = b"/var/crash/index";
/// Reports one boot saves at most: both slots and a RAM record.
const MAX_PER_BOOT: usize = 3;

/// The sequence this boot's crash writes; 0 until `harvest` armed the fatal path.
static SEQ: AtomicU64 = AtomicU64::new(0);
static BOOT_ID: AtomicU64 = AtomicU64::new(0);
static EXEC_GENERATION: AtomicU64 = AtomicU64::new(0);
/// The core of the boot's first fatal path, which holds the slot for good.
static LEASE: AtomicU32 = AtomicU32::new(NO_CORE);
const NO_CORE: u32 = u32::MAX;
/// The holder of `LEASE` is done with the disk, whatever came of it.
static CAPTURE_FINISHED: AtomicBool = AtomicBool::new(false);
/// How long a later fatal path leaves the machine to the one that is writing.
const HOLDER_WAIT_NS: u64 = 3_000_000_000;

#[repr(C, align(4096))]
struct ImageBuf(UnsafeCell<[u8; CRASH_SLOT_LEN]>);

// SAFETY: only the holder of `LEASE` reaches the bytes, and `LEASE` is taken once per boot.
unsafe impl Sync for ImageBuf {}

static IMAGE: ImageBuf = ImageBuf(UnsafeCell::new([0; CRASH_SLOT_LEN]));

/// A fault's register state, kept by the exception path for the capture its fatal path makes
/// later, when that path no longer has the trap frame.
struct StagedDetail(UnsafeCell<CrashDetail>);

// SAFETY: written once, by the caller that moves `STAGE` from EMPTY to WRITING, and read only
// after it published READY.
unsafe impl Sync for StagedDetail {}

const STAGE_EMPTY: u8 = 0;
const STAGE_WRITING: u8 = 1;
const STAGE_READY: u8 = 2;
static STAGE: AtomicU8 = AtomicU8::new(STAGE_EMPTY);
static STAGED: StagedDetail = StagedDetail(UnsafeCell::new(CrashDetail::new(
    makepad_os_core::crash_slot::CrashArch::Other(0), makepad_os_core::crash_slot::CrashReason::Other(0), 0, 0)));

/// Keeps the failing CPU's state for this boot's capture; the first caller wins, without
/// waiting. A capture on the same core uses it instead of the state its own path knows.
pub fn stage_detail(detail: &CrashDetail) {
    if STAGE.compare_exchange(STAGE_EMPTY, STAGE_WRITING, Ordering::AcqRel, Ordering::Relaxed).is_ok() {
        // SAFETY: the exchange above made this caller the only writer, and no reader looks
        // before READY.
        unsafe { *STAGED.0.get() = *detail };
        STAGE.store(STAGE_READY, Ordering::Release);
    }
}

fn staged_for(core: u32) -> Option<CrashDetail> {
    // SAFETY: READY is stored once, after the only write.
    (STAGE.load(Ordering::Acquire) == STAGE_READY).then(|| unsafe { *STAGED.0.get() }).filter(|d| d.core == core)
}

/// What became of a fatal path's capture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Capture {
    /// No extent was published: no persistent store, or the fatal came before the mount.
    NotArmed,
    /// An earlier fatal path of this boot holds the slot.
    Taken,
    /// The image was built and the writer gave up: `seq`, bytes.
    WriteFailed(u64, usize),
    /// Written and flushed: `seq`, bytes.
    Written(u64, usize),
}

/// Records this crash in the boot's slot, with the state a fault on this core staged when
/// there is one, else `detail`. `fill` adds rings and console text to the image;
/// `write` puts `bytes` at `block_offset` blocks into the crash extent and flushes, returning
/// whether the device took them. Lock-free and allocation-free; call it once the fatal path
/// has stopped the other CPUs and masked interrupts. When another CPU's fatal path holds the
/// slot this waits for it, a few seconds at most: the caller resets the machine next, and that
/// would cut the image off half written.
pub fn capture(detail: &CrashDetail, fatal: Option<&FatalRecord>, fill: impl FnOnce(&mut SlotBuilder<'_>),
    write: impl FnOnce(u64, &[u8]) -> bool) -> Capture {
    let seq = SEQ.load(Ordering::Acquire);
    if seq == 0 {
        return Capture::NotArmed;
    }
    if let Err(holder) = LEASE.compare_exchange(NO_CORE, detail.core, Ordering::AcqRel, Ordering::Acquire) {
        // A fatal inside the capture itself is what the holder would be waiting for.
        if holder != detail.core {
            let _ = poll_bounded(crate::drv::now_ns, HOLDER_WAIT_NS, u32::MAX,
                || Ok(CAPTURE_FINISHED.load(Ordering::Acquire).then_some(())), core::hint::spin_loop);
        }
        return Capture::Taken;
    }
    let capture = capture_held(seq, detail, fatal, fill, write);
    CAPTURE_FINISHED.store(true, Ordering::Release);
    capture
}

/// `capture`, for the holder of `LEASE`.
fn capture_held(seq: u64, detail: &CrashDetail, fatal: Option<&FatalRecord>, fill: impl FnOnce(&mut SlotBuilder<'_>),
    write: impl FnOnce(u64, &[u8]) -> bool) -> Capture {
    let detail = staged_for(detail.core).unwrap_or(*detail);
    // SAFETY: the lease above is ours for the rest of the boot: nothing else reaches IMAGE.
    let buf = unsafe { &mut *IMAGE.0.get() };
    let Some(mut builder) = SlotBuilder::new(buf, seq, BOOT_ID.load(Ordering::Relaxed), EXEC_GENERATION.load(Ordering::Relaxed), &detail, fatal) else {
        return Capture::WriteFailed(seq, 0);
    };
    fill(&mut builder);
    let len = builder.finish();
    if write(SlotCopy::for_seq(seq).block_offset(), &buf[..len]) { Capture::Written(seq, len) } else { Capture::WriteFailed(seq, len) }
}

/// One line on a capture, for the serial line and the text log.
pub fn describe(c: Capture, w: &mut dyn Write) {
    let boot = BOOT_ID.load(Ordering::Relaxed);
    let _ = match c {
        Capture::NotArmed => writeln!(w, "[crash-slot] not armed: no crash extent on a persistent store yet"),
        Capture::Taken => writeln!(w, "[crash-slot] an earlier fatal of this boot holds the slot"),
        Capture::WriteFailed(seq, len) => writeln!(w, "[crash-slot] boot {boot:016x} seq {seq}: the disk did not take the {len}-byte image"),
        Capture::Written(seq, len) => writeln!(w, "[crash-slot] boot {boot:016x} seq {seq}: {len} bytes written and flushed (slot {:?})", SlotCopy::for_seq(seq)),
    };
}

fn key(name: &str, ext: &str) -> Vec<u8> {
    [CRASH_DIR.as_bytes(), name.as_bytes(), ext.as_bytes()].concat()
}

/// A small key's whole value, `None` when the key does not exist.
pub(crate) fn get_small<D: BlockDevice>(s: &mut Store<'_, D>, key: &[u8]) -> Result<Option<Vec<u8>>, HalError> {
    let Some(rec) = s.stat_kv(key)? else { return Ok(None) };
    let mut out = vec![0; rec.byte_len as usize];
    let n = s.get_kv(key, &mut out)?;
    out.truncate(n);
    Ok(Some(out))
}

/// Saves `pick` and advances `last_harvested_id`, in one transaction.
fn save<D: BlockDevice>(s: &mut Store<'_, D>, pick: &Pick<'_>, last: Option<Harvested>) -> Result<(Harvested, String), HalError> {
    let mut name = [0; 16];
    let name = report_name(pick.boot_id(), &mut name);
    let mut text = String::new();
    write_report(pick, &mut text).map_err(|_| HalError::InvalidArg)?;
    let mut summary = String::new();
    let _ = write_summary(pick, &mut summary);
    let record;
    let bin: &[u8] = match pick {
        Pick::Slot(slot) => slot.image,
        Pick::Ram(ram) => {
            record = ram.record.encode();
            &record[..FATAL_RECORD_LEN]
        }
    };
    let old_index = get_small(s, INDEX_KEY)?.unwrap_or_default();
    let mut index = vec![0u8; old_index.len() + name.len() + 2];
    let (len, evicted) = index_push(&old_index, name, &mut index).ok_or(HalError::Corrupt)?;
    let evicted: Vec<String> = evicted.map(String::from).collect();
    let harvested = pick.harvested(last);
    let mut marker = [0; 64];
    let marker_len = harvested.encode(&mut marker);
    let staged = (|| {
        s.stage_put_kv(&key(name, ".txt"), text.as_bytes())?;
        s.stage_put_kv(&key(name, ".bin"), bin)?;
        for old in &evicted {
            for ext in [".txt", ".bin"] {
                match s.stage_delete_kv(&key(old, ext)) {
                    Ok(()) | Err(HalError::NotFound) => {}
                    Err(e) => return Err(e),
                }
            }
        }
        s.stage_put_kv(INDEX_KEY, &index[..len])?;
        s.stage_put_kv(LAST_KEY, &marker[..marker_len])?;
        s.commit()
    })();
    if let Err(e) = staged {
        if s.in_transaction() {
            s.abort();
        }
        return Err(e);
    }
    for old in &evicted {
        kprintln!("[crash-harvest] evicted /var/crash/{old}: more than 16 reports kept");
    }
    kprintln!("[crash-harvest] saved /var/crash/{name}.txt ({summary})");
    Ok((harvested, String::from(name)))
}

/// Saves what the previous boots left and arms this boot's fatal path. `ram` is the previous
/// boot's first-fatal record from retained memory, when the board keeps one; `boot_id` and
/// `exec_generation` name this boot in the image its crash would write. Returns the crash
/// extent for the board's block driver. Never formats or repairs anything but its own keys.
pub fn harvest<D: BlockDevice>(s: &mut Store<'_, D>, ram: Option<RamFatal>, boot_id: u64, exec_generation: u64) -> Result<ExtentEntry, HalError> {
    let (extent, made) = s.ensure_crash_slot_extent()?;
    if made {
        kprintln!("[crash-harvest] crash extent made: blocks {}..{}", extent.start_block, extent.start_block + extent.block_count);
    }
    let mut image = vec![0u8; extent.block_count as usize * STORE_BLOCK_SIZE];
    s.read_extent(&extent, 0, &mut image)?;
    let (a, b) = (&image[SlotCopy::A.byte_range()], &image[SlotCopy::B.byte_range()]);
    let mut last = get_small(s, LAST_KEY)?.and_then(|t| Harvested::parse(&t));
    for _ in 0..MAX_PER_BOOT {
        let Some(pick) = pick_newest_unharvested(a, b, ram, last) else { break };
        match save(s, &pick, last) {
            Ok((h, _)) => last = Some(h),
            Err(e) => {
                kprintln!("[crash-harvest] the report of boot {:016x} was not saved: {:?}", pick.boot_id(), e);
                break;
            }
        }
    }
    BOOT_ID.store(boot_id, Ordering::Relaxed);
    EXEC_GENERATION.store(exec_generation, Ordering::Relaxed);
    let seq = next_seq(a, b, last);
    SEQ.store(seq, Ordering::Release);
    kprintln!("[crash-harvest] armed: a crash of boot {:016x} writes seq {} (slot {:?})", boot_id, seq, SlotCopy::for_seq(seq));
    Ok(extent)
}
