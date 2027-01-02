//! The self-test of the FPU state of threads and of its hand-over to the next kernel. Like the
//! rest of the kernel it holds no vector instruction: patterns go into the registers and come
//! back through `fpu_restore` and `fpu_save`.

use super::*;
use crate::arch::x86_64::context::{fpu_restore, fpu_save, read_xcr0, xcr0, FpuState, DIRTY_HANDOVERS};
use crate::arch::x86_64::{cpuid, read_cr4, CR4_OSXSAVE};

const THREADS_PER_CORE: usize = 2;
/// How often the threads of a core must take over from each other.
const TURNS: u32 = 8;
const LIMIT_NS: u64 = 5_000_000_000;

/// The thread that ran last on a core (its number + 1), and how often that changed.
static LAST: [AtomicU32; MAX_CPUS] = [const { AtomicU32::new(0) }; MAX_CPUS];
static SWITCHES: [AtomicU32; MAX_CPUS] = [const { AtomicU32::new(0) }; MAX_CPUS];
/// The first corrupted register byte, as thread << 16 | byte + 1.
static CORRUPT: AtomicU32 = AtomicU32::new(0);
/// Cores whose `CR4.OSXSAVE` or `XCR0` is not what the boot core chose.
static WRONG_CONTROL: AtomicU64 = AtomicU64::new(0);

fn pattern(thread: usize) -> FpuState {
    FpuState::with_vectors(|i| (i as u8).wrapping_mul(7) ^ (i >> 8) as u8 ^ (thread as u8 + 1).wrapping_mul(0x1D))
}

/// Keeps its own pattern in the vector registers and never yields: only the timer takes the
/// core away from it.
fn hold_pattern(thread: usize) {
    let core = thread / THREADS_PER_CORE;
    let osxsave = read_cr4() & CR4_OSXSAVE != 0;
    // SAFETY: XCR0 is read only with CR4.OSXSAVE set, which no thread changes.
    if osxsave != (xcr0() != 0) || (osxsave && unsafe { read_xcr0() } != u64::from(xcr0())) {
        WRONG_CONTROL.fetch_or(1 << core, Ordering::Relaxed);
    }
    let want = pattern(thread);
    let mut got = FpuState::INIT;
    let start = monotonic_ns();
    // SAFETY: valid states. This thread's code uses no vector register itself.
    unsafe { fpu_restore(&want) };
    while SWITCHES[core].load(Ordering::Relaxed) < TURNS && monotonic_ns() - start < LIMIT_NS {
        let me = thread as u32 + 1;
        let last = LAST[core].swap(me, Ordering::Relaxed);
        if last != me && last != 0 {
            SWITCHES[core].fetch_add(1, Ordering::Relaxed);
        }
        // SAFETY: as above.
        unsafe { fpu_save(&mut got) };
        if let Some(byte) = got.vector_mismatch(&want) {
            let _ = CORRUPT.compare_exchange(0, (thread as u32) << 16 | (byte as u32 + 1), Ordering::Relaxed, Ordering::Relaxed);
            return;
        }
    }
}

pub(super) fn xstate_switch_and_handover_ok(bi: &BootInfo) -> TestResult {
    let xcr0 = xcr0();
    let size = if xcr0 != 0 { cpuid(0xD, 0).1 as usize } else { 512 };
    kprintln!("[xstate] epoch {}: XCR0 {:#x}, {} bytes per thread", bi.boot_epoch, xcr0, size);
    check!(size <= core::mem::size_of::<FpuState>(), "the CPU saves {} bytes", size);
    let dirty = DIRTY_HANDOVERS.load(Ordering::Relaxed);
    check!(bi.boot_flags & BOOT_FLAG_KEXEC == 0 || dirty == 0, "{} cores came through the kexec with XSAVE state on", dirty);

    let cores = percpu::cpu_count() as usize;
    let mut threads = Vec::new();
    for thread in 0..cores * THREADS_PER_CORE {
        let core = thread / THREADS_PER_CORE;
        threads.push(sched::spawn(hold_pattern, thread, Some(core as u32)).ok_or_else(|| Reason::new(format_args!("no thread on core {}", core)))?);
    }
    for thread in threads {
        thread.join();
    }
    let corrupt = CORRUPT.load(Ordering::Relaxed);
    check!(corrupt == 0, "thread {} lost vector byte {} across a switch", corrupt >> 16, (corrupt & 0xFFFF) - 1);
    let wrong = WRONG_CONTROL.load(Ordering::Relaxed);
    check!(wrong == 0, "cores {:#x} differ from the boot core in OSXSAVE or XCR0", wrong);
    for (core, switches) in SWITCHES[..cores].iter().enumerate() {
        let switches = switches.load(Ordering::Relaxed);
        check!(switches >= TURNS, "core {} switched only {} times", core, switches);
    }
    Ok(())
}
