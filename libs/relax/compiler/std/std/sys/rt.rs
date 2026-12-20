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
#[cfg(not(relax_standalone))]
pub fn panicking() -> bool {
    #[cfg(not(relax_web))]
    if crate::panic::panic_depth_step(0) != 0 {
        return true;
    }
    unsafe { core::intrinsics_rt::panicking() }
}

/// Standalone panics abort before any unwinding can begin.
#[cfg(relax_standalone)]
pub fn panicking() -> bool {
    false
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

#[cfg(not(relax_web))]
type RuntimePanicHook = extern "C" fn(*const u8, usize, *const u8, usize, u32, u32, bool);

#[cfg(not(relax_web))]
extern "C" {
    fn relax_set_panic_hook(hook: RuntimePanicHook);
    fn relax_set_payload_end(end: extern "C" fn());
    /// std's default hook (panic::trampoline) as the runtime built it for this program, 0 for none
    fn relax_std_default_hook() -> usize;
}

/// A catch of native code (a catch_unwind of a provided crate's rustc code around a callback)
/// ended this thread's panic: the payload kept for catch_unwind / join goes.
#[cfg(not(relax_web))]
extern "C" fn payload_end() {
    crate::panic::clear_payload();
}

/// Static message bytes are interned by the loader; formatted bytes live through this call.
#[cfg(not(relax_web))]
extern "C" fn runtime_panic_hook(msg: *const u8, len: usize, file: *const u8, file_len: usize, line: u32, col: u32, is_static: bool) {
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
    #[cfg(not(relax_web))]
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
    #[cfg(not(relax_web))]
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
        #[cfg(not(relax_web))]
        unsafe {
            let hook = relax_std_default_hook();
            if hook != 0 {
                STD_HOOK = Some(core::mem::transmute::<usize, fn(&str, &core::panic::Location<'_>)>(hook));
            }
        }
        #[cfg(relax_web)]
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

pub use self::imp::{args, catch_panic, install_core_hook, panicking, rethrow, set_panic_trampoline};
