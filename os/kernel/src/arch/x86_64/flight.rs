//! The crash flight recorder in retained memory (`flight_format`): header copies A and B and the
//! boot's first-fatal slot, laid out by `RegionLayout` at the end of the crash-log block the
//! loader hands over, so they survive a kexec like the text log in front of them.
//!
//! Each boot reports what the previous one left there, writes the next header copy and empties
//! the slot. The first fatal path of the boot claims the slot and publishes its typed record
//! before it writes any text, so the record exists even when the console is what failed; later
//! fatal paths are only counted.
//!
//! Each core also notes events in an in-memory ring (`note`). The rings stay out of the
//! retained region: a fatal path copies them into the crash slot on the disk (`write_rings`),
//! which is what carries them across the reset.

use super::{rdtsc, time};
use core::cell::UnsafeCell;
use core::fmt::{self, Write};
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, Ordering};
use makepad_os_core::abi::{BootInfo, BOOT_FLAG_KEXEC, PSTORE_HEADER_LEN};
use makepad_os_core::crash_slot::{RamFatal, SlotBuilder};
use makepad_os_core::flight_format::{
    read_region, FatalCause, FatalEvidence, FatalRecord, FirstFatalSlot, FlightHeader, FormatError, HeaderCopy, RegionLayout,
    ResetCause,
};
use makepad_os_core::flight_ring::FlightRing;
use makepad_os_core::policy::health::SubsystemId;
pub use makepad_os_core::flight_format::KernelEvent as Event;

/// The header and the first-fatal slot; the event rings live in kernel memory instead.
const LAYOUT: RegionLayout = RegionLayout { sources: 0, ring_slots: 0 };

/// The region's base in the direct map, null until `init` formatted it for this boot.
static REGION: AtomicPtr<u8> = AtomicPtr::new(core::ptr::null_mut());
static BOOT_ID: AtomicU64 = AtomicU64::new(0);
static EXEC_GENERATION: AtomicU64 = AtomicU64::new(0);

/// Event rings, one per core modulo their count; cores that share one only collide, which
/// the ring counts as lost.
const RINGS: usize = 8;
const RING_SLOTS: usize = 64;
static RING: [FlightRing<RING_SLOTS>; RINGS] = [const { FlightRing::new() }; RINGS];

/// The previous boot's complete fatal record, for the crash harvest when no slot on the disk
/// holds that boot. Written once by `init` on the boot core before any other core runs.
struct PreviousFatal(UnsafeCell<Option<RamFatal>>);

// SAFETY: written only by `init` before `PREVIOUS_SET` is published, read only after.
unsafe impl Sync for PreviousFatal {}

static PREVIOUS: PreviousFatal = PreviousFatal(UnsafeCell::new(None));
static PREVIOUS_SET: AtomicBool = AtomicBool::new(false);

/// Bytes the region takes from the end of a crash-log block of `len` bytes: none when the block
/// could not also hold a text log.
pub fn reserved(len: usize) -> usize {
    let region = LAYOUT.len();
    if len >= region + PSTORE_HEADER_LEN + 64 { region } else { 0 }
}

fn slot() -> Option<&'static FirstFatalSlot> {
    let base = REGION.load(Ordering::Acquire);
    // SAFETY: `init` checked that the region is reserved, mapped for the whole boot and aligned
    // for the slot's atomics, which accept any bit pattern. Nothing else writes those bytes.
    (!base.is_null()).then(|| unsafe { &*(base.add(RegionLayout::FATAL.start) as *const FirstFatalSlot) })
}

/// The reset cause the previous boot's record implies, as far as it does.
fn reset_cause(bi: &BootInfo, fatal: Option<&FatalEvidence>) -> ResetCause {
    if bi.boot_flags & BOOT_FLAG_KEXEC != 0 {
        return ResetCause::Requested;
    }
    match fatal {
        Some(FatalEvidence::Complete { record, .. }) => match record.cause {
            FatalCause::Panic | FatalCause::CpuException | FatalCause::MachineCheck => ResetCause::Panic,
            FatalCause::WatchdogExpiry => ResetCause::SupervisorWatchdog,
            FatalCause::BootTrialFailed => ResetCause::TrialRollback,
            _ => ResetCause::Unknown,
        },
        _ => ResetCause::Unknown,
    }
}

/// One line on what the previous boot left, for the console and the text log.
struct Previous<'a>(&'a FlightHeader, &'a FatalEvidence);

impl fmt::Display for Previous<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (h, fatal) = (self.0, self.1);
        write!(f, "[flight] boot {:#x} (epoch {}, record {}): ", h.boot_id, h.exec_generation, h.generation)?;
        match fatal {
            FatalEvidence::None => f.write_str("no fatal"),
            FatalEvidence::Incomplete { cpu, later_fatals } => {
                write!(f, "cpu{cpu} claimed a fatal and never finished it ({later_fatals} later fatals)")
            }
            FatalEvidence::Corrupt(e) => write!(f, "the first-fatal record is unreadable: {e:?}"),
            FatalEvidence::Complete { record: r, later_fatals } => {
                write!(f, "first fatal {:?} on cpu{} at {} ms, subsystem {}, {:?}", r.cause, r.cpu, r.timestamp_ns / 1_000_000, r.subsystem.0, r.evidence)?;
                if let Some(tid) = r.cpu_state.thread {
                    write!(f, " tid={tid}")?;
                }
                if let Some(ip) = r.cpu_state.ip {
                    write!(f, " ip={ip:#x}")?;
                }
                if let Some(va) = r.mm.fault_va {
                    write!(f, " fault_va={va:#x}")?;
                }
                if let Some(rank) = r.lock.awaited_rank {
                    write!(f, " awaited_rank={rank}")?;
                }
                if let Some(owner) = r.lock.owner {
                    write!(f, " owner={owner}")?;
                }
                write!(f, " ({later_fatals} later fatals)")
            }
        }
    }
}

/// Reports the previous boot's region into `out`, then formats it for this one. The crash-log
/// block is `len` bytes at `va` in the direct map, reserved for the whole boot.
pub fn init(bi: &BootInfo, va: *mut u8, len: usize, out: &mut dyn Write) {
    let size = reserved(len);
    if size == 0 {
        return;
    }
    // SAFETY: `size <= len`: the result stays inside the block.
    let base = unsafe { va.add(len - size) };
    if !(base as usize).is_multiple_of(64) {
        return;
    }
    // SAFETY: the end of the reserved block, which the text log never reaches (`crate::pstore`
    // opens only the part before it). No reference to these bytes is live yet.
    let region = unsafe { core::slice::from_raw_parts_mut(base, size) };
    let previous = read_region(region);
    match &previous {
        Ok(report) => {
            let _ = writeln!(out, "{}", Previous(&report.header.header, &report.fatal));
            if let Some((copy, e)) = report.header.rejected.filter(|(_, e)| *e != FormatError::Magic) {
                let _ = writeln!(out, "[flight] header copy {:?} was rejected: {:?}", copy, e);
            }
        }
        // A block no boot has formatted yet.
        Err(FormatError::Magic | FormatError::Short) => {}
        Err(e) => {
            let _ = writeln!(out, "[flight] the previous region is unreadable: {:?}", e);
        }
    }
    let (generation, fatal) = match &previous {
        Ok(report) => (report.header.header.generation.wrapping_add(1), Some(&report.fatal)),
        Err(_) => (0, None),
    };
    if let Ok(report) = &previous {
        if let FatalEvidence::Complete { record, later_fatals } = report.fatal {
            if !PREVIOUS_SET.load(Ordering::Acquire) {
                // SAFETY: the boot core runs alone here and nothing has read the cell yet.
                unsafe { *PREVIOUS.0.get() = Some(RamFatal { header: report.header.header, record, later_fatals }) };
                PREVIOUS_SET.store(true, Ordering::Release);
            }
        }
    }
    let header = FlightHeader {
        generation,
        boot_id: rdtsc() ^ generation.rotate_left(32),
        exec_generation: bi.boot_epoch,
        reset_cause: reset_cause(bi, fatal),
        lost_optional_events: 0,
        sources: LAYOUT.sources,
        ring_slots: LAYOUT.ring_slots,
    };
    region[HeaderCopy::for_generation(generation).range()].copy_from_slice(&header.encode());
    BOOT_ID.store(header.boot_id, Ordering::Relaxed);
    EXEC_GENERATION.store(header.exec_generation, Ordering::Relaxed);
    REGION.store(base, Ordering::Release);
    if let Some(slot) = slot() {
        slot.reset();
    }
}

/// Claims the boot's first-fatal slot for this CPU and publishes the record `fill` completes.
/// Fill only what was observed: every optional field left alone reads back as unavailable.
/// Returns whether this call wrote the record; a later fatal is counted instead.
pub fn publish_fatal(cause: FatalCause, subsystem: SubsystemId, fill: impl FnOnce(&mut FatalRecord)) -> bool {
    let (Some(slot), Some(cpu)) = (slot(), super::percpu::core_id_checked()) else { return false };
    let Ok(claim) = slot.claim(cpu) else { return false };
    let mut record = FatalRecord::new(
        BOOT_ID.load(Ordering::Relaxed),
        EXEC_GENERATION.load(Ordering::Relaxed),
        time::monotonic_ns(),
        cpu,
        cause,
        subsystem,
    );
    fill(&mut record);
    claim.publish(&record);
    true
}

/// This boot's id, as its flight header and crash slot name it.
pub fn boot_id() -> u64 {
    BOOT_ID.load(Ordering::Relaxed)
}

pub fn exec_generation() -> u64 {
    EXEC_GENERATION.load(Ordering::Relaxed)
}

/// The previous boot's complete fatal record, when it left one in RAM.
pub fn previous_fatal() -> Option<RamFatal> {
    // SAFETY: SET is published after the only write.
    PREVIOUS_SET.load(Ordering::Acquire).then(|| unsafe { *PREVIOUS.0.get() }).flatten()
}

/// The record this boot's first fatal path published, if one finished.
pub fn this_boot_record() -> Option<FatalRecord> {
    slot().and_then(|s| s.record())
}

/// Notes an event in this core's ring without waiting: a collision with a nested writer drops
/// it and counts it as lost. A fatal or watchdog event is followed by the core's last measured
/// clock: noting every measurement would push the boot's milestones out of the ring.
pub fn note(event: Event, detail: u32, arg0: u64, arg1: u64) {
    let core = super::percpu::core_id_checked().unwrap_or(0) as usize;
    let ring = &RING[core % RINGS];
    let now = time::monotonic_ns();
    let _ = ring.push(event.on(core, now, detail, arg0, arg1));
    if matches!(event, Event::Fatal | Event::Watchdog) {
        if let Some(clock) = super::cpu_power::last_clock(core) {
            let _ = ring.push(Event::Clock.on(core, now, clock.mhz, clock.aperf, clock.mperf));
        }
    }
}

/// Copies every core's ring into a crash slot image.
pub fn write_rings(b: &mut SlotBuilder<'_>) {
    for ring in &RING {
        if !b.push_ring(RING_SLOTS as u32, |out| ring.write_image(out)) {
            break;
        }
    }
}

/// A copy of this boot's region, read the way the next boot will read it.
#[cfg(feature = "selftest")]
pub fn read_back() -> Option<Result<makepad_os_core::flight_format::RegionReport, FormatError>> {
    let base = REGION.load(Ordering::Acquire);
    if base.is_null() {
        return None;
    }
    let mut copy = alloc::vec![0u8; LAYOUT.len()];
    // SAFETY: the region `init` formatted; no fatal path writes it while the self-tests pass.
    unsafe { core::ptr::copy_nonoverlapping(base, copy.as_mut_ptr(), copy.len()) };
    Some(read_region(&copy))
}
