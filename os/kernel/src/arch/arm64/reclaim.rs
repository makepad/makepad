//! Clean file pages given back when no frame is free. A `StoreFile` page is read-only and comes
//! back through `store_mmap::fill`, so dropping one costs a read, not a write. Runs only on a
//! failed allocation, on the thread that needs the frame, with `REGIONS` taken per slice.
//!
//! Lock order: `REGIONS -> STATE -> {PINS, mmu::LOCK} -> BUDDY`.

use super::pal_arm64::{self, Kind, PageOwner, Region};
use super::{apple_mmu, mm_heap, store_mmap, timer};
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use makepad_os_core::reclaim::{self, Clock, Ghosts, Retry, Slice, Thrash, Watermarks, Window, SLICE_LEAVES};
use makepad_os_core::sync::IrqSpinLock;

const PAGE: u64 = store_mmap::PAGE;
const WINDOW: u64 = SLICE_LEAVES * PAGE;

struct State {
    clock: Clock,
    thrash: Thrash,
    ghosts: Ghosts<4096>,
}

static STATE: IrqSpinLock<State, super::Arm64> =
    IrqSpinLock::new(State { clock: Clock::new(), thrash: Thrash::new(), ghosts: Ghosts::new() });
static EVICTED: AtomicU64 = AtomicU64::new(0);
static REFAULTED: AtomicU64 = AtomicU64::new(0);
/// Hard-RT threads that exist or are being made. A synchronous fault stops such a thread, so no
/// page is evicted or aged meanwhile.
static RT_THREADS: AtomicU32 = AtomicU32::new(0);

/// `(evicted, refaulted)` clean file pages since boot.
pub(super) fn counts() -> (u64, u64) {
    (EVICTED.load(Ordering::Relaxed), REFAULTED.load(Ordering::Relaxed))
}

/// The first window at or after `from` in the regions `eligible` picks.
fn next_window(regions: &[Region], eligible: &dyn Fn(&Region) -> bool, from: u64) -> Option<Window> {
    regions.iter().filter(|r| r.base + r.len > from && eligible(r))
        .filter_map(|r| Window::at(r.base, r.len, WINDOW, from)).min_by_key(|w| w.base)
}

fn slice(any: bool) -> Slice {
    let regions = pal_arm64::lock_regions();
    if rt_active() { return Slice::default(); }
    let mut state = STATE.lock();
    let State { clock, thrash, ghosts } = &mut *state;
    let (windows, step) = store_mmap::with_evictable(|eligible| {
        let windows = regions.iter().filter(|r| eligible(r)).map(|r| Window::count(r.base, r.len, WINDOW)).sum();
        (windows, clock.step(windows, any, |from| next_window(&regions, eligible, from)))
    });
    let mut evicted = 0;
    if let Some((w, r)) = step.evict.and_then(|w| Some((w, pal_arm64::find(&regions, w.base)?))) {
        apple_mmu::evict_range(w.base, w.len, any, |va, pa| {
            mm_heap::free_frames(pa, apple_mmu::PAGE_16K_ORDER);
            if let Some((pin, page)) = file_page(&r, va) { ghosts.evicted(pin, page); }
            evicted += 1;
        });
    }
    if let Some(w) = step.age { apple_mmu::age_range(w.base, w.len); }
    if evicted != 0 {
        PageOwner::StoreFile.freed(evicted);
        thrash.evicted(evicted);
        EVICTED.fetch_add(evicted, Ordering::Relaxed);
    }
    Slice { windows, evicted }
}

/// The pin and the page of its file that `va` shows.
fn file_page(r: &Region, va: u64) -> Option<(u64, u64)> {
    let Kind::StoreFile { pin, va_origin, file_origin, .. } = r.kind else { return None };
    Some((pin, (file_origin + (va - va_origin)) / PAGE))
}

/// `fill` mapped the page at `va` of `r`.
pub(super) fn note_filled(r: &Region, va: u64) {
    let Some((pin, page)) = file_page(r, va) else { return };
    let mut state = STATE.lock();
    if state.ghosts.read_in(pin, page) {
        state.thrash.refaulted(1);
        REFAULTED.fetch_add(1, Ordering::Relaxed);
    }
}

/// An ordinary allocation found no frame: evicts clean file pages and says whether to try it
/// again. Needs neither memory nor I/O and never waits for another thread. The caller holds no
/// lock that ranks with `REGIONS` or below.
pub(super) fn on_oom(retry: &mut Retry) -> bool {
    let marks = Watermarks::of(mm_heap::total_frame_count(), mm_heap::RESERVE_FRAMES);
    let evicted = reclaim::run(marks.oom_goal(mm_heap::free_frame_count()), slice);
    let free = Watermarks::admits(marks.reserve, mm_heap::free_frame_count(), 1);
    let thrashing = STATE.lock().thrash.thrashing();
    let again = retry.again(evicted, free, thrashing);
    log_run(evicted, thrashing);
    again
}

/// The first 16 runs and then every power-of-two one.
fn log_run(evicted: u64, thrashing: bool) {
    static RUNS: AtomicU64 = AtomicU64::new(0);
    let n = RUNS.fetch_add(1, Ordering::Relaxed) + 1;
    if n > 16 && !n.is_power_of_two() { return; }
    kprintln!("[mem] out of frames: evicted {evicted} clean file pages (run {n}{})", if thrashing { ", most come straight back" } else { "" });
}

/// An access-flag fault: the page is resident, and in use again.
pub(super) fn accessed(va: u64) {
    let _regions = pal_arm64::lock_regions();
    apple_mmu::mark_accessed(va & !(PAGE - 1), PAGE);
}

/// Every mapping whose pages are ever aged.
fn aged(r: &Region) -> bool { matches!(r.kind, Kind::Anon(_) | Kind::StoreFile { .. }) }

/// Runs `f` on each window of the aged mappings, `REGIONS` held for one at a time.
fn for_each_aged(mut f: impl FnMut(&Region, Window) -> bool) {
    let mut from = 0;
    loop {
        let regions = pal_arm64::lock_regions();
        let Some(w) = next_window(&regions, &aged, from) else { return };
        let Some(r) = pal_arm64::find(&regions, w.base) else { return };
        if !f(&r, w) { return; }
        from = w.base + w.len;
    }
}

/// Before a Hard-RT thread starts: suspends reclaim and makes every resident page accessible
/// without a fault again.
pub(super) fn rt_begins() {
    RT_THREADS.fetch_add(1, Ordering::AcqRel);
    for_each_aged(|_, w| { apple_mmu::mark_accessed(w.base, w.len); true });
}

/// Whether a Hard-RT thread exists or is being made.
pub(super) fn rt_active() -> bool { RT_THREADS.load(Ordering::Acquire) != 0 }

pub(super) fn rt_ended() { RT_THREADS.fetch_sub(1, Ordering::AcqRel); }

/// How often the idle sampler runs, in ns; 0: never.
static SAMPLE_NS: AtomicU64 = AtomicU64::new(0);

/// The boot argument `mkp_idle_sample=<seconds>` turns the sampler on. It is off otherwise: each
/// round makes the next access to every resident page fault once.
pub(super) fn configure(bootargs: &str) {
    let secs = bootargs.split_ascii_whitespace().find_map(|a| a.strip_prefix("mkp_idle_sample=")?.parse::<u64>().ok());
    SAMPLE_NS.store(secs.unwrap_or(0).saturating_mul(1_000_000_000), Ordering::Relaxed);
}

/// Logs how much of the anonymous and file memory was not accessed since the last round.
pub(super) fn sample_idle(now: u64) {
    static LAST: AtomicU64 = AtomicU64::new(0);
    let every = SAMPLE_NS.load(Ordering::Relaxed);
    let last = LAST.load(Ordering::Relaxed);
    if every == 0 || now.saturating_sub(last) < every
        || LAST.compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed).is_err() { return; }
    let (mut anon, mut file) = ((0, 0), (0, 0));
    for_each_aged(|r, w| {
        if rt_active() { return false; }
        let (resident, idle) = apple_mmu::age_range(w.base, w.len);
        let sum = if matches!(r.kind, Kind::Anon(_)) { &mut anon } else { &mut file };
        sum.0 += resident;
        sum.1 += idle;
        true
    });
    const KIB: u64 = PAGE >> 10;
    kprintln!("[mem] idle for {} s: anon={} of {} KiB, store_file={} of {} KiB ({} us)", now.saturating_sub(last) / 1_000_000_000,
        anon.1 * KIB, anon.0 * KIB, file.1 * KIB, file.0 * KIB, timer::monotonic_ns().saturating_sub(now) / 1000);
}
