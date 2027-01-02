//! The wait registry (makepad inspect, DESIGN.md §4): which thread waits for what, and who holds it.
//! Written only on blocking paths (a requester parking for the owner, a query latch, a program
//! futex wait), which cost a sleep anyway; read lock-free by the inspector, also while the waiting
//! threads and the owner are stuck. One fixed table, one row per thread that ever waited (claimed
//! on its first wait, released at thread exit).
//!
//! Threads are named by their pthread handle (`me()`, the id the owner and the query engine use);
//! the inspector maps handles to OS threads.

use std::cell::Cell;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::{AcqRel, Acquire, Relaxed, Release}};

/// What a thread waits for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum Kind {
    None = 0,
    /// a request to the owner thread (object: the request class)
    Owner,
    /// the owner itself, serving requests while it waits for `done` (object: what it waits for)
    Pump,
    /// a query another thread runs (object: the query's dep node)
    Query,
    /// a slot another thread builds (object: the slot, label: its fn, holder: the thread running
    /// the build)
    Build,
    /// a program futex wait (object: the futex address; label: mutex, condvar, read, write, park,
    /// once). Its holder is an address on the holder thread's stack (0: unknown), not a thread id.
    Futex,
    /// a program thread join
    Join,
    /// a CPU token of the budget (object and label: the class). No one thread holds it up:
    /// makepad_cpu_budget::tokens names who has them.
    Token,
    /// the app's check beside the program, which the first frame waits for (holder: the check's
    /// thread; label: what waits)
    Check,
}

pub const KIND_NAMES: [&str; 9] = ["none", "owner", "pump", "query", "build", "futex", "join", "token", "check"];

const ROWS: usize = 1024;
const _: () = assert!(ROWS.is_power_of_two());

struct Row {
    /// the waiting thread's handle (0: free row)
    thread: AtomicU64,
    /// Kind (low byte) and a sequence number (the rest): a reader sees a consistent record when the
    /// word is equal before and after it read the fields
    state: AtomicU64,
    object: AtomicU64,
    holder: AtomicU64,
    since_ns: AtomicU64,
    /// a static label (pointer, length): the class, the query's name
    label: AtomicUsize,
    label_len: AtomicUsize,
    /// the thread is one of the JIT's own (`mark_jit_thread`)
    jit: AtomicBool,
}

static TABLE: [Row; ROWS] = [const {
    Row {
        thread: AtomicU64::new(0),
        state: AtomicU64::new(0),
        object: AtomicU64::new(0),
        holder: AtomicU64::new(0),
        since_ns: AtomicU64::new(0),
        label: AtomicUsize::new(0),
        label_len: AtomicUsize::new(0),
        jit: AtomicBool::new(false),
    }
}; ROWS];

/// The current thread's id as the registry names it.
#[cfg(unix)]
pub fn me() -> u64 {
    extern "C" {
        fn pthread_self() -> usize;
    }
    unsafe { pthread_self() as u64 }
}

#[cfg(windows)]
pub fn me() -> u64 {
    unsafe { relax_session::win32::GetCurrentThreadId() as u64 }
}

struct Mine(Cell<usize>);

impl Drop for Mine {
    fn drop(&mut self) {
        let i = self.0.get();
        if i < ROWS {
            TABLE[i].state.store(0, Release);
            TABLE[i].jit.store(false, Release);
            TABLE[i].thread.store(0, Release);
        }
    }
}

thread_local! {
    static MINE: Mine = const { Mine(Cell::new(usize::MAX)) };
    static JIT_THREAD: Cell<bool> = const { Cell::new(false) };
}

/// The calling thread is one of the JIT's own: a drain or section worker of its pool, or the owner.
/// It never waits for a token of the app's CPU budget: one that does is counted at the boundary
/// (`jit_token_waits`). Claims and marks its row, so the inspector tells the JIT's threads from the
/// program's.
pub fn mark_jit_thread() {
    let _ = JIT_THREAD.try_with(|m| m.set(true));
    if let Some(r) = row() {
        r.jit.store(true, Release);
    }
}

/// The calling thread is one of the JIT's own (`mark_jit_thread`).
pub fn is_jit_thread() -> bool {
    JIT_THREAD.try_with(Cell::get).unwrap_or(false)
}

/// The boundary between the app's pool and the JIT's: waits for a token of the app's CPU budget on
/// the JIT's own threads (each park of one: a drain refused its pick, a section task held in
/// admission, a job parked at a checkpoint or for its readmission, the owner admitted into the app's
/// pool). With the JIT outside the budget this stays 0; any other number is a wait between the pools.
static JIT_TOKEN_WAITS: AtomicU64 = AtomicU64::new(0);

/// A JIT thread waits for a token of the app's CPU budget (see `JIT_TOKEN_WAITS`).
pub fn count_jit_token_wait() {
    JIT_TOKEN_WAITS.fetch_add(1, Relaxed);
}

/// The waits for a token of the app's CPU budget on the JIT's own threads so far.
pub fn jit_token_waits() -> u64 {
    JIT_TOKEN_WAITS.load(Relaxed)
}

/// What this module holds of a run, as a fresh process has it (`run_end`): the next run in place
/// counts its own boundary.
pub(crate) unsafe fn reset_statics() {
    relax_session::reset_static(&JIT_TOKEN_WAITS, AtomicU64::new(0));
}

/// Where a thread's search for a free row starts. Handles that are pointers lie a stack apart, so
/// the page number tells them apart, and the product's high bits are the ones all of it reaches.
/// Handles that count up (`counted`: MakepadOS's, from 1 and never used again) all start at the first
/// row, so the table's committed pages follow the threads alive, not the threads ever started.
fn start_row(thread: u64, counted: bool) -> usize {
    if counted { return 0; }
    ((thread >> 12).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> (u64::BITS - ROWS.ilog2())) as usize
}

fn row() -> Option<&'static Row> {
    let i = MINE.try_with(|m| {
        if m.0.get() == usize::MAX {
            let t = me();
            let start = start_row(t, cfg!(makepad_os));
            for k in 0..ROWS {
                let j = (start + k) % ROWS;
                if TABLE[j].thread.load(Relaxed) == 0
                    && TABLE[j].thread.compare_exchange(0, t, AcqRel, Relaxed).is_ok()
                {
                    m.0.set(j);
                    break;
                }
            }
        }
        m.0.get()
    });
    match i {
        Ok(i) if i < ROWS => Some(&TABLE[i]),
        _ => None,
    }
}

/// makepad inspect's timeline: called at each wait's start (`true`, label, kind name, object) and
/// end (`false`) while set (one relaxed load per wait otherwise).
pub static TRACE: AtomicUsize = AtomicUsize::new(0);
type TraceFn = fn(bool, &'static str, &'static str, u64);

#[inline]
fn trace(begin: bool, kind: Kind, label: &'static str, object: u64) {
    let h = TRACE.load(Relaxed);
    if h != 0 {
        let f: TraceFn = unsafe { std::mem::transmute(h) };
        f(begin, KIND_NAMES[kind as usize], label, object);
    }
}

/// While alive, this thread is recorded as waiting; dropping it restores the wait it was nested in
/// (the owner pumping inside a wait serves requests that wait again).
pub struct Guard {
    prev: Option<(u64, u64, u64, u64, usize, usize)>,
    /// the timeline saw its begin (`running` is no wait: neither its begin nor its end is traced)
    traced: bool,
}

fn saved(r: &Row) -> Option<(u64, u64, u64, u64, usize, usize)> {
    Some((r.state.load(Relaxed), r.object.load(Relaxed), r.holder.load(Relaxed), r.since_ns.load(Relaxed), r.label.load(Relaxed), r.label_len.load(Relaxed)))
}

/// Records that this thread waits for `object` of `kind`, held by thread `holder` (0: unknown).
#[inline]
pub fn begin(kind: Kind, object: u64, holder: u64, label: &'static str) -> Guard {
    let Some(r) = row() else { return Guard { prev: None, traced: false } };
    let prev = saved(r);
    write(r, kind as u64, object, holder, crate::clock::wall_ns(), label.as_ptr() as usize, label.len());
    trace(true, kind, label, object);
    Guard { prev, traced: true }
}

/// While alive, this thread waits for nothing; dropping it restores the wait it runs inside. The
/// owner serving a request inside a wait of its own (a pump) runs meanwhile: its row named the
/// pump's thread while it served that very thread's request, and the cycle detector read the two as
/// a deadlock whenever a service outlasted its two looks.
pub fn running() -> Guard {
    let Some(r) = row() else { return Guard { prev: None, traced: false } };
    let prev = saved(r);
    write(r, Kind::None as u64, 0, 0, 0, 0, 0);
    Guard { prev, traced: false }
}

fn write(r: &Row, kind: u64, object: u64, holder: u64, since: u64, label: usize, label_len: usize) {
    // odd sequence while writing: readers retry
    let seq = (r.state.load(Relaxed) >> 8) + 1;
    r.state.store((seq << 8) | 0xff, Release);
    r.object.store(object, Relaxed);
    r.holder.store(holder, Relaxed);
    r.since_ns.store(since, Relaxed);
    r.label.store(label, Relaxed);
    r.label_len.store(label_len, Relaxed);
    r.state.store(((seq + 1) << 8) | (kind & 0xff), Release);
}

impl Drop for Guard {
    #[inline]
    fn drop(&mut self) {
        let (Some((s, o, h, t, l, n)), Some(r)) = (self.prev, row()) else { return };
        if self.traced {
            trace(false, Kind::None, "", 0);
        }
        write(r, s & 0xff, o, h, t, l, n);
    }
}

/// What a wait for a CPU token runs (makepad_cpu_budget::set_wait_hook).
pub extern "C" fn token_wait(class: u8) {
    const CLASSES: [&str; 3] = ["interactive", "visible", "background"];
    if is_jit_thread() {
        count_jit_token_wait();
    }
    let _w = begin(Kind::Token, class as u64, 0, CLASSES[class as usize]);
    makepad_cpu_budget::park();
}

/// Starts a wait with no guard (program futex waits enter and leave through two C calls).
pub fn enter(kind: Kind, object: u64, holder: u64, label: &'static str) {
    if let Some(r) = row() {
        write(r, kind as u64, object, holder, crate::clock::wall_ns(), label.as_ptr() as usize, label.len());
        trace(true, kind, label, object);
    }
}

pub fn leave() {
    if let Some(r) = row() {
        trace(false, Kind::None, "", 0);
        write(r, 0, 0, 0, 0, 0, 0);
    }
}

/// Every thread that has a row (waited at least once, or registered).
pub fn threads() -> Vec<u64> {
    TABLE.iter().map(|r| r.thread.load(Acquire)).filter(|&t| t != 0).collect()
}

/// Claims this thread's row now (long-lived threads others wait for: the owner).
pub fn register() {
    let _ = row();
}

/// One thread's current wait.
#[derive(Clone, Debug)]
pub struct Wait {
    pub thread: u64,
    pub kind: Kind,
    pub object: u64,
    pub holder: u64,
    pub since_ns: u64,
    pub label: &'static str,
    /// the waiting thread is one of the JIT's own (`mark_jit_thread`)
    pub jit: bool,
}

/// Every thread's current wait (consistent per row; lock-free).
pub fn snapshot() -> Vec<Wait> {
    TABLE.iter().filter_map(read).collect()
}

/// `thread`'s current wait (None: it waits for nothing the registry knows, or has no row).
pub fn of(thread: u64) -> Option<Wait> {
    TABLE.iter().find(|r| r.thread.load(Acquire) == thread).and_then(read)
}

/// A row's wait, read consistently (None: no wait, or a writer kept it busy).
fn read(r: &Row) -> Option<Wait> {
    let thread = r.thread.load(Acquire);
    if thread == 0 {
        return None;
    }
    for _ in 0..8 {
        let s0 = r.state.load(Acquire);
        if s0 & 0xff == 0xff {
            std::hint::spin_loop();
            continue;
        }
        let (object, holder, since_ns) = (r.object.load(Relaxed), r.holder.load(Relaxed), r.since_ns.load(Relaxed));
        let (l, n) = (r.label.load(Relaxed), r.label_len.load(Relaxed));
        let jit = r.jit.load(Relaxed);
        if r.state.load(Acquire) != s0 {
            continue;
        }
        let kind = match s0 & 0xff {
            1 => Kind::Owner,
            2 => Kind::Pump,
            3 => Kind::Query,
            4 => Kind::Build,
            5 => Kind::Futex,
            6 => Kind::Join,
            7 => Kind::Token,
            8 => Kind::Check,
            _ => return None,
        };
        // labels are 'static strs written whole before the state word
        let label = if l == 0 { "" } else { unsafe { std::str::from_utf8_unchecked(std::slice::from_raw_parts(l as *const u8, n)) } };
        return Some(Wait { thread, kind, object, holder, since_ns, label, jit });
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_spread_pointer_handles_and_pack_counted_ones() {
        // the distances between thread handles with 2 MB and 8 MB stacks (Linux) and 512 KB (macOS)
        for stack in [0x20_0000, 0x20_1000, 0x80_1000, 0x8_c000] {
            let starts: std::collections::HashSet<usize> = (0..64).map(|k| start_row(0x7f3a_12bf_f6c0 + k * stack, false)).collect();
            assert!(starts.len() >= 48, "{stack:#x}: {} starts for 64 threads", starts.len());
            assert!(starts.iter().all(|&s| s < ROWS));
        }
        // both sides of the page number's steps
        assert!((1..=5000).chain([8191, 8192, 8193, u64::MAX]).all(|id| start_row(id, true) == 0), "counted handles pack from the first row");
    }

    /// A thread is the JIT's only once marked, its row says so, and its waits for an app token are
    /// counted at the boundary. (`token_wait` itself, pre-woken: in a test under the JIT the budget's
    /// wait hook is the loader's, whose own counter this crate's copy does not read.)
    #[test]
    fn a_marked_threads_token_wait_counts_at_the_boundary() {
        let before = jit_token_waits();
        std::thread::spawn(|| {
            assert!(!is_jit_thread(), "a thread is the program's until it is marked");
            mark_jit_thread();
            assert!(is_jit_thread(), "marked, it is the JIT's");
            {
                let _w = begin(Kind::Build, 1, 0, "a build");
                assert!(of(me()).is_some_and(|w| w.jit), "its row in the registry is marked");
            }
            makepad_cpu_budget::Wake::current().unpark();
            token_wait(makepad_cpu_budget::VISIBLE);
        }).join().unwrap();
        assert!(jit_token_waits() > before, "the marked thread's token wait was counted");
    }
}
