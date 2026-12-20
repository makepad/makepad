//! Boot-to-first-frame measurements. Mark publication never allocates or prints.
use super::{boot_store, sched_arm64, store_mmap, timer, Arm64};
use core::{fmt, sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering}};
use makepad_os_core::{boot_splash::SplashTrace, store::STORE_BLOCK_SIZE, sync::IrqSpinLock};

#[derive(Clone, Copy)]
struct TimedMark {
    name: &'static str,
    ns: u64,
    cpu: u32,
}

#[cfg(not(feature = "board-apple"))]
pub(super) enum Mark { SdProbeDone, UsbWaitDone }

#[cfg(not(feature = "board-apple"))]
impl From<Mark> for &'static str {
    fn from(mark: Mark) -> Self {
        match mark { Mark::SdProbeDone => "sd_probe_done", Mark::UsbWaitDone => "usb_wait_done" }
    }
}

static MARKS: IrqSpinLock<[Option<TimedMark>; 64], Arm64> = IrqSpinLock::new([None; 64]);
/// The boot splash bar's steps, in milliseconds since boot.
static SPLASH: SplashTrace<32> = SplashTrace::new();
static MARK_COUNT: AtomicUsize = AtomicUsize::new(0);
static DUMPED: AtomicBool = AtomicBool::new(false);
static DEFERRED: AtomicBool = AtomicBool::new(false);

pub(super) fn collecting() -> bool { !DUMPED.load(Ordering::Relaxed) }

pub(super) fn mark(name: impl Into<&'static str>) {
    mark_at(name, timer::monotonic_ns());
}

pub(super) fn mark_at(name: impl Into<&'static str>, ns: u64) {
    if !collecting() { return; }
    let mut marks = MARKS.lock();
    let index = MARK_COUNT.fetch_add(1, Ordering::Relaxed);
    if let Some(slot) = marks.get_mut(index) {
        *slot = Some(TimedMark { name: name.into(), ns, cpu: sched_arm64::thread_current_cpu() });
    }
}

/// The boot splash bar reached `permille`; its drawer serializes the calls.
#[cfg(not(feature = "board-apple"))]
pub(super) fn splash(permille: u16) {
    if collecting() { SPLASH.record(permille, timer::monotonic_ns() / 1_000_000); }
}

struct Counter {
    count: AtomicU64,
    bytes: AtomicU64,
    ns: AtomicU64,
}

impl Counter {
    const fn new() -> Self {
        Self { count: AtomicU64::new(0), bytes: AtomicU64::new(0), ns: AtomicU64::new(0) }
    }
    fn add(&self, bytes: usize, ns: u64) {
        self.bytes.fetch_add(bytes as u64, Ordering::Relaxed);
        self.ns.fetch_add(ns, Ordering::Relaxed);
        self.count.fetch_add(1, Ordering::Relaxed);
    }
    fn snapshot(&self) -> Sample {
        Sample { count: self.count.load(Ordering::Relaxed), bytes: self.bytes.load(Ordering::Relaxed),
            ns: self.ns.load(Ordering::Relaxed) }
    }
}

struct Sample { count: u64, bytes: u64, ns: u64 }

impl fmt::Display for Sample {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}({}B,{}ns)", self.count, self.bytes, self.ns)
    }
}

struct SdSample(Sample);
impl fmt::Display for SdSample {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = &self.0;
        write!(f, "{}({}B,{}us avg)", s.count, s.bytes, s.ns.checked_div(s.count).unwrap_or(0) / 1000)
    }
}

static SD: [Counter; 4] = [const { Counter::new() }; 4];
static PAL: [Counter; 7] = [const { Counter::new() }; 7];
static ELF: Counter = Counter::new();

pub(super) fn record_elf_fill(blocks: usize, bytes: usize, ns: u64) {
    if !collecting() { return; }
    ELF.count.fetch_add(blocks as u64, Ordering::Relaxed);
    ELF.bytes.fetch_add(bytes as u64, Ordering::Relaxed);
    ELF.ns.fetch_add(ns, Ordering::Relaxed);
}

pub(super) enum PalOp { GetStat, GetData, List, KvOpen, KvReadRange, Put, Delete }

#[cfg(not(feature = "board-apple"))]
pub(super) fn record_sd_read(bytes: usize, ns: u64) {
    if !collecting() { return; }
    let i = match bytes { 0..=4096 => 0, 4097..=65536 => 1, 65537..=524288 => 2, _ => 3 };
    SD[i].add(bytes, ns);
}

pub(super) fn record_pal(op: PalOp, bytes: usize, ns: u64) {
    if collecting() { PAL[op as usize].add(bytes, ns); }
}

pub(super) fn measure_read(op: PalOp, cap: usize, call: impl FnOnce() -> i64) -> i64 {
    if !collecting() { return call(); }
    let start = timer::monotonic_ns();
    let result = call();
    // A positive return above cap reports the required length without copying it.
    let bytes = usize::try_from(result).ok().filter(|&n| n <= cap).unwrap_or(0);
    record_pal(op, bytes, timer::monotonic_ns().saturating_sub(start));
    result
}

pub(super) fn measure_status(op: PalOp, bytes: usize, call: impl FnOnce() -> i32) -> i32 {
    if !collecting() { return call(); }
    let start = timer::monotonic_ns();
    let result = call();
    record_pal(op, if result == 0 { bytes } else { 0 }, timer::monotonic_ns().saturating_sub(start));
    result
}

pub(super) fn dump_at_first_frame() {
    if DUMPED.swap(true, Ordering::AcqRel) { return; }
    // The health notification also accepts RT callers. Keep printing, snapshot
    // allocation and the cache mutex on an ordinary kernel thread in that case.
    if sched_arm64::thread_is_rt() != 0 {
        DEFERRED.store(true, Ordering::Release);
        return;
    }
    dump();
}

#[cfg(not(feature = "board-apple"))]
pub(super) fn finish_deferred_dump() {
    if DEFERRED.load(Ordering::Acquire) && sched_arm64::thread_is_rt() == 0
        && sched_arm64::held_sleep_locks() == 0 && DEFERRED.swap(false, Ordering::AcqRel) {
        dump();
    }
}

fn dump() {
    let marks = *MARKS.lock();
    for m in marks.iter().flatten() {
        kprintln!("[boot-prof] marks: {} {}.{:03}ms core={} {}", m.name,
            m.ns / 1_000_000, (m.ns / 1000) % 1000, m.cpu & 0xffff, if m.cpu >> 16 != 0 { "big" } else { "little" });
    }
    let extra = MARK_COUNT.load(Ordering::Relaxed).saturating_sub(marks.len());
    if extra != 0 { kprintln!("[boot-prof] marks: {} beyond mark capacity", extra); }
    kprintln!("[boot-prof] splash: {}", SPLASH);
    let elf = ELF.snapshot();
    kprintln!("[boot-prof] elf-demand: blocks={} stored_bytes={} service_us={}", elf.count, elf.bytes, elf.ns / 1000);
    let sd = SD.each_ref().map(|c| SdSample(c.snapshot()));
    let bytes: u64 = sd.iter().map(|s| s.0.bytes).sum();
    kprintln!("[boot-prof] sd-reads: <=4K={} <=64K={} <=512K={} >512K={} total_MiB={}.{:03}",
        sd[0], sd[1], sd[2], sd[3], bytes >> 20, ((bytes % (1 << 20)) * 1000) >> 20);
    let [stat, get, list, open, read, put, del] = PAL.each_ref().map(Counter::snapshot);
    kprintln!("[boot-prof] pal-store: stat={} get={} list={} kv_open={} kv_read={} put={} del={}",
        stat, get, list, open, read, put, del);
    if let Some(s) = boot_store::try_cache_stats() {
        kprintln!("[boot-prof] block-cache: hits={} misses={} bypass={} capacity_KiB={}",
            s.hits, s.misses, s.bypass_reads, s.capacity_blocks * (STORE_BLOCK_SIZE / 1024));
    } else {
        kprintln!("[boot-prof] block-cache: unavailable");
    }
    store_mmap::dump_stats_at_first_frame();
}
