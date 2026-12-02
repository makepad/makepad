use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
/// a lazy compile began (a thread called a slot without code)
pub const LAZY: usize = 0;
/// a speculative build's back end began
pub const SPEC: usize = 1;
/// an O3 queue push: + its reason (Q_*)
pub const PUSH: usize = 2;
/// O3 code installed
pub const O3: usize = 7;
/// an O2 or verified-O1 build finished (background: counted, but it does not restart the quiet)
pub const O2: usize = 8;
const KINDS: usize = 9;
const NAMES: [&str; KINDS] = ["lazy", "spec", "push calls", "push loop", "push retier", "push marked", "push profiled", "O3 installed", "O2 built (no restart)"];
const SECS: usize = 128;
static AT: [[AtomicU32; KINDS]; SECS] = [const { [const { AtomicU32::new(0) }; KINDS] }; SECS];
/// every event so far that restarts the quiet (the latch compares it tick to tick)
static ACTIVITY: AtomicU64 = AtomicU64::new(0);
/// the first settle (ms since start; 0: not yet), the longest quiet stretch before it (ms) and
/// where that stretch ended (ms since start)
pub(super) static SETTLED_AT: AtomicU64 = AtomicU64::new(0);
pub(super) static QUIET_MS: AtomicU64 = AtomicU64::new(0);
pub(super) static QUIET_AT: AtomicU64 = AtomicU64::new(0);
/// the last event that restarted the quiet (ms since start): a run that ends before 3 s of
/// quiet would have settled 3 s after it
static LAST_AT: AtomicU64 = AtomicU64::new(0);

pub fn note(kind: usize) {
    count(kind);
    touch();
}

/// Counted for the report only: the quiet goes on.
pub fn count(kind: usize) {
    let s = (crate::clock::ms_since_start() / 1000.0) as usize;
    AT[s.min(SECS - 1)][kind].fetch_add(1, Ordering::Relaxed);
}

/// The end of a compile noted at its start: the quiet restarts, nothing new is counted.
pub fn touch() {
    ACTIVITY.fetch_add(1, Ordering::Relaxed);
    LAST_AT.store(crate::clock::ms_since_start() as u64, Ordering::Relaxed);
}

pub fn activity() -> u64 {
    ACTIVITY.load(Ordering::Relaxed)
}

/// One line: when the JIT first settled (or that it did not, with its longest quiet stretch), then per
/// 5 s of the run the latch's events by kind.
pub fn report() -> String {
    let settled = SETTLED_AT.load(Ordering::Relaxed);
    let head = if settled > 0 {
        format!("settled at t={settled} ms")
    } else {
        format!("not settled at t={:.0} ms: longest quiet {} ms (ended t={} ms; 3000 settle)", crate::clock::ms_since_start(), QUIET_MS.load(Ordering::Relaxed), QUIET_AT.load(Ordering::Relaxed))
    };
    let head = format!("{head}, last restart at t={} ms", LAST_AT.load(Ordering::Relaxed));
    let mut windows = Vec::new();
    for w in 0..SECS.div_ceil(5) {
        let mut n = [0u64; KINDS];
        for s in w * 5..(w * 5 + 5).min(SECS) {
            for (k, c) in AT[s].iter().enumerate() {
                n[k] += c.load(Ordering::Relaxed) as u64;
            }
        }
        if n.iter().any(|&c| c > 0) {
            let parts: Vec<String> = n.iter().enumerate().filter(|(_, &c)| c > 0).map(|(k, c)| format!("{} {c}", NAMES[k])).collect();
            windows.push(format!("{}-{} s: {}", w * 5, w * 5 + 5, parts.join(", ")));
        }
    }
    format!("relax: the JIT {head}; what restarted its quiet, per 5 s: {}", windows.join("; "))
}

/// What this module holds of a run, as a fresh process has it (`run_end`). Nothing of the run is left that could see it.
pub(crate) unsafe fn reset_statics() {
    use relax_session::reset_static as reset;
    reset(&AT, [const { [const { AtomicU32::new(0) }; KINDS] }; SECS]);
    reset(&SETTLED_AT, AtomicU64::new(0));
    reset(&QUIET_MS, AtomicU64::new(0));
    reset(&QUIET_AT, AtomicU64::new(0));
    reset(&LAST_AT, AtomicU64::new(0));
}
