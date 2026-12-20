//! Names the code app-main runs when it stops finishing UI turns.
//!
//! Once app-main has finished a turn, a background thread looks once a second. When no turn has
//! finished for `STALL_NS` and app-main kept a core busy meanwhile (a spin, not an idle wait for
//! input), it samples app-main's registers with a real-time signal, walks its frame records and
//! logs the frames as the JIT names them: once per stall.

use crate::{perf_telemetry, KernelPalTable};
use makepad_os_core::abi::PalThreadStat;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::OnceLock;
use std::time::Duration;

const STALL_NS: u64 = 5_000_000_000;
/// The share of the last second app-main must have run to count as stuck, not waiting.
const BUSY_PERCENT: u64 = 70;
const DEPTH: usize = 24;
/// Offsets in std_shim's glibc-layout AArch64 `ucontext_t`: x29, sp and pc of `uc_mcontext`.
const UC_FP: usize = 176 + 8 + 29 * 8;
const UC_SP: usize = 432;
const UC_PC: usize = 440;

/// glibc's `struct sigaction`, as std_shim takes it.
#[repr(C)]
struct SigAction {
    handler: usize,
    mask: [u64; 16],
    flags: i32,
    pad: i32,
    restorer: usize,
}

const SA_SIGINFO: i32 = 4;

extern "C" {
    fn sigaction(signal: i32, new: *const SigAction, old: *mut SigAction) -> i32;
    fn pthread_kill(thread: u64, signal: i32) -> i32;
    fn pthread_self() -> u64;
    fn __libc_current_sigrtmin() -> i32;
    fn __libc_current_sigrtmax() -> i32;
}

struct AppMain {
    pal: &'static KernelPalTable,
    tid: u64,
    /// Just below app-main's first frame: frame records end there.
    stack_top: u64,
    signal: i32,
}

static APP_MAIN: OnceLock<AppMain> = OnceLock::new();
static SAMPLE: [AtomicU64; DEPTH] = [const { AtomicU64::new(0) }; DEPTH];
static SAMPLE_LEN: AtomicUsize = AtomicUsize::new(0);
static STACK_TOP: AtomicU64 = AtomicU64::new(0);

/// Called first thing on app-main: claims the highest free real-time signal for samples and
/// starts the watch. Without a free signal there is no watch.
pub fn watch_this_thread(pal: &'static KernelPalTable) {
    let marker = 0u8;
    let stack_top = &marker as *const u8 as u64;
    // SAFETY: plain C calls into std_shim; `old` and `new` live across them.
    let signal = unsafe {
        let mut old = SigAction { handler: 0, mask: [0; 16], flags: 0, pad: 0, restorer: 0 };
        let new = SigAction { handler: on_sample as *const () as usize, mask: [0; 16], flags: SA_SIGINFO, pad: 0, restorer: 0 };
        (__libc_current_sigrtmin()..=__libc_current_sigrtmax()).rev()
            .find(|&s| sigaction(s, std::ptr::null(), &mut old) == 0 && old.handler == 0 && sigaction(s, &new, std::ptr::null_mut()) == 0)
    };
    let Some(signal) = signal else {
        eprintln!("[ui-watchdog] no free real-time signal: app-main stalls go unnamed");
        return;
    };
    STACK_TOP.store(stack_top, Ordering::Release);
    // SAFETY: a plain C call.
    let tid = unsafe { pthread_self() };
    if APP_MAIN.set(AppMain { pal, tid, stack_top, signal }).is_err() {
        return;
    }
    let spawned = std::thread::Builder::new().name("ui-watchdog".into()).stack_size(256 << 10).spawn(watch);
    if let Err(e) = spawned {
        eprintln!("[ui-watchdog] not started: {e}");
    }
}

/// Runs on app-main, inside std_shim's signal delivery: atomics and reads of its own stack only.
extern "C" fn on_sample(_signal: i32, _info: *mut u8, context: *mut u8) {
    // SAFETY: `context` is the ucontext std_shim built for this delivery.
    let (pc, mut fp, sp) = unsafe {
        ((context.add(UC_PC) as *const u64).read(), (context.add(UC_FP) as *const u64).read(), (context.add(UC_SP) as *const u64).read())
    };
    let top = STACK_TOP.load(Ordering::Acquire);
    SAMPLE[0].store(pc, Ordering::Relaxed);
    let mut n = 1;
    while n < DEPTH && fp >= sp && fp % 8 == 0 && fp.saturating_add(16) <= top {
        // SAFETY: `[fp, fp + 16)` lies between the sampled sp and the stack's top: live stack.
        let (next, ret) = unsafe { ((fp as *const u64).read(), ((fp + 8) as *const u64).read()) };
        if ret == 0 || next <= fp {
            break;
        }
        SAMPLE[n].store(ret, Ordering::Relaxed);
        n += 1;
        fp = next;
    }
    SAMPLE_LEN.store(n, Ordering::Release);
}

fn cpu_ns(pal: &'static KernelPalTable, tid: u64) -> Option<u64> {
    let mut threads = vec![PalThreadStat::default(); 128];
    let total = (pal.thread_list_stats)(threads.as_mut_ptr(), threads.len());
    threads.truncate(total.min(threads.len()));
    threads.iter().find(|t| t.tid == tid).map(|t| t.cpu_ns)
}

fn watch() {
    let Some(app) = APP_MAIN.get() else { return };
    let now = || (app.pal.monotonic_ns)();
    let (mut turns, mut since) = (perf_telemetry::ui_turns_done(), now());
    let mut busy_from: Option<u64> = None;
    let mut reported = false;
    loop {
        std::thread::sleep(Duration::from_secs(1));
        let done = perf_telemetry::ui_turns_done();
        if done != turns {
            (turns, since, busy_from, reported) = (done, now(), None, false);
            continue;
        }
        if done == 0 || reported || now().saturating_sub(since) < STALL_NS {
            continue;
        }
        let Some(cpu) = cpu_ns(app.pal, app.tid) else { return };
        // The first stalled look takes app-main's CPU time; the next tells whether it ran.
        let Some(before) = busy_from.replace(cpu) else { continue };
        if cpu.saturating_sub(before) * 100 < BUSY_PERCENT * 1_000_000_000 {
            continue;
        }
        reported = true;
        report(app, now().saturating_sub(since));
    }
}

fn report(app: &AppMain, stalled_ns: u64) {
    SAMPLE_LEN.store(0, Ordering::Release);
    // SAFETY: a plain C call; std_shim delivers the signal at app-main's next interrupt.
    let rc = unsafe { pthread_kill(app.tid, app.signal) };
    let mut n = 0;
    for _ in 0..50 {
        n = SAMPLE_LEN.load(Ordering::Acquire);
        if rc != 0 || n != 0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let secs = stalled_ns as f64 / 1e9;
    if n == 0 {
        eprintln!("[ui-hang] app-main finished no UI turn for {secs:.1} s while busy; its registers could not be sampled (rc {rc})");
        return;
    }
    let pcs: Vec<u64> = SAMPLE[..n].iter().map(|pc| pc.load(Ordering::Relaxed)).collect();
    let mut partial = Vec::new();
    let frames = relax_compiler::inspect::symbolise_within(&[pcs], &mut partial, 500);
    let mut text = format!("[ui-hang] app-main finished no UI turn for {secs:.1} s while busy (stack top {:#x}); it runs:", app.stack_top);
    for (i, f) in frames.iter().flatten().enumerate() {
        let slot = f.slot.map(|s| format!(" slot {s}")).unwrap_or_default();
        text.push_str(&format!("\n  #{i} {:#x} {} {}{slot} [{}]", f.pc, f.name, f.at, f.module));
    }
    for p in partial {
        text.push_str(&format!("\n  ({p})"));
    }
    eprintln!("{text}");
}
