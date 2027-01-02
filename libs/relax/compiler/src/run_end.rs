//! A run's end in place: what a restart in the same process does before the next run starts. The
//! program's threads end (`domain::end_run`), what compiles for it stops, the run's own threads go
//! (`run_threads`) with what they hold in thread-locals, the unit goes with its code and data, and
//! every static a run wrote is back to what a fresh process has (`reset_statics` of each module).
//! What stays is the process: its main loop, the window, the GPU device, the host's threads.

use crate::jit::Unit;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// How long the run's own threads get to see the end. A compile between two of its points is what
/// takes the time.
const THREADS_GRACE: Duration = Duration::from_secs(10);
/// How often the end says which compile jobs it still waits for (it waits them out: they read the
/// unit and the statics it puts back).
const WORKERS_REPORT: Duration = Duration::from_secs(5);
/// How long the program's threads get.
const PROGRAM_GRACE: Duration = Duration::from_secs(5);

pub struct Ended {
    pub program: crate::domain::RunEnd,
    /// The run's own threads that did not end in time, by name.
    pub stayed: Vec<String>,
    /// ms: the code's end and the program's threads; the cache's write; the run's threads and the
    /// compile workers; the unit; the owner thread and the statics.
    pub ms: [f64; 5],
}

/// A restart is on its way: from here to the next run's start.
static RESTARTING: AtomicBool = AtomicBool::new(false);

pub fn restarting() -> bool {
    RESTARTING.load(Ordering::Acquire)
}

/// Runs ended in place, counted as each restart takes its run (before that run's end); nothing
/// lowers it.
static ENDS: AtomicU64 = AtomicU64::new(0);
/// The count of runs ended in place when the run going now began: the restart that started it
/// sets it, before the next run's boot.
static THIS_RUN: AtomicU64 = AtomicU64::new(0);

/// The run going now, as `ended_in_place` takes it: read where the run's host threads start (the
/// host's compile thread), before any restart can take that run.
pub fn run_gen() -> u64 {
    THIS_RUN.load(Ordering::Acquire)
}

/// A restart took the run `gen` names (`run_gen`): that run ends in place, or ended, and the
/// restart starts the run after it. Unlike `restarting`, which clears before the next run's boot,
/// nothing clears it: the host's compile thread, slow on a loaded box, read `restarting` after a
/// relaunch in the next run's boot had cleared it, took the end for its run's own failure and ended
/// the run with no next one (the restart fixture's "boot-no-next-run" in CI, 11-21).
pub fn ended_in_place(gen: u64) -> bool {
    ENDS.load(Ordering::Acquire) != gen
}

/// What the run before this one left for it (reload.rs next_run_env: the recovery record, the
/// state, the edit's save time), for a run started in place: the restart hands it over here. The
/// process's environment is never written for it: the host's threads and the C code they run read
/// the environment meanwhile, and a write under a read is undefined.
static HANDED: std::sync::Mutex<Option<Vec<(&'static str, Option<std::ffi::OsString>)>>> = std::sync::Mutex::new(None);

/// A restart in place is not over: its end runs, the next run boots, or that run (started in
/// place) still waits for its app check, which may end it in place (`check_failed`). The pending
/// edits are back to none at the end already (`live` reads both: devhub's relaunch said a
/// restart was done whose run then failed its check).
pub fn unfinished() -> bool {
    restarting() || crate::run::booting() || (started_in_place() && crate::check::app_check_running())
}

/// The input `name` of next_run_env as this run has it: from the run before it in this process
/// (`restart`), or for the process's first run from the environment its starter gave it.
pub fn run_input(name: &str) -> Option<std::ffi::OsString> {
    match &*HANDED.lock().unwrap_or_else(|e| e.into_inner()) {
        Some(handed) => handed.iter().find(|(n, _)| *n == name).and_then(|(_, v)| v.clone()),
        None => std::env::var_os(name),
    }
}

/// This run was started in place, by a restart in this process (`run_input` reads its hand-over).
pub fn started_in_place() -> bool {
    HANDED.lock().unwrap_or_else(|e| e.into_inner()).is_some()
}

/// # Safety
/// `up` is the running unit, or null for a run whose boot ended without one (its build failed);
/// nothing of the run is called after this.
pub unsafe fn end(up: *mut Unit, grace: Duration) -> Ended {
    let t = Instant::now();
    let mut ms = [0.0; 5];
    let mut mark = {
        let mut last = t;
        move || {
            let now = Instant::now();
            let d = now.duration_since(last).as_secs_f64() * 1e3;
            last = now;
            d
        }
    };
    crate::run_threads::run_ends();
    crate::inspect::events::run_ends();
    // (a compile job running the program's initializer loses its code next: no error of the program)
    crate::jit::COMPILE_ERRORS_FATAL.store(false, Ordering::Relaxed);
    let program = crate::domain::end_run(up, grace);
    crate::run::host_end_app();
    if let Some((native, _)) = NATIVE_END.get() {
        native();
    }
    ms[0] = mark();
    crate::run::summary("restart");
    crate::owner::end_exit();
    ms[1] = mark();
    crate::run::end_console();
    crate::jit::stop_compiling();
    let stayed = crate::run_threads::end_all(THREADS_GRACE);
    crate::jit::stop_queue_workers(WORKERS_REPORT);
    crate::pool::retire_idle();
    makepad_cpu_budget::end_run();
    ms[2] = mark();
    // from here the process's own threads are not at the run's state
    let gate = crate::run_threads::reset_gate();
    crate::pmhost::free_world();
    // (the owner's posted tasks are the run's: none runs on its unit once it retires)
    crate::owner::void_posts();
    crate::domain::keep_left();
    let up = crate::run::take_run_unit();
    if !up.is_null() {
        // (a program's thread in a native call asks for its unit when it is kicked)
        let in_it: Vec<&str> = stayed.iter().chain(program.left.iter().map(|l| &l.1)).map(String::as_str).collect();
        let no_thread_in_it = in_it.is_empty();
        if !no_thread_in_it {
            eprintln!("relax: a run's end: its unit stays in memory, threads that did not end may read it: {in_it:?}");
        }
        crate::jit::end_unit(up, no_thread_in_it);
    }
    ms[3] = mark();
    crate::owner::stop();
    reset_all();
    drop(gate);
    ms[4] = mark();
    Ended { program, stayed, ms }
}

static NATIVE_END: std::sync::OnceLock<(fn(), fn(usize, usize))> = std::sync::OnceLock::new();

/// What the crates linked into this binary hold of a run goes in `native`, called when a run's
/// threads have ended (`hal::end_run`, `script::end_run`). What they hold of one domain's heap goes
/// in `domain`, called before that heap goes, also while other programs go on.
pub fn set_native_end(native: fn(), domain: fn(usize, usize)) {
    let _ = NATIVE_END.set((native, domain));
}

/// A domain's heap is about to go.
pub(crate) fn heap_goes(heap: std::ops::Range<usize>) {
    if let Some((_, domain)) = NATIVE_END.get() {
        domain(heap.start, heap.end);
    }
}

/// Every static of a run, in the crates under this one and here, as a fresh process has it.
unsafe fn reset_all() {
    crate::jit::thread_locals_end();
    crate::reset_statics();
    relax_types::reset_statics();
    relax_front::reset_statics();
    relax_codegen::reset_statics();
    relax_backend::reset_statics();
    relax_base::reset_statics();
    relax_session::reset_statics();
    crate::cache::reset_stores();
    crate::run_threads::begin_run();
    #[cfg(any(target_os = "linux", target_vendor = "apple"))]
    leftovers::report();
    crate::zone_alloc::give_back();
}

/// The run ends and the next one starts in this process, with `state` as the app left it. From any
/// thread: this returns when the restart is on its way, and a thread of the run goes on until its
/// run's end meets it (`leave`, or the code it returns to). An error: nothing was started.
pub fn restart(why: String, state: Option<&[u8]>) -> Result<(), String> {
    end_in_place(why, state, None)
}

/// The run's app check found `errors` (check.rs start_app_check; a live session's hosted run): the
/// run ends as a restart's does, and the host waits with no run (its window on the start screen,
/// with the errors) until the next save or relaunch starts the next one. That run gets the state
/// this one was started with: a run that failed its check is not asked for its own. The edit's
/// outcome is a refusal, never the restart's or the JIT's failure (hot_failure::check_refused).
pub(crate) fn check_failed(errors: &[String], app_dirs: &[PathBuf]) -> Result<(), String> {
    let _kept = crate::zone_alloc::kept();
    let first = errors.first().map_or("", |e| e.lines().next().unwrap_or(""));
    let why = format!("its app check found {} error{}: {first}", errors.len(), if errors.len() == 1 { "" } else { "s" });
    end_in_place(why, None, Some((errors, app_dirs)))
}

/// Why the run whose app check failed ends (`check_failed`), from its end until the host takes it
/// (`take_check_failure`): the host's window goes to the start screen for that end, and its next
/// run watches the app crates for the next save.
static CHECK_FAILED: std::sync::Mutex<Option<(String, Vec<PathBuf>)>> = std::sync::Mutex::new(None);

/// The run that ends failed its app check (`check_failed`).
pub fn check_failing() -> bool {
    CHECK_FAILED.lock().unwrap_or_else(|e| e.into_inner()).is_some()
}

/// The host's next run (`MainHost::next_run`): why the run before it ended, when that run failed
/// its app check, and the folders in which a save starts the next run.
pub fn take_check_failure() -> Option<(String, Vec<PathBuf>)> {
    CHECK_FAILED.lock().unwrap_or_else(|e| e.into_inner()).take()
}

fn end_in_place(why: String, state: Option<&[u8]>, failed: Option<(&[String], &[PathBuf])>) -> Result<(), String> {
    if RESTARTING.swap(true, Ordering::AcqRel) {
        return Ok(());
    }
    let _k = crate::zone_alloc::kept();
    // (before the hand-over: a recovery this run was for ends refused, the next run is none's)
    if let Some((errors, _)) = failed {
        crate::hot_failure::check_refused(&why, errors);
    }
    let next = match crate::reload::next_run_env(state) {
        Ok(next) => next,
        Err(e) => {
            RESTARTING.store(false, Ordering::Release);
            return Err(e);
        }
    };
    let failed_check = failed.is_some();
    if let Some((_, dirs)) = failed {
        *CHECK_FAILED.lock().unwrap_or_else(|e| e.into_inner()) = Some((why.clone(), dirs.to_vec()));
    }
    // (from here the run is this restart's: `ended_in_place` says so to its threads)
    ENDS.fetch_add(1, Ordering::AcqRel);
    let spawned = std::thread::Builder::new().name("run-restart".into()).spawn(move || {
        if failed_check {
            eprintln!("relax live: the run ends in place: {why}; the next save or `session relaunch` starts the next one");
        } else {
            eprintln!("relax live: restarting ({why})");
        }
        let t = Instant::now();
        let mut next = next;
        let waited = wait_boot();
        if waited {
            eprintln!("relax live: the run's boot is over after {:.0} ms: the restart ends the run now", t.elapsed().as_secs_f64() * 1e3);
        }
        // its program barely began, failed its check, or there is no run (its build or check
        // failed, and the host waits): the state it was started with is the next run's, when
        // this end has none of its own
        if waited || failed_check || crate::run::running_unit().is_null() {
            crate::reload::carry_restore(&mut next);
        }
        crate::reload::restart_begins();
        let up = crate::run::running_unit();
        let ended = unsafe { end(up, PROGRAM_GRACE) };
        eprintln!("relax: {} ; run's threads stayed: {:?}; {:.0} ms in all: end {:.0}, cache {:.0}, threads {:.0}, unit {:.0}, statics {:.0}", ended.program.line(), ended.stayed, t.elapsed().as_secs_f64() * 1e3, ended.ms[0], ended.ms[1], ended.ms[2], ended.ms[3], ended.ms[4]);
        // what the next run reads (run_input)
        *HANDED.lock().unwrap_or_else(|e| e.into_inner()) = Some(next);
        if failed_check {
            // the sources wait for a run that passes its check (`session` lists it; devhub's
            // relaunch reads the line above)
            crate::reload::check_failed_pending(&why);
        } else {
            // the next run's boot is due before another restart can be asked for
            crate::run::boot_begins();
        }
        THIS_RUN.store(ENDS.load(Ordering::Acquire), Ordering::Release);
        RESTARTING.store(false, Ordering::Release);
        if !crate::run::host_next_run() && failed_check {
            // no host window to wait in after all: the run's code, as outside a live session
            crate::os::proc::exit(101);
        }
    });
    if let Err(e) = spawned {
        eprintln!("relax: the restart's thread did not start: {e}");
        std::process::abort();
    }
    Ok(())
}

/// How often a restart looks whether the run's boot is over (`wait_boot`).
const BOOT_LOOK: Duration = Duration::from_millis(2);

/// A restart's end waits for the run's boot (`run::booting`): until the boot hands the run to its
/// program, or returns without one, there is no program to end and the boot still builds the unit
/// the end takes away. True: it waited.
fn wait_boot() -> bool {
    wait_boot_looking(|| std::thread::sleep(BOOT_LOOK))
}

/// [`wait_boot`], calling `look` before each look again (a test learns from it that the end waits).
fn wait_boot_looking(mut look: impl FnMut()) -> bool {
    if !crate::run::booting() {
        return false;
    }
    eprintln!("relax live: the restart waits for the run's boot: its program has not started yet");
    while crate::run::booting() {
        look();
    }
    true
}

/// A thread of the program in a host call, the restart it waits for asked: it leaves the run when
/// the run's end comes, from here (the code of the call it is in may be gone by then).
pub(crate) fn leave() -> ! {
    while !crate::domain::current_is_ending() {
        std::thread::sleep(Duration::from_millis(1));
    }
    unsafe { crate::jit::leave_ended_run() }
}

/// `RELAX_LEFTOVERS=<file>` (Linux): what a run's end left in the process's statics. Their bytes
/// when `cmd_run` starts are the process's own; after each run's end every symbol whose bytes differ
/// goes in the file. tools/run/fixture/restart_in_place.py holds them against the statics a process
/// keeps on purpose: anything else is the next run seeing the last one.
#[cfg(target_os = "linux")]
pub mod leftovers {
    use std::sync::Mutex;
    extern "C" {
        static __data_start: u8;
        static _end: u8;
    }
    static START: Mutex<Option<Vec<u8>>> = Mutex::new(None);
    fn range() -> (usize, usize) {
        (std::ptr::addr_of!(__data_start) as usize, std::ptr::addr_of!(_end) as usize)
    }
    /// The process's statics as they start.
    pub fn mark() {
        if std::env::var_os("RELAX_LEFTOVERS").is_none() {
            return;
        }
        ON.store(true, std::sync::atomic::Ordering::SeqCst);
        let (lo, hi) = range();
        let bytes = unsafe { std::slice::from_raw_parts(lo as *const u8, hi - lo) }.to_vec();
        *START.lock().unwrap_or_else(|e| e.into_inner()) = Some(bytes);
        *relax_session::RESETS.lock().unwrap_or_else(|e| e.into_inner()) = Some(Vec::new());
    }
    /// `mark` ran. (A heap goes on a thread that is ending: this reads no environment there.)
    static ON: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    static GONE: Mutex<Vec<(usize, usize)>> = Mutex::new(Vec::new());
    /// A domain's heap went: from here its addresses stay unmapped and no later heap gets them, so
    /// whatever still reads it faults. Its range for `report`: no static may point there.
    pub(crate) fn heap_gone(base: usize, size: usize) {
        if !ON.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        extern "C" {
            fn mmap(addr: *mut u8, len: usize, prot: i32, flags: i32, fd: i32, off: i64) -> *mut u8;
        }
        // PROT_NONE; MAP_PRIVATE | MAP_FIXED | MAP_ANONYMOUS | MAP_NORESERVE
        unsafe { mmap(base as *mut u8, size, 0, 0x02 | 0x10 | 0x20 | 0x4000, -1, 0) };
        GONE.lock().unwrap_or_else(|e| e.into_inner()).push((base, size));
    }
    /// (value, size, name offset) of each object symbol of this binary.
    fn symbols(elf: &[u8]) -> Vec<(u64, u64, String)> {
        let u16at = |o: usize| u16::from_le_bytes(elf[o..o + 2].try_into().unwrap()) as usize;
        let u32at = |o: usize| u32::from_le_bytes(elf[o..o + 4].try_into().unwrap()) as usize;
        let u64at = |o: usize| u64::from_le_bytes(elf[o..o + 8].try_into().unwrap());
        let (shoff, shentsize, shnum) = (u64at(0x28) as usize, u16at(0x3a), u16at(0x3c));
        let mut out = Vec::new();
        for i in 0..shnum {
            let sh = shoff + i * shentsize;
            if u32at(sh + 4) != 2 {
                continue;
            }
            let (off, size, link) = (u64at(sh + 0x18) as usize, u64at(sh + 0x20) as usize, u32at(sh + 0x28));
            let strs = u64at(shoff + link * shentsize + 0x18) as usize;
            for k in 0..size / 24 {
                let e = off + k * 24;
                if elf[e + 4] & 0xf != 1 {
                    continue;
                }
                let n = strs + u32at(e);
                let len = elf[n..].iter().position(|&b| b == 0).unwrap_or(0);
                out.push((u64at(e + 8), u64at(e + 16), String::from_utf8_lossy(&elf[n..n + len]).into_owned()));
            }
        }
        out
    }
    /// The symbols that differ from `mark` and were not restored, in the file: `name size`.
    pub fn report() {
        let Some(path) = std::env::var_os("RELAX_LEFTOVERS") else { return };
        let start = START.lock().unwrap_or_else(|e| e.into_inner());
        let Some(start) = start.as_ref() else { return };
        let Ok(elf) = std::fs::read("/proc/self/exe") else { return };
        // the load address: an object symbol's value against where the binary's mapped
        let maps = std::fs::read_to_string("/proc/self/maps").unwrap_or_default();
        let exe = std::fs::read_link("/proc/self/exe").unwrap_or_default();
        let base = maps.lines().find(|l| l.ends_with(exe.to_str().unwrap_or("?"))).and_then(|l| u64::from_str_radix(l.split('-').next()?, 16).ok()).unwrap_or(0);
        let (lo, hi) = range();
        let restored = relax_session::RESETS.lock().unwrap_or_else(|e| e.into_inner()).replace(Vec::new()).unwrap_or_default();
        let gone = GONE.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let mut lines = String::new();
        for (value, size, name) in symbols(&elf) {
            let at = (base + value) as usize;
            if size == 0 || at < lo || at + size as usize > hi {
                continue;
            }
            let (now, then) = unsafe { (std::slice::from_raw_parts(at as *const u8, size as usize), &start[at - lo..at - lo + size as usize]) };
            if now != then && !restored.iter().any(|&(a, n)| at < a + n && a < at + size as usize) {
                lines.push_str(&format!("{name} {size}\n"));
            }
            // (a restored static's padding holds whatever the stack held; these only name addresses)
            let restored_here = restored.iter().any(|&(a, n)| at < a + n && a < at + size as usize);
            // (the compiler's own arena names its own blocks alone, and four of its 16-bit free masks
            // side by side read as an address)
            let compilers = name.contains("10zone_alloc8compiler7DEFAULT");
            if !gone.is_empty() && !restored_here && !compilers && !name.contains("5waits5TABLE") && !name.contains("6domain3LOW") {
                let words = unsafe { std::slice::from_raw_parts(at as *const u8, size as usize) }.chunks_exact(8);
                // Not a pointer into a heap: its first address as the end of the mapping below it
                // (a spare stack's top), or a word whose low half is zero (a lock's state and flag
                // over the high bytes of a stack address its padding holds; heaps reserve 64 GB, so
                // such a word lands in one)
                let into = |w: usize| w & 0xffff_ffff != 0 && gone.iter().any(|&(b, n)| w > b && w - b < n);
                if words.map(|w| u64::from_le_bytes(w.try_into().unwrap()) as usize).any(into) {
                    lines.push_str(&format!("-> a heap that went: {name} {size}\n"));
                }
            }
        }
        lines.push_str("--\n");
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
            let _ = f.write_all(lines.as_bytes());
        }
    }
}

/// `RELAX_LEFTOVERS` on macOS: a heap that went stays unmapped, and no static may point there
/// (the check above, without the symbols' before and after). What it finds goes to stderr.
#[cfg(target_vendor = "apple")]
pub mod leftovers {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};
    static ON: AtomicBool = AtomicBool::new(false);
    static GONE: Mutex<Vec<(usize, usize)>> = Mutex::new(Vec::new());
    pub fn mark() {
        ON.store(std::env::var_os("RELAX_LEFTOVERS").is_some(), Ordering::SeqCst);
    }
    pub(crate) fn heap_gone(base: usize, size: usize) {
        if !ON.load(Ordering::SeqCst) {
            return;
        }
        extern "C" {
            fn mmap(addr: *mut u8, len: usize, prot: i32, flags: i32, fd: i32, off: i64) -> *mut u8;
        }
        // PROT_NONE; MAP_PRIVATE | MAP_FIXED | MAP_ANON
        unsafe { mmap(base as *mut u8, size, 0, 0x02 | 0x10 | 0x1000, -1, 0) };
        GONE.lock().unwrap_or_else(|e| e.into_inner()).push((base, size));
    }
    pub fn report() {
        if !ON.load(Ordering::SeqCst) {
            return;
        }
        extern "C" {
            fn _dyld_get_image_header(i: u32) -> *const u8;
            fn _dyld_get_image_vmaddr_slide(i: u32) -> isize;
        }
        let gone = GONE.lock().unwrap_or_else(|e| e.into_inner()).clone();
        unsafe {
            let header = _dyld_get_image_header(0);
            let slide = _dyld_get_image_vmaddr_slide(0);
            let ncmds = *(header.add(16) as *const u32);
            let mut c = header.add(32);
            for _ in 0..ncmds {
                let (cmd, size) = (*(c as *const u32), *(c.add(4) as *const u32) as usize);
                // LC_SEGMENT_64: its name, then vmaddr and vmsize
                if cmd == 0x19 && std::slice::from_raw_parts(c.add(8), 6) == b"__DATA" {
                    let (addr, len) = (*(c.add(24) as *const u64), *(c.add(32) as *const u64));
                    let lo = (addr as isize + slide) as usize;
                    for at in (lo..lo + len as usize).step_by(8) {
                        let w = *(at as *const usize);
                        // (heaps sit low here, so two small u32s read as an address: pointers are aligned)
                        if w & 7 == 0 && gone.iter().any(|&(b, n)| w.wrapping_sub(b) < n) {
                            // the unslid address: `nm` names it
                            eprintln!("relax: -> a heap that went: {:#x} -> {w:#x}", (at as isize - slide) as usize);
                        }
                    }
                }
                c = c.add(size);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    /// A restart asked while the run boots (its program not started, its unit maybe not in yet)
    /// ends the run only once the boot is over: before, there is nothing to end, and the boot still
    /// builds what the end takes away (a relaunch 3 s into a restarted run killed it, 11-07). A boot
    /// that panics is over too: the host shows its panic, and the restart goes on.
    /// A restart's end on its own thread; the receiver hears once that end waits in its loop, so
    /// the test needs no clock to know the end saw the boot before the boot ends.
    fn waiting_restart() -> (std::thread::JoinHandle<bool>, std::sync::mpsc::Receiver<()>) {
        let (waits, waiting) = std::sync::mpsc::channel();
        let restart = std::thread::spawn(move || {
            let mut said = false;
            super::wait_boot_looking(|| {
                if !std::mem::replace(&mut said, true) { let _ = waits.send(()); }
                std::thread::sleep(super::BOOT_LOOK);
            })
        });
        (restart, waiting)
    }

    #[test]
    fn a_restart_waits_out_the_runs_boot() {
        assert!(!super::wait_boot(), "no boot: the end goes on at once");
        let boot = crate::run::Boot::on();
        let (restart, waiting) = waiting_restart();
        assert!(waiting.recv().is_ok(), "the end saw the boot and waits for it");
        assert!(!restart.is_finished(), "the end waits while the run boots");
        drop(boot);
        assert!(restart.join().unwrap(), "the boot is over: the end goes on, and it waited");
        let panicked = std::panic::catch_unwind(|| {
            let _boot = crate::run::Boot::on();
            panic!("the boot's own panic");
        });
        assert!(panicked.is_err() && !crate::run::booting(), "a boot that panicked is over");
        // a hosted app's boot goes on in its app domain's load after the compile closure returned
        // (a restart that ended the run then lost the app's state to that load, 11-21)
        let boot = crate::run::Boot::on();
        crate::run::boot_to_domain(true);
        let (restart, waiting) = waiting_restart();
        assert!(waiting.recv().is_ok(), "the end saw the boot and waits for it");
        drop(boot);
        assert!(crate::run::booting() && !restart.is_finished(), "the end waits for the app domain's load, not for the closure");
        crate::run::domain_boot_over();
        assert!(restart.join().unwrap() && !crate::run::booting(), "the load is over: so is the boot");
        crate::run::boot_to_domain(false);
    }
}
