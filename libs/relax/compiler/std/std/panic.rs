//! std::panic: hooks, catch_unwind over the runtime's catch_panic, Location re-export.
//! A panic unwinds the frames between it and the catch, running each frame's cleanup pads
//! (Drop of its live locals) as rustc's unwinder does; catch_unwind returns Err after that.

use alloc::boxed::Box;
use alloc::string::String;
use core::any::Any;
use core::fmt;

pub use core::panic::{AssertUnwindSafe, Location, RefUnwindSafe, UnwindSafe};

use crate::sync::RwLock;
use crate::sys;

// library/std/src/panic.rs:263-285 and the per-type impls of std/src/sync, io/stdio.rs: types with
// interior mutability that poison or lock are unwind safe.
impl<T: ?Sized> UnwindSafe for crate::sync::Mutex<T> {}
impl<T: ?Sized> UnwindSafe for RwLock<T> {}
impl UnwindSafe for crate::sync::Condvar {}
impl<T: ?Sized> RefUnwindSafe for crate::sync::Mutex<T> {}
impl<T: ?Sized> RefUnwindSafe for RwLock<T> {}
impl RefUnwindSafe for crate::sync::Condvar {}
impl UnwindSafe for crate::sync::Once {}
impl RefUnwindSafe for crate::sync::Once {}
impl RefUnwindSafe for crate::sync::Barrier {}
impl<T: RefUnwindSafe + UnwindSafe> RefUnwindSafe for crate::sync::OnceLock<T> {}
impl<T: UnwindSafe> UnwindSafe for crate::sync::OnceLock<T> {}
impl<T: RefUnwindSafe + UnwindSafe, F: UnwindSafe> RefUnwindSafe for crate::sync::LazyLock<T, F> {}
impl<T: UnwindSafe, F: UnwindSafe> UnwindSafe for crate::sync::LazyLock<T, F> {}
impl<T: UnwindSafe + ?Sized> UnwindSafe for crate::sync::ReentrantLock<T> {}
impl<T: RefUnwindSafe + ?Sized> RefUnwindSafe for crate::sync::ReentrantLock<T> {}
impl<K, V, S> UnwindSafe for crate::collections::HashMap<K, V, S> where K: UnwindSafe, V: UnwindSafe, S: UnwindSafe {}

pub type PanicInfo<'a> = PanicHookInfo<'a>;

pub struct PanicHookInfo<'a> {
    payload: &'a (dyn Any + Send),
    message: &'a str,
    location: &'a Location<'a>,
}

impl<'a> PanicHookInfo<'a> {
    pub fn payload(&self) -> &(dyn Any + Send) {
        self.payload
    }
    pub fn payload_as_str(&self) -> Option<&str> {
        Some(self.message)
    }
    pub fn location(&self) -> Option<&Location<'_>> {
        Some(self.location)
    }
    /// rustc's: whether the panic may unwind. A Relax panic unwinds to its catch point (a panic
    /// raised while one is being handled runs no hook).
    pub fn can_unwind(&self) -> bool {
        true
    }
}

impl<'a> fmt::Display for PanicHookInfo<'a> {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "panicked at {}:\n{}", self.location, self.message)
    }
}

impl<'a> fmt::Debug for PanicHookInfo<'a> {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("PanicHookInfo")
            .field("payload", &self.payload_as_str())
            .field("location", &self.location)
            .field("can_unwind", &true)
            .field("force_no_backtrace", &false)
            .finish()
    }
}

type Hook = Box<dyn Fn(&PanicHookInfo<'_>) + Sync + Send + 'static>;

/// (A warm rerun of a live test session puts it back to None, with the program's statics, as a
/// fresh process starts: harness_live.rs `std_run_state`.)
static HOOK: RwLock<Option<Hook>> = RwLock::new(None);

/// Whether this process's first panic is still to come: it alone prints the backtrace note (std's
/// FIRST_PANIC). (A warm rerun sets it again, as a fresh process starts: `std_run_state`.)
static FIRST_PANIC: crate::sync::atomic::AtomicBool = crate::sync::atomic::AtomicBool::new(true);

pub(crate) fn trampoline(message: &str, location: &Location<'_>) {
    #[cfg(not(relax_web))]
    {
        let payload = take_payload();
        run_hook(&*payload, message, location);
        store_payload(payload);
    }
    #[cfg(relax_web)]
    run_hook(&String::from(message), message, location);
}

fn run_hook(payload: &(dyn Any + Send), message: &str, location: &Location<'_>) {
    let info = PanicHookInfo { payload, message, location };
    let guard = match HOOK.read() {
        Ok(g) => g,
        Err(e) => e.into_inner(),
    };
    match &*guard {
        Some(hook) => hook(&info),
        None => default_hook(&info),
    }
}

/// Real std's default hook output: with RUST_BACKTRACE set the backtrace (crate::backtrace
/// print_panic_backtrace), else the note, only with the process's first panic (std's FIRST_PANIC).
fn default_hook(info: &PanicHookInfo<'_>) {
    let thread = crate::thread::current();
    let name = match thread.name() {
        Some(n) => n,
        None => "<unnamed>",
    };
    let style = backtrace_style();
    let note = if style == STYLE_OFF && FIRST_PANIC.swap(false, crate::sync::atomic::Ordering::Relaxed) {
        "note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace\n"
    } else {
        ""
    };
    let mut err = crate::io::stderr().lock();
    let _ = crate::io::Write::write_fmt(
        &mut err,
        format_args!("\nthread '{}' ({}) panicked at {}:\n{}\n{}", name, sys::os::thread_os_id(), info.location, info.message, note),
    );
    // (rustc's lines above as they are; what else names an unnamed thread on a line after them)
    if let Some(about) = crate::thread::unnamed_note(&thread) {
        let _ = crate::io::Write::write_all(&mut err, about.as_bytes());
    }
    if style != STYLE_OFF {
        crate::backtrace::print_panic_backtrace(&mut err, style == STYLE_FULL);
    }
}

const STYLE_OFF: u8 = 1;
const STYLE_SHORT: u8 = 2;
const STYLE_FULL: u8 = 3;

/// real std's get_backtrace_style: RUST_BACKTRACE, read once ("0" or unset: off, "full": full,
/// anything else: short)
fn backtrace_style() -> u8 {
    static STYLE: crate::sync::atomic::AtomicU8 = crate::sync::atomic::AtomicU8::new(0);
    let s = STYLE.load(crate::sync::atomic::Ordering::Relaxed);
    if s != 0 {
        return s;
    }
    let s = match crate::env::var_os("RUST_BACKTRACE") {
        None => STYLE_OFF,
        Some(x) => match x.to_str() {
            Some("0") => STYLE_OFF,
            Some("full") => STYLE_FULL,
            _ => STYLE_SHORT,
        },
    };
    STYLE.store(s, crate::sync::atomic::Ordering::Relaxed);
    s
}

pub fn set_hook(hook: Box<dyn Fn(&PanicHookInfo<'_>) + Sync + Send + 'static>) {
    if crate::thread::panicking() {
        panic!("cannot modify the panic hook from a panicking thread");
    }
    let mut guard = match HOOK.write() {
        Ok(g) => g,
        Err(e) => e.into_inner(),
    };
    *guard = Some(hook);
    drop(guard);
    sys::rt::set_panic_trampoline(trampoline);
}

pub fn take_hook() -> Box<dyn Fn(&PanicHookInfo<'_>) + Sync + Send + 'static> {
    if crate::thread::panicking() {
        panic!("cannot modify the panic hook from a panicking thread");
    }
    let mut guard = match HOOK.write() {
        Ok(g) => g,
        Err(e) => e.into_inner(),
    };
    match guard.take() {
        Some(h) => h,
        None => Box::new(default_hook),
    }
}

thread_local! {
    /// The payload of this thread's last panic, until catch_unwind / the thread's join packet
    /// takes it. `Some` before core_hook runs means panic_any / resume_unwind set it. A raw box
    /// (no drop glue): like rustc's payload, which travels in the unwind, it stays usable in the
    /// thread's TLS destructors (a key without drop glue is never destroyed).
    static PAYLOAD: core::cell::Cell<Option<core::ptr::NonNull<dyn Any + Send>>> = const { core::cell::Cell::new(None) };
}

/// core::panicking's per-thread depth counter: +1 on entry (returns the new depth), -1 on exit.
pub(crate) fn panic_depth_step(delta: i32) -> u32 {
    match sys::rt::HOOK_DEPTH.try_with(|d| {
        let n = (d.get() as i32 + delta) as u32;
        d.set(n);
        n
    }) {
        Ok(n) => n,
        Err(_) => 1,
    }
}

/// Called (through sys::rt's core hook) for every panic: real std's payload is the `&'static
/// str` of a literal-only message, else the formatted String; a payload set by panic_any /
/// resume_unwind for this panic is kept.
pub(crate) fn record_payload(message: fmt::Arguments<'_>) {
    let _ = PAYLOAD.try_with(|c| {
        if c.get().is_none() {
            let p: Box<dyn Any + Send> = match message.as_str() {
                Some(s) => Box::new(s),
                None => Box::new(alloc::fmt::format(message)),
            };
            c.set(Some(unsafe { core::ptr::NonNull::new_unchecked(Box::into_raw(p)) }));
        }
    });
}

pub(crate) fn clear_payload() {
    let _ = PAYLOAD.try_with(|c| {
        if let Some(p) = c.take() {
            drop(unsafe { Box::from_raw(p.as_ptr()) });
        }
    });
}

fn store_payload(payload: Box<dyn Any + Send>) {
    let _ = PAYLOAD.try_with(|c| {
        if let Some(old) = c.replace(Some(unsafe { core::ptr::NonNull::new_unchecked(Box::into_raw(payload)) })) {
            drop(unsafe { Box::from_raw(old.as_ptr()) });
        }
    });
}

/// The payload of the panic that just ended this thread's catch point (taken).
pub(crate) fn take_payload() -> Box<dyn Any + Send> {
    match PAYLOAD.try_with(|c| c.take()) {
        Ok(Some(p)) => unsafe { Box::from_raw(p.as_ptr()) },
        _ => Box::new("explicit panic"),
    }
}

/// Clears any stale payload and makes sure panics record theirs (thread start).
pub(crate) fn prepare_payload() {
    sys::rt::install_core_hook();
    clear_payload();
}

/// Runs `f`; Err(payload) if it panicked, with real std's payload (see record_payload).
pub fn catch_unwind<F: FnOnce() -> R + UnwindSafe, R>(f: F) -> Result<R, Box<dyn Any + Send + 'static>> {
    // Native std marks the panic as the program's to handle. Web std uses the ordinary boundary.
    catch_inner(f, cfg!(not(relax_web)))
}

/// catch_unwind for std's own boundaries, where a panic ends what runs (the test harness: it
/// fails the test): the runtime reports it after std's message.
pub(crate) fn catch_boundary<F: FnOnce() -> R + UnwindSafe, R>(f: F) -> Result<R, Box<dyn Any + Send + 'static>> {
    catch_inner(f, false)
}

fn catch_inner<F: FnOnce() -> R + UnwindSafe, R>(f: F, caught: bool) -> Result<R, Box<dyn Any + Send + 'static>> {
    let mut slot: (Option<F>, Option<R>) = (Some(f), None);
    match (catch_slot(run_slot::<F, R>, &mut slot as *mut (Option<F>, Option<R>) as *mut u8, caught), slot.1) {
        (None, Some(r)) => Ok(r),
        (payload, _) => Err(payload.unwrap_or_else(take_payload)),
    }
}

/// Runs `run(slot)`: the payload if it panicked. What a catch does whatever it runs, once.
#[inline(never)]
fn catch_slot(run: fn(*mut u8), slot: *mut u8, caught: bool) -> Option<Box<dyn Any + Send + 'static>> {
    // a destructor may catch while a panic unwinds through it: that panic keeps its payload
    let outer = if sys::rt::panicking() { PAYLOAD.try_with(|c| c.take()).unwrap_or(None) } else { None };
    prepare_payload();
    let payload = if sys::rt::catch_panic(run, slot, caught) { Some(take_payload()) } else { None };
    if let Some(p) = outer {
        store_payload(unsafe { Box::from_raw(p.as_ptr()) });
    }
    payload
}

fn run_slot<F: FnOnce() -> R, R>(p: *mut u8) {
    let slot = unsafe { &mut *(p as *mut (Option<F>, Option<R>)) };
    if let Some(f) = slot.0.take() {
        slot.1 = Some(f());
    }
}

thread_local! {
    /// Set by resume_unwind: the panic it starts does not run the panic hook (std: "resumes a
    /// panic without invoking the panic hook").
    static RESUMING: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
}

/// Whether the panic being reported was started by resume_unwind (and clears the mark).
pub(crate) fn take_resuming() -> bool {
    RESUMING.try_with(|c| c.replace(false)).unwrap_or(false)
}

/// Panics with `payload` as the payload catch_unwind / join return. No hook runs for it and
/// inspect does not park it again; the runtime's report is the only trace.
#[track_caller]
pub fn resume_unwind(payload: Box<dyn Any + Send>) -> ! {
    let _ = RESUMING.try_with(|c| c.set(true));
    sys::rt::rethrow();
    unwind_with(payload)
}

#[track_caller]
fn unwind_with(payload: Box<dyn Any + Send>) -> ! {
    let msg: String = if let Some(s) = payload.downcast_ref::<&'static str>() {
        String::from(*s)
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        String::from("Box<dyn Any>")
    };
    sys::rt::install_core_hook();
    store_payload(payload);
    panic!("{}", msg)
}

#[track_caller]
pub fn panic_any<M: 'static + Any + Send>(msg: M) -> ! {
    unwind_with(Box::new(msg))
}
