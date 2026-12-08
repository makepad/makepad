//! The host runtime around program threads: thread-local blocks, watchdog, fork, calls into JIT code, compile jobs.

use super::*;

// ------------------------------------------------------------ thread-local blocks

/// Size of each thread's thread-local block (virtual; pages are touched on use).
pub(super) const TLS_CAP: usize = 1 << 20;

/// Offset of the first thread-local variable: slot 0 is the domain base; slot 1 owns runtime
/// thread registrations and Relax std TLS values, drained before the block is freed;
/// slot 2 separates compiler initializer execution from runtime coverage; slot 3 holds entry marks.
pub(super) const TLS_COVERAGE_DISABLED: u32 = 16;

pub(super) const TLS_FIRST_FREE: u32 = 32;

/// A new thread's thread-local block, all zeros: one a finished thread left, else a new one.
pub(super) fn tls_block_new() -> u64 {
    SPARE_TLS_BLOCKS.take().unwrap_or_else(|| os::mem::alloc_rw(TLS_CAP))
}

/// A thread is done with block `p`: zeroed as far as a thread can have written it, it is kept
/// for the next thread, or unmapped when enough are kept.
pub(super) fn tls_block_done(p: u64) {
    unsafe { std::ptr::write_bytes(p as *mut u8, 0, TLS_USED.load(Ordering::Acquire) as usize) };
    if let Some(p) = SPARE_TLS_BLOCKS.keep(p) {
        os::mem::free(p, TLS_CAP);
    }
}

/// Reserves `size` bytes of every thread's thread-local block, bytes no other variable has
/// (TLS_NEXT, TLS_USED); returns their offset.
pub(super) fn tls_block_alloc(size: u32, align: u32) -> u32 {
    let a = align.max(1);
    let mut cur = TLS_NEXT.load(Ordering::Relaxed);
    let at = loop {
        let at = (cur + a - 1) / a * a;
        if (at + size) as usize > TLS_CAP {
            panic!("thread-local block full");
        }
        match TLS_NEXT.compare_exchange(cur, at + size, Ordering::AcqRel, Ordering::Relaxed) {
            Ok(_) => break at,
            Err(c) => cur = c,
        }
    };
    TLS_USED.fetch_max(at + size, Ordering::Release);
    at
}

/// `__relax_test_reset_tls` (std::relax::test): a pooled test worker between two tests. Not an
/// `rt_fn!` (Relax std declares it `extern "C"`, the platform's C ABI).
/// - `phase == 0`: the next test begins: the threads it starts are counted for this worker.
/// - `phase == 2`: nothing; std asks whether this JIT has the hook (a JIT of an older tree
///   than its std has none: std then runs a thread per test).
/// - `phase == 1`: the test is over: its thread-locals are destroyed as at a thread's exit (each
///   destructor inside its own recovery point, domain_threads::finish_caught), and the block
///   and static TLS start again from zeros, as a new thread's (the runtime's words below
///   TLS_FIRST_FREE, the thread's domain registrations and its domain heap stay). Returns bit 0:
///   the worker is not clean (a thread the test started still runs, a destructor panicked, or
///   runtime state of the thread was left behind: an unwind, a guard, an initializer, a watch, a
///   format buffer, or a contained fault poisoned the process) and is retired; bit 1: a
///   thread-local destructor panicked.
pub extern "C" fn relax_test_reset_tls(phase: u32) -> u32 {
    host_boundary("relax_test_reset_tls", || unsafe {
        if phase != 1 {
            if phase == 0 {
                crate::domain_threads::test_worker_begin();
            }
            return 0;
        }
        // (a wasm32 program's block is in its window: such a worker is not reused)
        if crate::web32::on() {
            return 1;
        }
        let block = tls_block();
        let words = block as *mut u64;
        let (base, coverage, entered) = (*words, *words.add(2), *words.add(3));
        let (registrations, dtor_panicked) = crate::domain_threads::finish_caught(block);
        let used = TLS_USED.load(Ordering::Acquire) as usize;
        let first = TLS_FIRST_FREE as usize;
        if used > first {
            std::ptr::write_bytes((block as *mut u8).add(first), 0, used - first);
        }
        os::tls::static_tls_clear();
        *words = base;
        *words.add(2) = coverage;
        *words.add(3) = entered;
        if !registrations.is_empty() {
            let _kept = crate::zone_alloc::kept();
            crate::domain_threads::data(block).registrations = registrations;
        }
        // (finish left the domain heap: the worker's comes back with its domain)
        crate::domain::select(base);
        let live_children = crate::domain_threads::test_worker_end_has_live_children();
        let fmt_left = FMT
            .try_with(|f| {
                let mut v = f.borrow_mut();
                let left = v.len() > 1 || v.iter().any(|s| !s.is_empty());
                if left {
                    let _kept = crate::zone_alloc::kept();
                    v.truncate(1);
                    if let Some(s) = v.first_mut() { s.clear(); }
                }
                left
            })
            .unwrap_or(false);
        let dirty = dtor_panicked
            || live_children
            || fmt_left
            || unwinding()
            || GUARD_DEPTH.try_with(|c| c.get()).unwrap_or(0) != 0
            || CONST_EVAL_DEPTH.try_with(|c| c.get()).unwrap_or(0) != 0
            || FAULT_SAFE.try_with(|c| c.get()).unwrap_or(0) != 0
            || WATCHDOG_EXPIRED.try_with(|c| c.get()).unwrap_or(0) != 0
            || WATCHDOG_STACK.try_with(|s| !s.borrow().is_empty()).unwrap_or(false)
            || POISONED.lock().map_or(true, |g| g.is_some());
        (dirty as u32) | ((dtor_panicked as u32) << 1)
    })
}

/// `__relax_tls_cell` (os/tls.rs, Linux x86-64 and Android): a runtime this process runs under
/// Relax, at any depth, keeps its thread's block pointer in a word of the outermost runtime's
/// (this native one's) thread-local block, which the JIT code it compiles reads with two loads
/// (relax_backend x64::TLS_TWO_LOAD, arm64::TLS_TWO_LOAD). Key 0 takes a word and returns its key
/// (os::tls::cell_key).
/// A runtime under Relax gives the next caller a word an ended run's runtime held, asking the
/// runtime above for one when all are in use. Any other key asks for that word's address on the
/// calling thread (its block made when it has none) and is forwarded up. 0 elsewhere.
pub extern "C" fn relax_tls_cell(key: u64) -> u64 {
    #[cfg(relax)]
    {
        if key == 0 {
            return os::tls::NESTED_WORDS.lock().unwrap_or_else(|e| e.into_inner())
                .take(|| unsafe { os::tls::__relax_tls_cell(0) });
        }
        unsafe { os::tls::__relax_tls_cell(key) }
    }
    #[cfg(all(not(relax), any(all(target_os = "linux", target_arch = "x86_64"), target_os = "android")))]
    {
        if key == 0 {
            return os::tls::cell_key(tls_block_alloc(8, 8));
        }
        tls_block() + key as u32 as u64
    }
    #[cfg(all(not(relax), not(any(all(target_os = "linux", target_arch = "x86_64"), target_os = "android"))))]
    {
        let _ = key;
        0
    }
}

/// A run ended: a thread that stays (a native worker of the process, a device's callback thread)
/// meets the next run as a new thread ([`fresh_thread`]).
pub(crate) fn thread_locals_end() {
    RUNS_ENDED.fetch_add(1, Ordering::AcqRel);
}

/// A native thread enters the program's code ([`app_call`], `foreign_enter`). The thread-locals it
/// has are the ended run's, whose destructors are gone with its code: the next run's start empty.
#[inline]
pub(crate) fn fresh_thread() {
    let ended = RUNS_ENDED.load(Ordering::Acquire);
    if RUNS_SEEN.with(|s| s.get()) != ended {
        fresh_thread_now(ended);
    }
}

#[cold]
pub(super) fn fresh_thread_now(ended: u32) {
    RUNS_SEEN.with(|s| s.set(ended));
    let b = tls_block_if_any();
    if b != 0 {
        let _keep = os::proc::KeepLastError::new();
        set_tls_block(std::ptr::null_mut());
        if crate::web32::on() {
            crate::web32::free(b, TLS_CAP);
        } else {
            os::mem::free(b, TLS_CAP);
        }
    }
    os::tls::static_tls_clear();
    // An ended run's runtimes left their block pointers in this thread's outermost block.
    #[cfg(relax)]
    os::tls::NESTED_WORDS.lock().unwrap_or_else(|e| e.into_inner())
        .clear(|key| unsafe { os::tls::__relax_tls_cell(key) });
}

/// This thread is exiting and runs the program's thread-local destructors. They run after the
/// host's own thread-locals are destroyed (glibc runs pthread key destructors after
/// __call_tls_dtors; Windows' guard is one of the host's), so compiler work for this thread (a
/// destructor's lazy compile) must not touch those: it runs on the owner thread (rt_compile).
pub(crate) fn in_thread_exit() -> bool {
    THREAD_EXIT.try_with(|e| e.get()).unwrap_or(true)
}

/// The OS key's destructor: the thread exits. Its program thread-locals are destroyed, then the
/// runtime's own (no program code runs on the thread after that).
pub(super) extern "C" fn tls_exit(p: *mut u8) {
    let _ = THREAD_EXIT.try_with(|e| e.set(true));
    tls_dtor(p);
    free_runtime_tls();
}

/// Runs the program's thread-local destructors of block `p` and frees it (thread exit, or the end
/// of a native worker's callback: domain_callback).
pub(super) fn tls_dtor(p: *mut u8) {
    // pthread clears its key before calling us. Reinstall it while Relax std destructors run.
    set_tls_block(p);
    let registrations = unsafe { crate::domain_threads::finish(p as u64) };
    crate::harness::reach::exit(p as u64);
    set_tls_block(std::ptr::null_mut());
    if crate::web32::on() {
        // its shadow stack (web32.rs) goes back with it
        crate::web32::thread_exit(p as u64);
        crate::web32::free(p as u64, TLS_CAP);
    } else {
        tls_block_done(p as u64);
    }
    for (base, token) in registrations { crate::domain::thread_finished(base, token); }
}

/// A wasm32 program reads its thread-local block through 32-bit offsets into its window
/// (web32.rs): a thread whose block was made before the program's unit (its native memory, the
/// compile's or the macro world's) gets a window copy once the unit exists, before it runs the
/// program's code -- the unit's own thread (web32::reserve_unit), a `call_jit` into it, a native
/// caller of its exports through the thread's first block request.
pub(crate) fn window_tls_block() {
    if !crate::web32::on() { return; }
    let _keep = os::proc::KeepLastError::new();
    let old = os::tls::get(tls_key()) as u64;
    if old == 0 || crate::web32::in_misc(old) { return; }
    let new = crate::web32::alloc(TLS_CAP);
    // the runtime's words (domain base, thread record, coverage, entry marks); the program's
    // variables start as a new thread's (zero): the old block's are other units', the shadow
    // stack words among them
    unsafe { std::ptr::copy_nonoverlapping(old as *const u8, new as *mut u8, TLS_FIRST_FREE as usize) };
    // (the runtime's thread record moves with the copy: slot 1 points to it)
    crate::harness::reach::moved(old, new);
    set_tls_block(new as *mut u8);
    // the old block stays mapped (a frame of the compile's code may still hold its address);
    // only the current one is freed at the thread's exit
}

/// A short callback from a long-lived native worker gets a scoped app TLS block. In
/// particular, the live-edit watcher must not keep an old domain registered until it exits.
pub(crate) fn domain_callback<R>(base: u64, token: u64, f: impl FnOnce() -> R) -> R {
    let _kept = crate::zone_alloc::kept();
    let previous = tls_block();
    struct Restore(u64, Vec<u64>);
    impl Drop for Restore {
        fn drop(&mut self) {
            tls_dtor(os::tls::get(tls_key()));
            set_tls_block(self.0 as *mut u8);
            os::tls::static_tls_swap(&mut self.1);
            // back in the worker's domain, and its heap: only selected, as it was (entering
            // would register the worker there for the rest of its life)
            crate::domain::select(unsafe { *(self.0 as *const u64) });
        }
    }
    set_tls_block(std::ptr::null_mut());
    // the program's thread-locals in static TLS start fresh too (the thread's come back after)
    let mut saved = Vec::new();
    os::tls::static_tls_swap(&mut saved);
    let _restore = Restore(previous, saved);
    crate::domain::relax_domain_enter(base, token);
    f()
}

rt_fn! {
/// Allocates the calling thread's thread-local block (called by the TlsAddr slow path).
pub(super) fn rt_tls_block() -> u64 {
    let _keep = os::proc::KeepLastError::new();
    ensure_altstack();
    window_tls_block();
    let b = os::tls::get(tls_key());
    if !b.is_null() {
        // Under Relax a callback scope or a new outer block can leave the word JIT code reads
        // empty while the key still has the block. Publish it again or every access takes this path.
        set_tls_block(b);
        return b as u64;
    }
    // the wasm32 program's thread-local blocks are in its window (`&THREAD_LOCAL` is an offset)
    let b = if crate::web32::on() { crate::web32::alloc(TLS_CAP) } else { tls_block_new() };
    // a thread nothing assigned a domain to (one native code started, or the first use of a
    // thread JIT code started before its start put it in its parent's domain): the default
    unsafe { *(b as *mut u64) = crate::domain::default_base() };
    crate::harness::reach::init(b);
    set_tls_block(b as *mut u8);
    b
}
}

/// What this compiler was built from (build.rs, build_stamp.rs): "fastrust <hash> relax <hash>",
/// content hashes of the makepad crates and of Relax's own crates and std it compiles; "unknown"
/// when built without the build script (the bring-up checker).
pub const PROVENANCE: &str = match option_env!("RELAX_PROVENANCE") {
    Some(s) => s,
    None => "unknown",
};

/// The unit the calling thread's JIT code belongs to: the one its innermost `call_jit_in`
/// entered, else the runtime's (`UNIT`). Thread-local, so another thread's call into another
/// unit never changes it (at thread exit, when the slot is gone: the runtime's).
#[inline]
pub(crate) fn cur_unit() -> *mut Unit {
    let t = CUR_UNIT.try_with(|c| c.get()).unwrap_or(std::ptr::null_mut());
    if t.is_null() { unsafe { UNIT } } else { t }
}

/// Makes `u` the runtime's unit unless that would put an auxiliary unit (the macro world) in
/// place of a program's.
pub(super) unsafe fn adopt_runtime_unit(u: *mut Unit) {
    if (*u).aux {
        let mut aux = AUX_UNITS.lock().unwrap_or_else(|e| e.into_inner());
        let addr = u as usize;
        if !aux.contains(&addr) {
            let _k = crate::zone_alloc::kept();
            aux.push(addr);
            AUX_UNITS_ANY.store(true, Ordering::Release);
        }
    }
    if UNIT.is_null() || !(*u).aux || (*UNIT).aux {
        UNIT = u;
    }
    if !(*u).aux {
        APP_ENTER.store((*u).enter, Ordering::Release);
    }
}

pub(super) struct WatchdogCall {
    pub(super) token: u64,
    pub(super) target: u64,
    pub(super) deadline: Option<std::time::Instant>,
    pub(super) deadline_ms: u64,
    /// a test's watch (`watchdog_stall`): it expires when the test made no progress for a while
    pub(super) stall: Option<Stall>,
    pub(super) parent: Option<std::sync::Arc<WatchdogCall>>,
    pub(super) hit: AtomicBool,
}

impl WatchdogCall {
    /// When the call expires: its deadline, or a stall window after its last progress
    /// (lock-free: the fault handler asks too).
    pub(super) fn expiry(&self) -> Option<std::time::Instant> {
        match &self.stall {
            Some(s) => {
                let last = s.moved.iter().map(|m| m.load(Ordering::Relaxed)).max().unwrap_or(0);
                s.start.checked_add(std::time::Duration::from_nanos(last)).and_then(|t| t.checked_add(s.window))
            }
            None => self.deadline,
        }
    }
}

pub(crate) const PROGRESS_JIT: usize = 0;

pub(crate) const PROGRESS_PROC: usize = 1;

#[inline]
pub(crate) fn note_progress(k: usize) {
    TEST_PROGRESS[k].fetch_add(1, Ordering::Relaxed);
}

/// How often `k` progressed in this process (`note_progress`): a first frame's watch reads it too.
pub(crate) fn progress_count(k: usize) -> u64 {
    TEST_PROGRESS[k].load(Ordering::Relaxed)
}

/// A test's watch: it expires `window` after the last progress the watchdog's worker saw, however
/// long the test runs while it progresses. Progress is the TEST_PROGRESS counts and, on Linux, the
/// bytes the test's thread read or wrote (its /proc io rchar + wchar). A thread that only runs,
/// sleeps, polls or waits on a lock (a sleep-poll loop, a spin on a flag, a deadlock) moves none
/// of them; an expired watch unwinds it in JIT code (the kick) or at its wait (watchdog_at_wait).
pub(super) struct Stall {
    pub(super) window: std::time::Duration,
    pub(super) start: std::time::Instant,
    /// per signal (PROGRESS_JIT, PROGRESS_PROC, the thread's bytes): the count last seen (u64::MAX:
    /// not read yet), and when it last moved, in ns after `start` (the worker writes both)
    pub(super) seen: [AtomicU64; 3],
    pub(super) moved: [AtomicU64; 3],
    /// Linux: the test thread's /proc/<pid>/task/<tid>/io, and when the worker reads it next
    pub(super) io: Option<String>,
    pub(super) io_next: AtomicU64,
}

/// How often the worker reads a test thread's /proc io (a file read per watched test).
pub(super) const STALL_IO_EVERY_NS: u64 = 100_000_000;

impl Stall {
    pub(super) fn new(window_ms: u64) -> Stall {
        #[cfg(target_os = "linux")]
        let io = std::fs::read_link("/proc/thread-self").ok().map(|p| format!("/proc/{}/io", p.display()));
        #[cfg(not(target_os = "linux"))]
        let io = None;
        Stall {
            window: std::time::Duration::from_millis(window_ms),
            start: std::time::Instant::now(),
            seen: [AtomicU64::new(TEST_PROGRESS[0].load(Ordering::Relaxed)), AtomicU64::new(TEST_PROGRESS[1].load(Ordering::Relaxed)), AtomicU64::new(u64::MAX)],
            moved: [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)],
            io,
            io_next: AtomicU64::new(0),
        }
    }

    /// The worker's look: a signal that moved since its last look is the test's latest progress.
    pub(super) fn observe(&self, now: std::time::Instant) {
        let at = now.saturating_duration_since(self.start).as_nanos() as u64;
        for k in [PROGRESS_JIT, PROGRESS_PROC] {
            let v = TEST_PROGRESS[k].load(Ordering::Relaxed);
            if self.seen[k].swap(v, Ordering::Relaxed) != v {
                self.moved[k].store(at, Ordering::Relaxed);
            }
        }
        if let Some(path) = &self.io {
            if at >= self.io_next.load(Ordering::Relaxed) {
                self.io_next.store(at + STALL_IO_EVERY_NS, Ordering::Relaxed);
                if let Some(v) = crate::zone_alloc::kept_with(|| thread_io_bytes(path)) {
                    let was = self.seen[2].swap(v, Ordering::Relaxed);
                    if was != u64::MAX && was != v {
                        self.moved[2].store(at, Ordering::Relaxed);
                    }
                }
            }
        }
    }

    /// The hang's message: what stopped advancing, and for how long.
    pub(super) fn describe(&self) -> String {
        let now = self.start.elapsed().as_nanos() as u64;
        let ago = |k: usize| now.saturating_sub(self.moved[k].load(Ordering::Relaxed)) as f64 / 1e9;
        let mut s = format!(
            "watchdog: the test made no progress for {:.1} s (no compile finished or build installed for {:.1} s, no process spawned and no thread started or ended for {:.1} s",
            self.window.as_secs_f64(), ago(PROGRESS_JIT), ago(PROGRESS_PROC));
        if self.io.is_some() {
            s += &format!(", nothing read or written on its thread for {:.1} s", ago(2));
        }
        s.push(')');
        s
    }
}

/// The bytes a thread read and wrote (`rchar` + `wchar` of its /proc io), or None once it is gone.
pub(super) fn thread_io_bytes(path: &str) -> Option<u64> {
    let text = std::fs::read_to_string(path).ok()?;
    let field = |name: &str| text.lines().find_map(|l| l.strip_prefix(name)).and_then(|v| v.trim().parse::<u64>().ok());
    Some(field("rchar:")?.wrapping_add(field("wchar:")?))
}

/// The message of the watch that expired on this thread: a test's stall, or a call's deadline.
pub(super) fn watchdog_message() -> String {
    let token = WATCHDOG_EXPIRED.with(|t| t.get());
    let message = WATCHDOG_STACK.with(|s| s.borrow().iter().find(|c| c.token == token).map(|c| {
        match &c.stall {
            Some(stall) => stall.describe(),
            None => format!("watchdog: the call did not return within {} ms", c.deadline_ms),
        }
    }));
    message.unwrap_or_else(|| "watchdog: the call did not return in time".to_string())
}

/// The main thread's longest wait for a unit call after the first present (ms), and what the
/// owner thread was serving when it began: a frame hitch (printed with the run summary).
pub fn main_post_present_wait() -> (f64, String) {
    (owner::MAIN_WAIT_MAX.load(Ordering::Relaxed) as f64 / 1e6, format!("behind {} work", owner::main_wait_behind()))
}

/// O3 drops by reason (on the owner thread).
pub(super) unsafe fn drop_why(up: *mut Unit, why: &'static str) {
    crate::boot_stats::O3_SUPERSEDED.fetch_add(1, Ordering::Relaxed);
    crate::zone_alloc::kept_with(|| *(&mut *up).stats.tier1_drop_why.entry(why).or_insert(0) += 1);
}

/// A recursive #[relax(O3)] build with a larger stack frame is not recorded in the disk cache
/// (a warm launch would install it at the first call, before a deep recursion has run, and
/// multiply its frame by the depth: makepad_script_compute::lower::expr: 68 KB per level
/// overflowed a 2 MB kernel worker).
pub(super) const TIER1_CACHE_FRAME_MAX: u32 = 16 * 1024;

/// A caught panic's message, and whether its payload is one of the preemption/bail payloads
/// (control flow: the build gave way, nothing went wrong).
pub(crate) fn panic_payload(p: &(dyn std::any::Any + Send)) -> (String, bool) {
    if let Some(s) = p.downcast_ref::<&str>() {
        return (s.to_string(), false);
    }
    if let Some(s) = p.downcast_ref::<String>() {
        return (s.clone(), false);
    }
    if let Some(e) = p.downcast_ref::<crate::infer::diagnostics::FatalError>() {
        return (format!("fatal error: {}", e.0), false);
    }
    if let Some(b) = p.downcast_ref::<crate::preempt::PublishBail>() {
        return (format!("publish bail ({}, {} slots)", b.what, b.slots.len()), true);
    }
    let bail = if p.is::<crate::preempt::Preempted>() {
        "preempted"
    } else if p.is::<crate::preempt::OwnerBusy>() {
        "owner busy"
    } else if p.is::<crate::preempt::NeedsLoad>() {
        "needs load"
    } else if p.is::<crate::preempt::NeedsUnit>() {
        "needs the unit"
    } else {
        return ("panic".to_string(), false);
    };
    (bail.to_string(), true)
}

/// An O3 candidate's optimize_tree panicked (off the owner): counted, printed once per slot
/// (bails only counted), and handed on as a failed build.
pub(super) fn optimize_tree_panicked(up: *mut Unit, id: u32, p: Box<dyn std::any::Any + Send>) -> Deferred {
    if is_off_owner_statics_panic(&*p) {
        std::panic::resume_unwind(p);
    }
    let (msg, bail) = panic_payload(&*p);
    O3_OPT_PANICS[bail as usize].fetch_add(1, Ordering::Relaxed);
    if !bail && O3_OPT_PANICKED.lock().unwrap().insert(id) {
        crate::inspect::tierlog::note(id, crate::inspect::tierlog::ev::O3_PANIC, 0, 0, 0);
        let name = owner::publish(|| unsafe { let u = &*up; if (id as usize) < u.fns.len() { u.fns[id as usize].name.to_string() } else { String::new() } });
        eprintln!("relax: O3 optimisation of slot {} ({}) panicked: {} -- O3 dropped for it", id, name, msg);
    }
    (id, Err(format!("optimize_tree panicked: {}", msg)))
}

/// fork() in a program run by Relax: the child has only the forking thread, and may go on
/// running JIT code (a lazy compile in the child). The loader hands programs its own `fork`
/// (loader_symbol): before the fork every compile job finishes or waits at its start, and the
/// owner thread parks between two requests (owner::fork_prepare); the parent lets both go on;
/// the child has no owner thread and no workers: its one thread runs every request itself,
/// pipelining off, the in-flight back ends (gone with their threads) forgotten.
///
/// Only the program's plain forks do this. A fork for an exec never compiles in the child and
/// pauses nothing: the program's (Relax std's Command with pre_exec closures, forkexec.rs) and
/// the loader's own native code's (a build script's Command on Android, where std forks instead
/// of posix_spawn; a provided crate starting a process). A process-wide
/// pthread_atfork did, and deadlocked: a domain loader holds its compile job while it waits for
/// its build-script threads, and a script thread's fork waited for that job (Pixel WM: every
/// app not yet running hung at 'compiling: build scripts' on a cold cache).
#[cfg(unix)]
pub(super) extern "C" fn relax_fork() -> i32 {
    // An exec child has no compiler workers to pause; with no program handlers it forks directly.
    // Its child is an exec child too and never enters the compiler.
    if crate::forkexec::exec_child() && !crate::domain_res::atfork_may_have_handlers() {
        return os::thread::fork();
    }
    let handlers = crate::domain_res::atfork_prepare();
    fork_prepare();
    let pid = os::thread::fork();
    let err = os::proc::last_error();
    if pid == 0 {
        fork_child();
        crate::domain_res::atfork_child(&handlers);
    } else {
        fork_parent();
        crate::domain_res::atfork_parent(&handlers);
        crate::domain_res::note_child(pid);
    }
    os::proc::set_last_error(err);
    pid
}

#[cfg(unix)]
pub(crate) fn fork_prepare() {
    pause_compile_jobs("fork", false);
    owner::fork_prepare();
    // (every code writer paused: the child's copy of the W^X code views is consistent)
    #[cfg(any(target_os = "linux", target_os = "android"))]
    os::mem::fork_prepare();
    fork_locks::prepare();
    crate::harness::reach::fork_prepare();
}

#[cfg(unix)]
pub(crate) fn fork_parent() {
    crate::harness::reach::fork_release();
    crate::vfs::fork_parent();
    fork_locks::release();
    #[cfg(any(target_os = "linux", target_os = "android"))]
    os::mem::fork_parent();
    owner::fork_parent();
    resume_compile_jobs(false);
}

#[cfg(unix)]
pub(crate) fn fork_child() {
    relax_session::sync::fork_child();
    crate::zone_alloc::close_for_fork_child();
    crate::harness::reach::fork_release();
    crate::vfs::fork_child();
    fork_locks::release();
    crate::domain_res::fork_child();
    #[cfg(any(target_os = "linux", target_os = "android"))]
    os::mem::fork_child();
    owner::fork_child();
    PIPELINE.store(false, Ordering::SeqCst);
    SPEC_STOP.store(true, Ordering::SeqCst);
    // no lock in the child (another thread may have held it at the fork, for good): nothing
    // takes from the queue in this child: the other pool threads did not survive the fork
    unsafe {
        if !cur_unit().is_null() {
            for f in (&mut *cur_unit()).fns.iter_mut() {
                f.inflight.store(false, Ordering::Release);
            }
        }
    }
    // the child has no workers: nothing waits at the job gate, no job is running elsewhere, and
    // nothing is queued for them
    queue::fork_child();
    TIER_STOP.store(true, Ordering::SeqCst);
    BG_ACTIVE.store(JOB_DEPTH.with(|d| (d.get() > 0) as u32), Ordering::SeqCst);
    BG_DRAINED.store(false, Ordering::SeqCst);
    BG_PAUSE.store(false, Ordering::SeqCst);
    BG_PAUSER.store(0, Ordering::SeqCst);
    end_pause_turn();
}

/// Most functions a bounded `__relax_precompile` builds (a pre_exec closure reaching a large
/// library stops there; the rest compiles in the parent on first use, and a forked child that
/// reaches it ends with its name: forkexec.rs).
pub(super) const FORK_PRECOMPILE_MAX: usize = 4096;

/// `__relax_precompile(roots, len, exhaustive)`: builds the functions at the `len` addresses at
/// `roots` (each one's code, thunk or lazy stub) and every function their code calls or takes the
/// address of, transitively and in one walk, on the calling thread as its lazy compiles would.
/// Returns how many were built. Relax std's fork_exec asks before its fork, bounded by
/// FORK_PRECOMPILE_MAX (a forked child runs only code built before the fork: forkexec.rs); the
/// test harness's `--precompile` asks for the whole graph of its selected tests before any of
/// them starts.
/// # Safety
/// `roots` points to `len` addresses that stay alive for the call.
pub(crate) unsafe extern "C" fn relax_precompile(roots: *const usize, len: usize, exhaustive: bool) -> u64 {
    let at = roots as usize;
    crate::jit::host_boundary("relax_precompile", move || {
        let _keep = os::proc::KeepLastError::new();
        let up = cur_unit();
        if up.is_null() || at == 0 || len == 0 {
            return 0;
        }
        #[cfg(unix)]
        if crate::forkexec::exec_child() {
            return 0;
        }
        ensure_altstack();
        let addrs = unsafe { std::slice::from_raw_parts(at as *const usize, len) };
        let roots: Vec<u32> = owner::publish(|| unsafe {
            let u = &*up;
            addrs
                .iter()
                .filter_map(|&a| {
                    let a = a as u64;
                    u.find_fn(a).or_else(|| (0..2).find_map(|k| u.slots.find(k, a).map(|x| x.0))).filter(|&id| (id as usize) < u.fns.len())
                })
                .collect()
        });
        precompile_from(&roots, exhaustive)
    })
}

/// `relax_precompile` from the slots `roots`: up to FORK_PRECOMPILE_MAX functions, or with
/// `exhaustive` all they reach. Each round follows code references and the function pointers
/// in referenced data and static initializers in one owner request. Its uncompiled frontier
/// builds on the calling thread, then the next round reads what those builds reference.
pub(crate) fn precompile_from(roots: &[u32], exhaustive: bool) -> u64 {
    let up = cur_unit();
    if up.is_null() {
        return 0;
    }
    let limit = if exhaustive { usize::MAX } else { FORK_PRECOMPILE_MAX };
    let mut todo: Vec<_> = roots.iter().map(|&id| (id, false)).collect();
    let mut seen = std::collections::HashSet::new();
    // data objects, statics, and the symbols the statics' walks went through: each walked once
    let mut seen_data = crate::fxhash::HashSet::default();
    let mut seen_statics = crate::fxhash::HashSet::default();
    let mut seen_static_syms = crate::fxhash::HashSet::default();
    let mut built = 0u64;
    while !todo.is_empty() && seen.len() < limit {
        let frontier = owner::publish(|| unsafe {
            let u = &*up;
            let mut frontier = Vec::new();
            // the slots' code bodies, once a round (the round's builds come after it)
            let bodies = u.code.read().unwrap_or_else(|e| e.into_inner()).starts_by_slot();
            while let Some((id, revisit)) = todo.pop() {
                if seen.len() >= limit {
                    break;
                }
                // a frontier slot was counted when reached; revisit it once after its build
                if (id as usize) >= u.fns.len() || !revisit && !seen.insert(id) {
                    continue;
                }
                let f = &u.fns[id as usize];
                if matches!(f.key, FnKey::Ctfe(_)) { continue; }
                if !revisit && !f.compiled {
                    frontier.push(id);
                    continue;
                }
                // the lowered body's callees (before inlining: an inlined callee's own calls are
                // among its callees') and its call / fn-address sites
                let mut next: Vec<u32> = f.calls.iter().chain(f.rir_refs.iter()).copied().collect();
                let mut data = Vec::new();
                let mut statics = Vec::new();
                {
                    // code linked from the disk cache or startup image has no lowered body here:
                    // every install records its references, including the image's resolved slots
                    let use_slots = next.is_empty();
                    let code = u.code.read().unwrap_or_else(|e| e.into_inner());
                    let mut collect = |at| {
                        if let Some(refs) = code.refs_at(at) {
                            if use_slots {
                                next.extend_from_slice(refs.slots());
                            }
                            data.extend_from_slice(refs.data());
                            statics.extend_from_slice(refs.statics());
                        }
                    };
                    // interpreted and no-codegen redirects have refs at their entry, but no index body
                    collect(f.code);
                    for &at in bodies.get(&id).into_iter().flatten() {
                        if at != f.code {
                            collect(at);
                        }
                    }
                }
                let mut through_data = Vec::new();
                crate::syms::obj_thunks_seen(u, data, &mut through_data, true, &mut seen_data);
                for d in statics {
                    if seen_statics.insert(d) {
                        crate::syms::static_initial_thunks_seen(u, DefId(d), None, true, &mut through_data, &mut seen_static_syms);
                    }
                }
                // what data reaches goes on the stack first, so the code's own edges pop before it:
                // a fork's bounded walk spends its budget on direct callees ahead of vtable methods
                todo.extend(through_data.into_iter().filter(|c| (*c as usize) < u.fns.len() && !seen.contains(c)).map(|c| (c, false)));
                todo.extend(next.into_iter().filter(|c| (*c as usize) < u.fns.len() && !seen.contains(c)).map(|c| (c, false)));
            }
            frontier
        });
        if frontier.is_empty() {
            break;
        }
        for &id in &frontier {
            unsafe { compile_slot(up, id) };
            built += 1;
        }
        todo = frontier.into_iter().map(|id| (id, true)).collect();
    }
    built
}

/// What `precompile_o3_from` did with the slots its roots reach.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PrecompileO3Report {
    /// Slots the walk reached (each once).
    pub visited: u64,
    /// Reached with code already installed (the startup image, an earlier link or build).
    pub already_compiled: u64,
    /// Linked from the disk cache: no front end, no code generation.
    pub linked_from_cache: u64,
    /// Built by the O3 backend first (and recorded in the disk cache).
    pub compiled_o3: u64,
    /// No O3 build (compiler-made glue and shims without a tier-1 body, a refused O3 build):
    /// compiled as a lazy call would.
    pub compiled_fallback: u64,
}

/// Slot `id`'s code linked from the disk cache, on the owner, as a lazy call's link does
/// (compile_slot_on_stack_inner): Some(entry) when the cache had it (and installed it), None
/// otherwise; nothing is built.
unsafe fn link_cached_slot(up: *mut Unit, id: u32) -> Option<u64> {
    if (&*up).cache.is_none() {
        return None;
    }
    let _z = crate::zone_alloc::compiler();
    let _job = compile_job();
    let _signals = compiling(id);
    let _innermost = CompileInnermost::set(true);
    ensure_sufficient_stack(|| owner::call(owner::Class::Program, || ready_code_locked(up, id)))
}

/// Slot `id` built by the O3 backend ahead of its first call (as `#[relax(O3, always)]` builds
/// it: compile_o3_always), on the owner. Some(entry): built, installed and recorded in the disk
/// cache; None: O3 does not build it (no tier-1 body, no O3 tier, a refused or failed build).
unsafe fn compile_o3_ahead(up: *mut Unit, id: u32) -> Option<u64> {
    if (&*up).tier1.is_none() {
        return None;
    }
    let _z = crate::zone_alloc::compiler();
    let _job = compile_job();
    let _signals = compiling(id);
    let _innermost = CompileInnermost::set(true);
    let built = ensure_sufficient_stack(|| owner::call(owner::Class::Program, || super::o2::compile_o3_always(up, id)));
    crate::zone_alloc::compiler_hand_back_idle();
    built
}

/// Compiles everything slots `roots` of unit `up` reach, ahead of any call, at O3: the walk of
/// `precompile_from` (calls, fn-address and code references, the function pointers in reached
/// data and static initializers), with `exhaustive` all of it, else up to FORK_PRECOMPILE_MAX
/// slots. Each slot without code is, in this order: linked from the disk cache (its code an
/// earlier run built, O3 included: nothing is built); else built by the O3 backend
/// (compile_o3_always: recorded in the cache, so the next run links it); else, when O3 does not
/// build it (glue and shims the compiler makes have no tier-1 body), compiled as a lazy call
/// would (compile_slot). No lazy stub remains on what the roots reach.
///
/// # Safety
/// `up` is a live unit; called off the owner thread (each step is an owner request).
pub unsafe fn precompile_o3_from(up: *mut Unit, roots: &[u32], exhaustive: bool) -> PrecompileO3Report {
    let mut report = PrecompileO3Report::default();
    if up.is_null() {
        return report;
    }
    let limit = if exhaustive { usize::MAX } else { FORK_PRECOMPILE_MAX };
    let mut todo: Vec<_> = roots.iter().map(|&id| (id, false)).collect();
    let mut seen = std::collections::HashSet::new();
    let mut seen_data = crate::fxhash::HashSet::default();
    let mut seen_statics = crate::fxhash::HashSet::default();
    let mut seen_static_syms = crate::fxhash::HashSet::default();
    while !todo.is_empty() && seen.len() < limit {
        let mut already = 0u64;
        let frontier = owner::publish(|| {
            let u = &*up;
            let mut frontier = Vec::new();
            let bodies = u.code.read().unwrap_or_else(|e| e.into_inner()).starts_by_slot();
            while let Some((id, revisit)) = todo.pop() {
                if seen.len() >= limit {
                    break;
                }
                if (id as usize) >= u.fns.len() || !revisit && !seen.insert(id) {
                    continue;
                }
                let f = &u.fns[id as usize];
                if matches!(f.key, FnKey::Ctfe(_)) {
                    continue;
                }
                if !revisit && !f.compiled {
                    frontier.push(id);
                    continue;
                }
                if !revisit {
                    already += 1;
                }
                let mut next: Vec<u32> = f.calls.iter().chain(f.rir_refs.iter()).copied().collect();
                let mut data = Vec::new();
                let mut statics = Vec::new();
                {
                    let use_slots = next.is_empty();
                    let code = u.code.read().unwrap_or_else(|e| e.into_inner());
                    let mut collect = |at| {
                        if let Some(refs) = code.refs_at(at) {
                            if use_slots {
                                next.extend_from_slice(refs.slots());
                            }
                            data.extend_from_slice(refs.data());
                            statics.extend_from_slice(refs.statics());
                        }
                    };
                    collect(f.code);
                    for &at in bodies.get(&id).into_iter().flatten() {
                        if at != f.code {
                            collect(at);
                        }
                    }
                }
                let mut through_data = Vec::new();
                crate::syms::obj_thunks_seen(u, data, &mut through_data, true, &mut seen_data);
                for d in statics {
                    if seen_statics.insert(d) {
                        crate::syms::static_initial_thunks_seen(u, DefId(d), None, true, &mut through_data, &mut seen_static_syms);
                    }
                }
                todo.extend(through_data.into_iter().filter(|c| (*c as usize) < u.fns.len() && !seen.contains(c)).map(|c| (c, false)));
                todo.extend(next.into_iter().filter(|c| (*c as usize) < u.fns.len() && !seen.contains(c)).map(|c| (c, false)));
            }
            frontier
        });
        report.already_compiled += already;
        if frontier.is_empty() {
            break;
        }
        for &id in &frontier {
            // linked meanwhile (a cached caller's link installs its cached callees ahead)
            if (&*up).fns[id as usize].compiled {
                report.already_compiled += 1;
            } else if link_cached_slot(up, id).is_some() && (&*up).fns[id as usize].compiled {
                report.linked_from_cache += 1;
            } else if compile_o3_ahead(up, id).is_some() {
                report.compiled_o3 += 1;
            } else {
                compile_slot(up, id);
                report.compiled_fallback += 1;
            }
        }
        todo = frontier.into_iter().map(|id| (id, true)).collect();
    }
    report.visited = seen.len() as u64;
    report
}

/// A thread-local of the runtime that program code reaches (format buffers, the panic being
/// raised). Program code runs during thread exit -- its thread-locals' destructors (tls_exit),
/// after the host's own thread-locals are destroyed -- so std must never destroy these: the
/// value has no destructor (none is registered), and tls_exit frees it once the thread's last
/// program code has run.
pub(super) struct ExitCell<T>(pub(super) std::cell::RefCell<std::mem::ManuallyDrop<T>>);

impl<T> ExitCell<T> {
    pub(super) const fn new(v: T) -> Self {
        ExitCell(std::cell::RefCell::new(std::mem::ManuallyDrop::new(v)))
    }
    pub(super) fn borrow(&self) -> std::cell::Ref<'_, T> {
        std::cell::Ref::map(self.0.borrow(), |v| &**v)
    }
    pub(super) fn borrow_mut(&self) -> std::cell::RefMut<'_, T> {
        std::cell::RefMut::map(self.0.borrow_mut(), |v| &mut **v)
    }
}

impl<T: Default> ExitCell<T> {
    /// Frees the value (a default, which owns nothing, takes its place: a later use still works).
    pub(super) fn free(&self) {
        if let Ok(mut v) = self.0.try_borrow_mut() {
            drop(std::mem::take(&mut **v));
        }
    }
}

/// Frees this thread's runtime thread-locals (tls_exit: no program code runs on it any more).
pub(super) fn free_runtime_tls() {
    let _ = FMT.try_with(|c| c.free());
    let _ = FMT_POPPED.try_with(|c| c.free());
    let _ = PANIC.try_with(|c| c.free());
    let _ = PANIC_LOC.try_with(|c| c.free());
}

/// Names `u` the runtime's unit without calling into it: code entered through an address the
/// host handed out (an exported function called from a thread of the host's, not through
/// `call_jit`) compiles its lazy stubs against it.
pub unsafe fn set_runtime_unit(u: *mut Unit) {
    adopt_runtime_unit(u);
}

/// Android: the address of a C-ABI function as a value is a stub in the host library
/// (os::proc::trampoline): system libraries check indirect calls against the code they know
/// (CFI: libaaudio crashed in __cfi_slowpath on a JIT address), and JIT memory is not any library's.
#[cfg(target_os = "android")]
pub(super) fn c_callable_hook(ctx: usize, id: u32, thunk: u64) -> u64 {
    let u = unsafe { &*(ctx as *const Unit) };
    let c_abi = (id as usize) < u.fns.len()
        && match &u.fns[id as usize].key {
            FnKey::Inst(d, _) => u.tcx.fn_abi(&u.prog, *d).map_or(false, |abi| abi != crate::types::Abi::Rust),
            _ => false,
        };
    if c_abi { os::proc::trampoline(thunk) } else { thunk }
}

/// Calls JIT code `entry(arg)` under a fresh recovery context. No Rust borrow of the
/// unit may be alive across this call; `u` becomes the runtime's unit pointer.
pub unsafe fn call_jit(u: *mut Unit, entry: u64, arg: u64) -> Result<u64, PanicInfo> {
    // the unit's own domain (its compile domain: statics laid out, initializers run)
    call_jit_in(u, (&*u).syms.dom0(), entry, arg)
}

/// `call_jit` for a constant or static initializer the compiler runs on its own thread: the
/// thread is in the unit's domain for the call only (call_jit_with_domain).
pub(super) unsafe fn call_jit_initializer(u: *mut Unit, entry: u64, arg: u64) -> Result<u64, PanicInfo> {
    call_jit_with_domain(u, (&*u).syms.dom0(), entry, arg, true)
}

/// A recovery point inside running JIT code (core::intrinsics_rt::catch_panic: std's
/// catch_unwind, every script VM call): `entry(arg)` runs in the unit, domain and heap phase of
/// the code around it, which an entry through `call_jit_in` set up and noted (owner diagnostics,
/// sampler) already; only the recovery context is new. A panic or fault that ends here unwound
/// past the restores of the nested calls it crossed (`call_jit_in` into another unit or domain):
/// their unit and domain are put back from what this point saw.
pub(crate) unsafe fn call_jit_nested(u: *mut Unit, entry: u64, arg: u64) -> Result<u64, PanicInfo> {
    let _kept = crate::zone_alloc::kept();
    // RELAX_PROFILE's sampler counts the thread's entries: one native code made (a callback
    // thread) has no enclosing entry
    let sampled = (&*u).tier1.is_some();
    if sampled {
        sampler_enter((&*u).exec_base, (&*u).exec_size);
    }
    let here = crate::domain::current();
    let r = call_jit_inner(u, entry, arg);
    if r.is_err() {
        if crate::domain::current() != here {
            crate::domain::select(here);
        }
        let _ = CUR_UNIT.try_with(|c| c.set(u));
    }
    if sampled {
        sampler_leave();
    }
    r
}

/// `call_jit` in the domain whose static block is at `domain` (domain.rs): the code runs on the
/// calling thread, whose domain comes back after the call.
pub unsafe fn call_jit_in(u: *mut Unit, domain: u64, entry: u64, arg: u64) -> Result<u64, PanicInfo> {
    call_jit_with_domain(u, domain, entry, arg, false)
}

pub(super) unsafe fn call_jit_with_domain(u: *mut Unit, domain: u64, entry: u64, arg: u64, initializer: bool) -> Result<u64, PanicInfo> {
    // the innermost host activity of the thread is this call, not a compile around it
    let _innermost = CompileInnermost::set(false);
    // JIT code and the runtime helpers it calls allocate in the program's heap (zone_alloc.rs)
    let _kept = crate::zone_alloc::kept();
    // the calling thread's unit for this call; the previous one comes back after it (a proc-macro
    // call into the macro world's unit must not leave this thread's lazy stubs pointing there,
    // and never another thread's: CUR_UNIT is the thread's own)
    owner::pure_note(owner::PURE_BG_JIT);
    owner::forbid_in_publish("jit", u32::MAX);
    let prev = CUR_UNIT.try_with(|c| c.replace(u)).unwrap_or(std::ptr::null_mut());
    adopt_runtime_unit(u);
    window_tls_block();
    let sampled = (&*u).tier1.is_some();
    if sampled {
        sampler_enter((&*u).exec_base, (&*u).exec_size);
    }
    // a nested call (into another unit's world) leaves the thread's domain as it found it. A call
    // in the domain the thread is in does not enter it again (that re-registers the thread and
    // re-selects the same heap under the registry lock). A call that returned put back whatever
    // it switched; after a panic or fault the domain is checked, not assumed: it unwound past the
    // restores of the nested calls it crossed. Putting the domain back only selects it: the
    // thread was registered there when it entered, so a restore adds no registration. A constant
    // or static initializer (`call_jit_initializer`) borrows the compiler's thread: it registers
    // it only for the call and retires that registration after (domain::enter_initializer), so a
    // proc-macro return or a failed call leaves no stale thread in the domain.
    let here = crate::domain::current();
    let r = if initializer {
        let _scope = crate::domain::enter_initializer(domain, here);
        call_jit_inner(u, entry, arg)
    } else {
        let switch = domain != here;
        if switch { crate::domain::enter(domain); }
        let r = call_jit_inner(u, entry, arg);
        if switch || (r.is_err() && crate::domain::current() != here) {
            crate::domain::select(here);
        }
        r
    };
    if sampled {
        sampler_leave();
    }
    let _ = CUR_UNIT.try_with(|c| c.set(prev));
    r
}

pub(super) unsafe fn call_jit_inner(u: *mut Unit, entry: u64, arg: u64) -> Result<u64, PanicInfo> {
    let ctx = ctx_ptr();
    let saved_ctx = [*ctx, *ctx.add(1)];
    // the thread's fault-safe depth at this recovery point: a fault contained inside FaultSafe
    // code (or a panic or hang that leaves through it) resumes here past the guard's drop, so the
    // depth is put back below; left raised, every later host-code fault on the thread would be
    // contained (JITSAFE fix 7)
    let safe_depth = FAULT_SAFE.try_with(|c| c.get()).unwrap_or(0);
    let enter: rt_fn_ty!(fn(u64, u64, *mut u64) -> u64) = std::mem::transmute((&*u).enter as usize);
    // Hosted under the JIT, `catch_unwind` is the outer runtime's recovery point: only its return
    // puts the thread's outer recovery context back. A panic of the code `enter` runs leaves
    // through `Unit::leave`, past its runtime entry's `host_boundary`, so that context stays on
    // frames the jump cut away and the next panic of this crate's own code lands there (pc 0).
    // This recovery point returns normally after any such jump, which puts the context back.
    #[cfg(relax)]
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| enter(entry, arg, ctx))).unwrap_or_else(|p| std::panic::resume_unwind(p));
    #[cfg(not(relax))]
    let r = enter(entry, arg, ctx);
    *ctx = saved_ctx[0];
    *ctx.add(1) = saved_ctx[1];
    let _ = FAULT_SAFE.try_with(|c| c.set(safe_depth));
    if r == LEAVE_RUN_ENDED {
        note_abandoned_frames(false);
        return Err(PanicInfo { kind: RUN_ENDED_KIND.to_string(), message: String::new(), site: u64::MAX, frames: Vec::new(), fault_addr: 0, location: String::new() });
    }
    if r != 0 {
        // a fault or watchdog hang the handler contained: its report and policy run here
        materialize_fault();
    }
    if r == 0 {
        Ok(0)
    } else {
        let p = PANIC.with(|p| p.borrow_mut().take());
        Err(p.unwrap_or(PanicInfo { kind: "unknown".to_string(), message: String::new(), site: u64::MAX, frames: Vec::new(), fault_addr: 0, location: String::new() }))
    }
}

/// A call's deadline: the call is unwound as a hang `ms` after it started (0: none).
pub fn watchdog(ms: u64) -> u64 {
    watch(ms, None)
}

/// A test's watch: the test is unwound as a hang once it made no progress for `ms` (Stall),
/// however long it runs while it progresses (0: none).
pub fn watchdog_stall(ms: u64) -> u64 {
    watch(0, if ms == 0 { None } else { Some(crate::zone_alloc::kept_with(|| Stall::new(ms))) })
}

/// One worker serves all deadlines and stall watches, including enclosing guards on the same
/// thread. No thread creation per guard, and no polling instructions in compiled code.
pub(super) fn watch(deadline_ms: u64, stall: Option<Stall>) -> u64 {
    let deadline = if deadline_ms == 0 { None } else { std::time::Instant::now().checked_add(std::time::Duration::from_millis(deadline_ms)) };
    WATCHDOG_START.call_once(|| {
        { let _k = crate::zone_alloc::kept();
        let _ = crate::run_threads::spawn("run-watchdog", || {
            crate::run_threads::on_end(|| WATCHDOG_WAKE.notify_all());
            let mut calls = WATCHDOG_CALLS.lock().unwrap_or_else(|e| e.into_inner());
            while !crate::run_threads::ending() {
                if calls.is_empty() {
                    calls = WATCHDOG_WAKE.wait(calls).unwrap_or_else(|e| e.into_inner());
                    continue;
                }
                let now = std::time::Instant::now();
                for call in calls.iter() {
                    if let Some(s) = &call.stall {
                        s.observe(now);
                    }
                    if call.expiry().is_some_and(|d| now >= d) && !call.hit.load(Ordering::Acquire) {
                        os::thread::kick(call.target);
                    }
                }
                calls = WATCHDOG_WAKE.wait_timeout(calls, std::time::Duration::from_millis(5)).unwrap_or_else(|e| e.into_inner()).0;
            }
        });
        }
    });
    let call = crate::zone_alloc::kept_with(|| std::sync::Arc::new(WatchdogCall {
        token: WATCHDOG_ID.fetch_add(1, Ordering::Relaxed),
        target: os::thread::current(),
        deadline,
        deadline_ms,
        stall,
        parent: WATCHDOG_STACK.with(|s| s.borrow().last().cloned()),
        hit: AtomicBool::new(false),
    }));
    let token = call.token;
    WATCHDOG_STACK.with(|s| s.borrow_mut().push(call.clone()));
    WATCHDOG_CURRENT.with(|c| c.set(std::sync::Arc::as_ptr(&call)));
    if call.deadline.is_some() || call.stall.is_some() {
        crate::zone_alloc::kept_with(|| WATCHDOG_CALLS.lock().unwrap_or_else(|e| e.into_inner()).push(call));
        WATCHDOG_WAKE.notify_one();
    }
    token
}

pub(super) fn watchdog_remove(token: u64) {
    WATCHDOG_STACK.with(|s| {
        let mut stack = s.borrow_mut();
        if stack.last().is_some_and(|c| c.token == token) {
            WATCHDOG_CURRENT.with(|c| c.set(if stack.len() > 1 { std::sync::Arc::as_ptr(&stack[stack.len() - 2]) } else { std::ptr::null() }));
            stack.pop();
        }
    });
    WATCHDOG_CALLS.lock().unwrap_or_else(|e| e.into_inner()).retain(|c| c.token != token);
    WATCHDOG_EXPIRED.with(|t| { if t.get() == token { t.set(0); } });
}

pub fn watchdog_done() {
    if let Some(token) = WATCHDOG_STACK.with(|s| s.borrow().last().map(|c| c.token)) {
        watchdog_remove(token);
    }
}

/// Attribute methods and closures to their declaration module, not their callers.
pub(super) fn exec_metadata(prog: &Program, d: DefId, name: String) -> relax_codegen::exec_census::Metadata {
    let def = prog.def(d);
    let module = &prog.mods[prog.mods[def.scope as usize].normal as usize];
    relax_codegen::exec_census::Metadata {
        name,
        krate: prog.syms.str(prog.crates[def.krate as usize].name).to_owned(),
        module: prog.def_path(module.def),
        initializer: match def.kind { DefKind::Static => "static-initializer", DefKind::Const | DefKind::AssocConst => "const-initializer", _ => "" },
    }
}

/// Diagnostic metadata is read only in a unit call (the slot table is the owner's).
pub(super) unsafe fn cost_name(up: *mut Unit, id: u32) {
    if !relax_codegen::fncost::enabled() && !relax_codegen::warm::enabled() { return; }
    let f = &(&*up).fns[id as usize];
    relax_codegen::fncost::name(id, &f.name);
    if relax_codegen::warm::enabled() { relax_codegen::warm::name(id, &crate::syms::stable_fn_name(&*up, id)); }
    if let FnKey::Inst(d, args) = &f.key {
        relax_codegen::fncost::instance(id, d.0, &args.iter().map(|t| t.0).collect::<Vec<_>>());
    }
}

/// Compiles one slot (type check, lower, optimise, codegen) and installs it. Called
/// from the lazy stub on first call, and directly for eager compilation and patches.
pub unsafe fn compile_slot(up: *mut Unit, id: u32) -> u64 {
    let _z = crate::zone_alloc::compiler();
    let _job = compile_job();
    // a signal for a program handler that comes meanwhile waits for the compile's end (os/progsig.rs)
    let _signals = compiling(id);
    // JIT code that runs inside a compile comes through call_jit_in; a lazy call from anything
    // else is an interruption (rt_compile_in)
    let _innermost = CompileInnermost::set(true);
    test_signal_in_compile(up, id);
    let code = ensure_sufficient_stack(|| {
        test_stack_in_compile(up, id);
        compile_slot_on_stack(up, id)
    });
    // a program thread compiles in bursts: its chunks go back between them (frees from other
    // threads into them are taken then; at most twice a second)
    crate::zone_alloc::compiler_hand_back_idle();
    code
}

/// First compiles the program asked for (lazy stubs hit, not speculation): what the settle waits on.
pub fn demand_compiled() -> u64 {
    COMPILED_FNS.load(Ordering::Relaxed).saturating_sub(SPEC_FNS.load(Ordering::Relaxed))
}

/// Display-only snapshot. Never wait for a compiler or call the owner thread to draw
/// progress: a busy queue is reported as busy and sampled again on the next tick.
#[cfg(unix)]
pub(crate) fn compile_progress() -> (Option<usize>, u64) {
    (Some(queue::counts()[..5].iter().sum()), STARTUP_COMPILES.load(Ordering::Relaxed))
}

/// Installation precedes releasing O3 reader pins. Wake reclamation at both boundaries,
/// including failed builds, so the last job cannot leave its inputs held until another build.
pub fn reclaim_generation() -> u64 {
    COMPILED_FNS.load(Ordering::Relaxed) + TIER1_INSTALLS.load(Ordering::Relaxed)
        + TIER1_FINISHED.load(Ordering::Relaxed) + BUILD_GEN.load(Ordering::Relaxed)
}

/// A compile job in progress (outermost guard per thread counts).
pub struct JobGuard;

/// Starts a compile job: waits while an allocator swap is in progress.
pub fn compile_job() -> JobGuard {
    let g = job_gate();
    // the outermost job of the thread is a `compile` span of the timeline / prof stream
    if JOB_DEPTH.with(|d| d.get()) == 1 && crate::inspect::timeline::recording() && !JOB_SPAN.with(|s| s.replace(true)) {
        crate::inspect::timeline::push(crate::inspect::timeline::Kind::SpanBegin, "compile", 0, 0);
    }
    g
}

pub(super) fn job_gate() -> JobGuard {
    if JOB_DEPTH.with(|d| {
        let n = d.get();
        d.set(n + 1);
        n
    }) > 0
    {
        return JobGuard;
    }
    loop {
        BG_ACTIVE.fetch_add(1, Ordering::SeqCst);
        // the thread that paused the jobs compiles what it calls itself (its own allocator swap
        // or fork code after the risky moment): it does not wait for its own resume; the owner
        // never waits here (while paused it serves only the pauser's requests: owner.rs pick)
        if !BG_PAUSE.load(Ordering::SeqCst) || BG_PAUSER.load(Ordering::SeqCst) == me() || owner::is_owner() {
            job_rows::counted(true);
            return JobGuard;
        }
        BG_ACTIVE.fetch_sub(1, Ordering::SeqCst);
        let _budget = crate::pool::suspend();
        // A job never starts while an allocator swap is in progress, however long the swap
        // takes: it would allocate from the zone the swap is re-registering (a wall-clock
        // escape here turned a slow machine into a crash). The thread that began the swap
        // passes above (a callback into its own swap code), so the swap can finish. The loop
        // counts the job again and re-checks: a pause that began meanwhile holds it too.
        let _w = crate::waits::begin(crate::waits::Kind::Futex, &BG_CV as *const _ as u64, 0, "job gate");
        let mut g = BG_MX.lock().unwrap_or_else(|e| e.into_inner());
        while BG_PAUSE.load(Ordering::SeqCst) {
            g = BG_CV.wait_timeout(g, std::time::Duration::from_millis(50)).map(|x| x.0).unwrap_or_else(|e| e.into_inner().0);
        }
    }
}

/// A thread waiting for its work on the owner (owner::call) is not a running compile job
/// meanwhile: an allocator swap or a fork waits for the running ones, and the owner serves the
/// pauser.
pub(crate) struct JobIdle(pub(super) bool);

impl JobIdle {
    pub(crate) fn enter() -> JobIdle {
        // The thread counts once, for its outermost job, and is lifted for the wait at any depth
        // (once: a wait inside a wait is lifted already). Lifted at depth 1 only, a job inside a
        // job -- a check ahead's wait for a helper under a speculative build, a lazy compile
        // under a compile -- stayed counted while it waited, and a pause waited for it while it
        // waited for what the pause held back (an owner request: only the pauser's are served).
        let held = JOB_DEPTH.try_with(|d| d.get() > 0).unwrap_or(false) && JOB_LIFTED.try_with(|l| !l.replace(true)).unwrap_or(false);
        if held {
            job_rows::counted(false);
            BG_ACTIVE.fetch_sub(1, Ordering::SeqCst);
        }
        JobIdle(held)
    }
}

impl Drop for JobIdle {
    fn drop(&mut self) {
        if !self.0 {
            return;
        }
        // A job that began goes on while a pause only drains: what it holds (a function's
        // in-flight mark) may be what the owner waits for, and the pause waits for the owner
        // (the allocator swap hung for good on that, 10-31). Only a pause that has drained holds it.
        loop {
            BG_ACTIVE.fetch_add(1, Ordering::SeqCst);
            if !BG_DRAINED.load(Ordering::SeqCst) || BG_PAUSER.load(Ordering::SeqCst) == me() || owner::is_owner() {
                let _ = JOB_LIFTED.try_with(|l| l.set(false));
                job_rows::counted(true);
                return;
            }
            BG_ACTIVE.fetch_sub(1, Ordering::SeqCst);
            let _budget = crate::pool::suspend();
            let mut g = BG_MX.lock().unwrap_or_else(|e| e.into_inner());
            while BG_DRAINED.load(Ordering::SeqCst) {
                g = BG_CV.wait_timeout(g, std::time::Duration::from_millis(50)).map(|x| x.0).unwrap_or_else(|e| e.into_inner().0);
            }
        }
    }
}

/// A compile job's sleep that waits for no owner request (a poll): the job is not running meanwhile
/// (JobIdle), so an allocator swap or a fork never waits for it -- what the poll waits for may be
/// held up by that very swap (a job polling for quiet compiles, while the jobs the swap parked keep
/// their startup-compile counts, waited for the swap's whole length: the swap for it, forever).
pub(crate) fn job_sleep(d: std::time::Duration) {
    let _budget = crate::pool::suspend();
    let _idle = JobIdle::enter();
    std::thread::sleep(d);
}

/// The thread compile jobs are paused for (an allocator swap, a fork), 0: none.
pub(crate) fn paused_for() -> u64 {
    // Only the pauser's requests are served while the jobs are paused, for as long as the pause
    // lasts: serving others after a time limit ran compile work inside the swap.
    if BG_PAUSE.load(Ordering::SeqCst) { BG_PAUSER.load(Ordering::SeqCst) } else { 0 }
}

impl Drop for JobGuard {
    fn drop(&mut self) {
        let outer = JOB_DEPTH.with(|d| {
            let n = d.get() - 1;
            d.set(n);
            n == 0
        });
        if outer {
            job_rows::counted(false);
            BG_ACTIVE.fetch_sub(1, Ordering::SeqCst);
            if JOB_SPAN.with(|s| s.replace(false)) {
                crate::inspect::timeline::push(crate::inspect::timeline::Kind::SpanEnd, "compile", 0, 0);
            }
        }
    }
}

/// Holds new compile jobs at their start and waits for running ones to finish (no time limit),
/// for `what`: an allocator swap, a plain fork (relax_fork), a unit's retirement.
pub(super) fn pause_compile_jobs(what: &str, trace: bool) {
    let t0 = std::time::Instant::now();
    let mine = if JOB_DEPTH.with(|d| d.get()) > 0 { 1 } else { 0 };
    take_pause_turn(mine);
    BG_PAUSER.store(me(), Ordering::SeqCst);
    BG_PAUSE.store(true, Ordering::SeqCst);
    // the jobs running, and the owner's work (unless it is serving the pauser's own request)
    // Every running job must reach its end before the swap goes on: a job that frees memory
    // while the zone is re-registered corrupts the heap. Waiting is the only safe answer, so a
    // long wait is logged (the jobs, what they wait for), never cut short.
    let mut next_log = 5000u128;
    let mut told = false;
    let busy = || BG_ACTIVE.load(Ordering::SeqCst) > mine || owner::busy_for_other(me());
    // the jobs it waits for may need a token
    let _budget = crate::pool::suspend();
    loop {
        #[cfg(test)]
        {
            let mut looks = PAUSE_LOOKS.0.lock().unwrap_or_else(|e| e.into_inner());
            *looks += 1;
            PAUSE_LOOKS.1.notify_all();
        }
        if !busy() {
            // nothing runs: from here a job that comes back from waiting holds too (JobIdle),
            // and one that came back just now is seen by the second look
            BG_DRAINED.store(true, Ordering::SeqCst);
            if !busy() {
                break;
            }
            BG_DRAINED.store(false, Ordering::SeqCst);
            BG_CV.notify_all();
        }
        if t0.elapsed().as_millis() >= next_log {
            next_log += 5000;
            if t0.elapsed().as_secs() >= 30 && !std::mem::replace(&mut told, true) {
                crate::inspect::say_why_hung(&format!("the {} waits", what));
            }
            eprintln!("relax: the {} waits for compile jobs ({:.0} s): jobs active {} ({}), owner busy for another thread {} ({}); queued: {}",
                what, t0.elapsed().as_secs_f64(), BG_ACTIVE.load(Ordering::SeqCst), job_rows::describe(), owner::busy_for_other(me()), owner::serving_note(), owner::queued_detail());
        }
        std::thread::sleep(std::time::Duration::from_micros(200));
    }
    if trace {
        eprintln!("relax: allocator swap: compile jobs parked in {:.1} ms", t0.elapsed().as_secs_f64() * 1000.0);
    }
}

pub(super) fn resume_compile_jobs(_trace: bool) {
    {
        let _g = BG_MX.lock().unwrap_or_else(|e| e.into_inner());
        BG_DRAINED.store(false, Ordering::SeqCst);
        BG_PAUSE.store(false, Ordering::SeqCst);
        BG_PAUSER.store(0, Ordering::SeqCst);
    }
    BG_CV.notify_all();
    // requests other threads queued during the pause: the owner sleeps until woken (it served
    // only the pauser meanwhile), so a pause that ended without waking it left them queued until
    // some later request came (a domain thread and a test hung on a node with the owner idle)
    owner::resume();
    end_pause_turn();
}

/// phase 0: an allocator swap begins (park compile jobs); 1: it is done (resume). Called by
/// the program on its own thread, outside any compile job of that thread.
pub fn allocator_swap(phase: u32) {
    let trace = std::env::var("RELAX_TRACE").map_or(false, |v| v.split(',').any(|x| x == "startup"));
    if phase == 0 {
        pause_compile_jobs("allocator swap", trace);
        // the compiler leaves the default zone before it becomes the program's new allocator
        crate::zone_alloc::use_own_zone();
        SWAP_T0.store(wall_ns(), Ordering::Relaxed);
    } else {
        resume_compile_jobs(trace);
        if trace {
            let ns = wall_ns().saturating_sub(SWAP_T0.load(Ordering::Relaxed));
            eprintln!("relax: allocator swap: compile jobs resumed after {:.1} ms", ns as f64 / 1e6);
        }
    }
}

pub(super) extern "C" fn relax_allocator_swap(phase: u32) {
    crate::jit::host_boundary("relax_allocator_swap", move || {
        allocator_swap(phase);
    })
}

/// For a compiler this one runs (`makepad test` of relax-compiler): whether `pc` is this runtime's
/// JIT code. That compiler's stack walks (inspect/threads.rs x64_walk) meet this code in every
/// frame of its own, and step it as JIT code (by its frame records).
pub(super) extern "C" fn relax_host_jit_code(pc: u64) -> u32 {
    in_jit_code(pc) as u32
}

/// For a compiler this one runs: the bounds [lo, hi) of this runtime's JIT function or glue holding
/// `pc`, into `out[0..2]` (1), or 0 (none, or the code tables stay locked). That compiler's walk of
/// a thread blocked in a syscall, which gives sp and pc only, finds this code's frame record by the
/// call into these bounds (inspect/cfi.rs rbp_of_its_call). Never waits on the tables' lock: the
/// thread walked may be the one writing them.
pub(super) extern "C" fn relax_host_code_bounds(pc: u64, out: *mut u64) -> u32 {
    let u = cur_unit();
    if u.is_null() {
        return 0;
    }
    for _ in 0..1000 {
        let bounds = match unsafe { &*u }.code.try_read() {
            Ok(t) => t.code_bounds(pc),
            Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner().code_bounds(pc),
            Err(std::sync::TryLockError::WouldBlock) => {
                std::thread::yield_now();
                continue;
            }
        };
        let Some((lo, hi)) = bounds else { return 0 };
        unsafe {
            *out = lo;
            *out.add(1) = hi;
        }
        return 1;
    }
    0
}

/// For a compiler this one runs: the return address of this runtime's program stack switch
/// (relax_base::stack), which that compiler's walks step by the switch record.
pub(super) extern "C" fn relax_host_switch_return_pc() -> u64 {
    crate::stack::switch_return_pc()
}

/// The program's std::process::exit on Windows (Relax std process_windows.rs): the end of the
/// process without the exiting thread's fiber-local destructors (os::proc::exit): ExitProcess ran
/// them into JIT code whose lazy compile waited forever for the unit lock of a thread ExitProcess
/// had already ended (Amp never exited after its window closed).
pub extern "C" fn __relax_exit(code: i32) {
    crate::domain::exit_current(code);
    let code = crate::check::finish_test_deps(code);
    let code = crate::check::finish_app_check(code);
    crate::harness::live::plain_ended(code);
    // a run past a JIT error ends with the JIT error's verdict, not the program's code
    let code = crate::hot_failure::verdict(code).code();
    crate::tui::exit_code(code);
    os::proc::exit(code)
}

#[cfg(unix)]
pub(super) extern "C" fn recorded_exit(code: i32) -> ! {
    // an app domain's exit ends that domain only (domain.rs)
    crate::domain::exit_current(code);
    let code = crate::check::finish_test_deps(code);
    let code = crate::check::finish_app_check(code);
    crate::harness::live::plain_ended(code);
    // a run past a JIT error ends with the JIT error's verdict, not the program's code
    let code = crate::hot_failure::verdict(code).code();
    crate::tui::exit_code(code);
    os::proc::exit(code)
}

/// The `#[global_allocator]` static binary crate `krate` links (rustc_metadata creader
/// inject_allocator_crate: its own, else its dependencies'): None, the default allocator.
pub fn global_allocator_linked_by(prog: &crate::program::Program, krate: u32) -> Option<DefId> {
    (0..prog.defs.len() as u32).map(DefId).find(|&d| {
        let def = prog.def(d);
        def.kind == DefKind::Static && prog.crate_sees(krate, def.krate) && prog.item_defs.get(&(def.file, def.item.0)) == Some(&d) && {
            let ast = &prog.files[def.file as usize].ast;
            crate::lang_items::has_attr(prog, def.file, ast.list(ast.item(def.item).attrs), "global_allocator")
        }
    })
}

/// The `#[global_allocator]` static of program `prog`: the one its binary links, the root crate
/// (its main's, or the one test target a `makepad test` process runs out of its package's test
/// graph, run.rs --subject: each target links its own, as each is a binary of its own under
/// cargo). An auxiliary unit's program (`aux`, the proc-macro world) links none: its macros run
/// on the host's allocator, as they run inside rustc.
pub fn global_allocator_static_of(prog: &crate::program::Program, aux: bool) -> Option<DefId> {
    if aux { return None; }
    global_allocator_linked_by(prog, crate::layout::root_crate())
}

/// A job the worker was admitted for a moment ago (its admission was its checkpoint).
pub(super) fn run_job(job: queue::Job) {
    set_worker(!matches!(job, queue::Job::Ahead(..)));
    match job {
        queue::Job::Ahead(front, work) => { let _mem = crate::memstat::tag(crate::memstat::Tag::Typeck); run_ahead(front, work); },
        queue::Job::O2(unit, id, kind) => { let _mem = crate::memstat::tag(crate::memstat::Tag::Opt); run_o2(unit, id, kind); }
        queue::Job::O3(entry) => { let _mem = crate::memstat::tag(crate::memstat::Tag::Tier1); run_o3(entry); }
        queue::Job::Spec(unit, id) => { let _mem = crate::memstat::tag(crate::memstat::Tag::Codegen); run_spec(unit, id); },
        queue::Job::Reach(unit, id, _) => {
            let _mem = crate::memstat::tag(crate::memstat::Tag::Codegen);
            set_worker(true);
            if !run_reach(unit, id) {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
        queue::Job::Tick => run_tick(),
        queue::Job::Check(batch) => { let _mem = crate::memstat::tag(crate::memstat::Tag::Typeck); crate::check::run_check_slice(batch); }
    }
}

/// `n` jobs of a check's `batch` on the queue (check.rs queued_map).
pub(crate) fn queue_check(batch: &std::sync::Arc<crate::check::CheckBatch>, n: usize) {
    for _ in 0..n { queue::push(queue::Job::Check(batch.clone()), wall_ns()); }
}

/// Something waits for the check beside the program: its jobs run in the waiter's class.
pub(crate) fn promote_checks() {
    queue::promote_checks();
}

pub(super) fn tick_delay() -> std::time::Duration {
    tick_delay_for(pgo_counting(), W0_IDLING.load(Ordering::Relaxed), || !crate::borrowck::lazy::worker_parked())
}

/// The first O3 worker's next poll. An idle one still polls at TIER1_POLL while the borrow
/// checker has work: a verdict it records wakes nobody, and the sweep that acts on it (the
/// verified rebuild of code that ran unverified) would wait out an idle second.
pub(super) fn tick_delay_for(counting: bool, idle: bool, verdicts_coming: impl FnOnce() -> bool) -> std::time::Duration {
    if counting { PGO_POLL }
    else if idle && !verdicts_coming() { W0_IDLE }
    else { TIER1_POLL }
}

pub(super) fn run_tick() {
    if TIER_UNIT.load(Ordering::Acquire).is_null() && SPEC_UNIT.load(Ordering::Acquire).is_null() {
        W0_IDLING.store(true, Ordering::Relaxed);
        return;
    }
    crate::lifeline::beat();
    crate::inspect::tierlog::drain();
    sweep_verdicts();
    rearm_bailed(TIER_UNIT.load(Ordering::Acquire));
    unsafe { ahead_o3_tick(TIER_UNIT.load(Ordering::Acquire)) };
    pgo_poll();
    queue::cleanup_ahead();
    drain_pending_stub_arms();
    drain_slow_base();
    settle_tier_tick();
    note_startup_calls();
    if records_due() { drain_records_bounded(); }
    o2_offer_hottest();
    let now = w0_activity();
    let mut state = TICK_STATE.lock().unwrap_or_else(|e| e.into_inner());
    if state.0 == now { state.1 = state.1.saturating_add(1); } else { *state = (now, 0); }
    W0_IDLING.store(state.1 >= W0_QUIET, Ordering::Relaxed);
}

pub(super) fn compile_checkpoint() {
    if !queue::takes_jobs() { return; }
    crate::pool::checkpoint();
}
