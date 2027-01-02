//! Relax runtime hooks used by std (declared in core::intrinsics_rt).

mod imp {
use core::ffi::c_char;

/// Runs `f(data)`; true if it panicked (live mode: the panic was reported and the stack
/// reset to this frame; AOT: panics abort, so this returns false or never returns).
pub fn catch_panic(f: fn(*mut u8), data: *mut u8, caught: bool) -> bool {
    unsafe { core::intrinsics_rt::catch_panic(f, data, caught) }
}

/// argc/argv as the process received them (the runtime records them at boot).
pub fn args() -> (usize, *const *const c_char) {
    unsafe { core::intrinsics_rt::args() }
}

/// True while the panic hook or unwinding drops run, until catch_unwind or thread start.
#[cfg(any(not(relax_standalone), relax_unwind))]
pub fn panicking() -> bool {
    if crate::panic::panic_depth_step(0) != 0 {
        return true;
    }
    unsafe { core::intrinsics_rt::panicking() }
}

/// A standalone panic aborts before any unwinding can begin, unless the image unwinds.
#[cfg(all(relax_standalone, not(relax_unwind)))]
pub fn panicking() -> bool {
    false
}

thread_local! {
    /// This thread's panic nesting (real std's LOCAL_PANIC_COUNT role), for core::panicking
    /// (std::panic's panic_depth_step).
    pub(crate) static HOOK_DEPTH: core::cell::Cell<u32> = const { core::cell::Cell::new(0) };
}

/// `panicking` for lock poisoning, which only compares its answers at a guard's start and end: one
/// load until the program's first panic. (No "panic" in its name: the compiler builds such
/// functions as cold ones.)
#[cfg(not(any(relax_web, relax_standalone)))]
#[inline(always)]
pub fn unwinding() -> bool {
    use core::panicking::{UNWINDS, UNWINDS_NONE};
    UNWINDS.load(core::sync::atomic::Ordering::Relaxed) != UNWINDS_NONE && unwinding_slow()
}

#[cfg(any(relax_web, relax_standalone))]
#[inline(always)]
pub fn unwinding() -> bool {
    panicking()
}

#[cfg(not(any(relax_web, relax_standalone)))]
#[inline(never)]
fn unwinding_slow() -> bool {
    if HOOK_DEPTH.try_with(|d| d.get()).unwrap_or(1) != 0 || unsafe { core::intrinsics_rt::panicking() } {
        return true;
    }
    #[cfg(not(makepad_os))]
    if core::panicking::UNWINDS.load(core::sync::atomic::Ordering::Relaxed) == core::panicking::UNWINDS_UNKNOWN {
        watch_unwinds();
    }
    false
}

/// From here on every panic that can unwind through a guard marks UNWINDS: core's in panic_at, the
/// runtime's in the hook set here. One that began before the runtime had the hook marked the
/// runtime instead, which setting the hook answers. (Both sides are SeqCst there, a mark and then a
/// look for the other's, so `unwinding` needs no order of its own.)
/// Two unwind without either, so locks go on asking the runtime:
/// - in a sandboxed module, whose host's panics can unwind through it, and in a host that loaded
///   one (std::relax::Module), for the module's;
/// - on MakepadOS, where a panic of the resident runtime itself can reach the program's frames.
#[cfg(not(any(relax_web, relax_standalone, makepad_os)))]
#[cold]
#[inline(never)]
fn watch_unwinds() {
    use core::panicking::{UNWINDS, UNWINDS_NONE, UNWINDS_UNKNOWN};
    use core::sync::atomic::Ordering::{Relaxed, Release};
    // the runtime gives a module's std no process id, and no default hook
    #[cfg(unix)]
    let module = unsafe { crate::sys::getpid() } == 0;
    #[cfg(not(unix))]
    let module = unsafe { relax_std_default_hook() } == 0;
    if module {
        foreign_unwinds();
        return;
    }
    let seen = unsafe {
        relax_set_payload_end(payload_end);
        relax_set_panic_hook(runtime_panic_hook) != 0
    };
    if seen {
        foreign_unwinds();
        return;
    }
    let _ = UNWINDS.compare_exchange(UNWINDS_UNKNOWN, UNWINDS_NONE, Release, Relaxed);
}

/// Panics may from now on begin outside this std (UNWINDS).
#[cfg(not(any(relax_web, relax_standalone)))]
pub fn foreign_unwinds() {
    core::panicking::UNWINDS.store(core::panicking::UNWINDS_SEEN, core::sync::atomic::Ordering::Relaxed);
}

/// The next panic continues one already reported (resume_unwind).
pub fn rethrow() {
    unsafe { core::intrinsics_rt::rethrow() }
}

/// The std hook trampoline (std::panic), called by `core_hook` below.
static mut STD_HOOK: Option<fn(&str, &core::panic::Location<'_>)> = None;

/// What core::panicking calls before the runtime's own report/abort: records the payload
/// catch_unwind / JoinHandle::join hand out, then runs std's hook if one was set.
fn core_hook(info: &core::panic::PanicInfo<'_>) {
    // (a message with no runtime formatting stays a `&'static str`: the payload rustc's std gives)
    let message = info.message();
    match message.as_str() {
        Some(text) => report_panic(core::fmt::Arguments::new_const(&[text]), info.location()),
        None => report_panic(format_args!("{message}"), info.location()),
    }
}

fn report_panic(message: core::fmt::Arguments<'_>, location: Option<&core::panic::Location<'_>>) {
    #[cfg(not(relax_web))]
    {
    crate::panic::record_payload(message);
    if crate::panic::take_resuming() {
        return;
    }
    }
    let hook = unsafe { STD_HOOK };
    if let (Some(h), Some(loc)) = (hook, location) {
        let msg = alloc::fmt::format(message);
        h(&msg, loc);
    }
}

/// A program under a Relax runtime tells it what a panic of the runtime's own code runs. A
/// standalone image has only its own panics.
#[cfg(not(any(relax_web, relax_standalone)))]
type RuntimePanicHook = extern "C" fn(*const u8, usize, *const u8, usize, u32, u32, bool);

#[cfg(not(any(relax_web, relax_standalone)))]
extern "C" {
    /// 1 if a panic began to unwind before this (watch_unwinds), else 0
    fn relax_set_panic_hook(hook: RuntimePanicHook) -> u8;
    fn relax_set_payload_end(end: extern "C" fn());
    /// std's default hook (panic::trampoline) as the runtime built it for this program, 0 for none
    fn relax_std_default_hook() -> usize;
}

/// A catch of native code (a catch_unwind of a provided crate's rustc code around a callback)
/// ended this thread's panic: the payload kept for catch_unwind / join goes.
#[cfg(not(any(relax_web, relax_standalone)))]
extern "C" fn payload_end() {
    crate::panic::clear_payload();
}

/// Static message bytes are interned by the loader; formatted bytes live through this call.
#[cfg(not(any(relax_web, relax_standalone)))]
extern "C" fn runtime_panic_hook(msg: *const u8, len: usize, file: *const u8, file_len: usize, line: u32, col: u32, is_static: bool) {
    core::panicking::UNWINDS.store(core::panicking::UNWINDS_SEEN, core::sync::atomic::Ordering::Relaxed);
    // A catch point with no source location records the runtime's message as the payload.
    if file.is_null() {
        let msg = unsafe { core::str::from_utf8_unchecked(core::slice::from_raw_parts(msg, len)) };
        crate::panic::record_payload(format_args!("{}", msg));
        return;
    }
    let depth = crate::panic::panic_depth_step(1);
    if depth > 2 {
        unsafe { core::intrinsics_rt::abort() };
    }
    if depth == 1 {
        let file = unsafe { core::slice::from_raw_parts(file, file_len) };
        let loc = core::panic::Location::internal_constructor(file, line, col);
        if is_static {
            let msg: &'static str = unsafe { core::str::from_utf8_unchecked(core::slice::from_raw_parts(msg, len)) };
            let pieces = [msg];
            report_panic(core::fmt::Arguments::new_const(&pieces), Some(&loc));
        } else {
            let msg = unsafe { core::str::from_utf8_unchecked(core::slice::from_raw_parts(msg, len)) };
            report_panic(format_args!("{}", msg), Some(&loc));
        }
    }
    crate::panic::panic_depth_step(-1);
}

/// Installs std::panic's trampoline (called with the formatted message and location).
pub fn set_panic_trampoline(f: fn(&str, &core::panic::Location<'_>)) {
    unsafe {
        STD_HOOK = Some(f);
    }
    #[cfg(not(any(relax_web, relax_standalone)))]
    unsafe {
        relax_set_panic_hook(runtime_panic_hook);
        relax_set_payload_end(payload_end);
    }
    core::panicking::set_depth_fn(crate::panic::panic_depth_step);
    core::panicking::set_hook_fn(Some(core_hook));
}

/// Makes core::panicking call `core_hook` (payload recording) even without a std hook, and
/// count panic nesting per thread. Once: every catch_unwind asks (its catch must record the
/// payload), and what it sets stays set (set_hook replaces STD_HOOK, nothing takes the rest back),
/// so each later ask is a load.
pub fn install_core_hook() {
    static INSTALLED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
    if INSTALLED.load(core::sync::atomic::Ordering::Acquire) {
        return;
    }
    #[cfg(not(any(relax_web, relax_standalone)))]
    unsafe {
        relax_set_panic_hook(runtime_panic_hook);
        relax_set_payload_end(payload_end);
    }
    // std's default hook prints the message of every panic, caught or not, as rustc's does (a
    // hook the program sets replaces it: set_hook). Without it a panic the program caught said
    // nothing at all, and one it did not left its message to the runtime's report.
    // The runtime hands it over rather than this fn naming it: a sandboxed module's twins reach
    // this fn (catch_unwind), and the hook reaches what the sandbox refuses them (std::sync's
    // waits, stderr), so a module that caught a panic would not load. There the runtime has none:
    // a module's std has no stdio, and its panics reach the host as their payload.
    if unsafe { STD_HOOK }.is_none() {
        #[cfg(not(any(relax_web, relax_standalone)))]
        unsafe {
            let hook = relax_std_default_hook();
            if hook != 0 {
                STD_HOOK = Some(core::mem::transmute::<usize, fn(&str, &core::panic::Location<'_>)>(hook));
            }
        }
        #[cfg(any(relax_web, relax_standalone))]
        unsafe {
            STD_HOOK = Some(crate::panic::trampoline)
        };
    }
    core::panicking::set_depth_fn(crate::panic::panic_depth_step);
    if core::panicking::hook_fn().is_none() {
        core::panicking::set_hook_fn(Some(core_hook));
    }
    INSTALLED.store(true, core::sync::atomic::Ordering::Release);
}
}

pub use self::imp::{args, catch_panic, install_core_hook, panicking, rethrow, set_panic_trampoline, unwinding};
pub(crate) use self::imp::HOOK_DEPTH;
#[cfg(not(any(relax_web, relax_standalone)))]
pub use self::imp::foreign_unwinds;
