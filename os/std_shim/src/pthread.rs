//! Threads, their keys and destructors, the few pthread locks libgcc's unwinder takes, and
//! POSIX signals.
//!
//! A pthread is a kernel thread of the image: the kernel gives it a demand-paged stack, the
//! image's thread-local block and a control block at `fs`, where this library keeps a pointer
//! to its own record of the thread (`ThreadRec`). `pthread_t` is the kernel's thread id.
//!
//! Signals are rebuilt from the kernel's one upcall. A CPU fault in the image's code and a
//! `thread_kick` both arrive in `fault_hook`, on the thread they concern, on that thread's
//! fault stack. The hook builds the `siginfo_t` and `ucontext_t` a Linux handler expects,
//! calls the handler `sigaction` registered, and hands the kernel back the registers the
//! handler changed. `pthread_kill` is a pending bit on the target's record plus a kick.
//!
//! The kernel's fault context carries `rip`, `rsp`, `rbp`, `rdi` and `rsi`: those are the
//! registers a handler sees and may change. The others read as zero in the `ucontext_t`.

use crate::fs_store::OpenFile;
use crate::heap;
use crate::sync::{RawFutexMutex, RawFutexRwLock};
use crate::{fail, pal, Lock, Racy, EAGAIN, EINTR, EINVAL, ESRCH, ETIMEDOUT};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::cell::{Cell, UnsafeCell};
use core::ffi::{c_char, c_int, c_void};
use core::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use makepad_os_core::abi::{
    FaultContext, PageFaultKind, PalFaultAction, FAULT_VEC_BREAKPOINT, FAULT_VEC_DIVIDE, FAULT_VEC_GENERAL_PROTECTION, FAULT_VEC_INVALID_OPCODE, FAULT_VEC_KICK, FAULT_VEC_PAGE_FAULT,
    FAULT_VEC_SIMD, JIT_STACK_DEFAULT, JIT_TCB_RT_STOP, JIT_TCB_SIZE, JIT_TCB_STACK_HI, JIT_TCB_STACK_LO, JIT_TCB_TID, JIT_TCB_USER,
};

pub(crate) const SIGILL: c_int = 4;
pub(crate) const SIGTRAP: c_int = 5;
pub(crate) const SIGABRT: c_int = 6;
pub(crate) const SIGFPE: c_int = 8;
pub(crate) const SIGSEGV: c_int = 11;
const SIGRTMIN: c_int = 34;
const SIGMAX: c_int = 64;

/// The control block's word where Relax keeps the running thread's thread-local block, which its
/// compiled code reads at one offset from the thread pointer in every build of the image. The
/// kernel zeroes it with the rest of the block when it makes the thread, and never reads it.
pub const JIT_TCB_TLS_BLOCK: usize = JIT_TCB_RT_STOP + 8;
const _: () = assert!(JIT_TCB_TLS_BLOCK % 8 == 0 && JIT_TCB_TLS_BLOCK + 8 <= JIT_TCB_SIZE);

const KEYS: usize = 128;
/// What the kernel puts below a thread's stack.
const STACK_GUARD: usize = 64 << 10;

/// `ThreadRec::state`: what the thread is (bits 0..1), and who may free its record.
const STATE_MASK: u32 = 0x3;
const JOINABLE: u32 = 0;
const DETACHED: u32 = 1;
const FINISHED: u32 = 2;
/// `pthread_create` still has the record in hand (it publishes the id after the spawn):
/// whoever else is done with the record leaves freeing it to the creator.
const CREATOR_PIN: u32 = 1 << 8;
/// The record is done with and goes as soon as `CREATOR_PIN` is clear.
const REAP_WANTED: u32 = 1 << 9;

type StartFn = extern "C" fn(*mut c_void) -> *mut c_void;
type Destructor = unsafe extern "C" fn(*mut c_void);

/// A `__cxa_thread_atexit_impl` registration.
struct ExitCall {
    run: Destructor,
    object: *mut c_void,
    next: *mut ExitCall,
}

/// This library's record of one thread. The thread itself is the only writer of the plain
/// cells; `tid`, `pending` and `state` are what other threads touch.
pub(crate) struct ThreadRec {
    /// The kernel's thread id, published by the thread itself and by its creator.
    tid: AtomicU64,
    sched_nice: Cell<c_int>,
    sched_policy: Cell<c_int>,
    start: Cell<Option<StartFn>>,
    arg: Cell<*mut c_void>,
    result: Cell<*mut c_void>,
    state: AtomicU32,
    /// `[lo, hi)` of the stack the thread's code runs on.
    stack: Cell<(usize, usize)>,
    /// How many of this library's locks the thread holds. A kick that arrives meanwhile is
    /// put off (`kick_deferred`) until the last one is released.
    lock_depth: Cell<u32>,
    kick_deferred: Cell<bool>,
    /// Signal masks, bit `signal - 1`: blocked on this thread, and raised for it.
    blocked: Cell<u64>,
    pending: AtomicU64,
    /// How many signal handlers ran on the thread, and the word each of them bumps (`SignalWatch`).
    handled: Cell<u32>,
    signal_word: Cell<*const AtomicU32>,
    /// `sigaltstack` as last set: sp, flags, size. Kept and reported; handlers run on the
    /// kernel's fault stack.
    alt_stack: Cell<(usize, c_int, usize)>,
    /// Where a guarded copy continues when it faults (`copy_guarded`); 0 outside one, and in a
    /// signal handler that interrupted one.
    guard_resume: Cell<usize>,
    values: UnsafeCell<[*mut c_void; KEYS]>,
    exit_calls: Cell<*mut ExitCall>,
    /// The folder the thread's file calls are held to (`set_domain_fs_cap`): its absolute
    /// path without a slash at the end, `fs_cap_len` bytes of `fs_cap`. 0: not held to any.
    fs_cap_len: Cell<u8>,
    fs_cap: UnsafeCell<[u8; FS_CAP_MAX]>,
    /// One strong count per thread, independent of the descriptor's lifetime. Null uses the kernel console.
    console_sink: Cell<*const OpenFile>,
    domain: Cell<Option<Arc<crate::fs_store::DomainEnv>>>,
    /// The thread's `malloc` magazines (`heap::TlsAllocCache`): on from the moment the record
    /// is behind `fs` until the thread's end gives them back.
    alloc_cache: UnsafeCell<heap::TlsAllocCache>,
}

/// The longest folder path a thread can be held to.
pub(crate) const FS_CAP_MAX: usize = 128;

impl ThreadRec {
    const fn new() -> Self {
        Self {
            tid: AtomicU64::new(0),
            sched_nice: Cell::new(0),
            sched_policy: Cell::new(0),
            start: Cell::new(None),
            arg: Cell::new(core::ptr::null_mut()),
            result: Cell::new(core::ptr::null_mut()),
            state: AtomicU32::new(JOINABLE),
            stack: Cell::new((0, 0)),
            lock_depth: Cell::new(0),
            kick_deferred: Cell::new(false),
            blocked: Cell::new(0),
            pending: AtomicU64::new(0),
            handled: Cell::new(0),
            signal_word: Cell::new(core::ptr::null()),
            alt_stack: Cell::new((0, SS_DISABLE, 0)),
            guard_resume: Cell::new(0),
            values: UnsafeCell::new([core::ptr::null_mut(); KEYS]),
            exit_calls: Cell::new(core::ptr::null_mut()),
            fs_cap_len: Cell::new(0),
            fs_cap: UnsafeCell::new([0; FS_CAP_MAX]),
            console_sink: Cell::new(core::ptr::null()),
            domain: Cell::new(None),
            alloc_cache: UnsafeCell::new(heap::TlsAllocCache::new()),
        }
    }

    fn replace_console_sink(&self, file: Option<Arc<OpenFile>>) {
        let next = file.map_or(core::ptr::null(), Arc::into_raw);
        hold_signals();
        let prev = self.console_sink.replace(next);
        release_signals();
        if !prev.is_null() {
            // SAFETY: replacing the pointer takes back this record's single strong count.
            unsafe { Arc::decrement_strong_count(prev) };
        }
    }
}

struct RecPtr(*mut ThreadRec);

unsafe impl Send for RecPtr {}

static MAIN_THREAD: Racy<ThreadRec> = Racy::new(ThreadRec::new());
/// Every thread that has a record, until the record is freed.
static THREADS: Lock<Vec<RecPtr>> = Lock::new(Vec::new());

#[inline]
fn tcb_word(offset: usize) -> usize {
    #[cfg(target_arch = "x86_64")]
    {
        let value: usize;
        unsafe { core::arch::asm!("mov {v}, qword ptr fs:[{o}]", v = out(reg) value, o = in(reg) offset, options(nostack, readonly, preserves_flags)) };
        value
    }
    #[cfg(target_arch = "aarch64")]
    unsafe {
        ((crate::tcb_base() + offset) as *const usize).read()
    }
}

#[inline]
unsafe fn set_tcb_word(offset: usize, value: usize) {
    #[cfg(target_arch = "x86_64")]
    core::arch::asm!("mov qword ptr fs:[{o}], {v}", v = in(reg) value, o = in(reg) offset, options(nostack, preserves_flags));
    #[cfg(target_arch = "aarch64")]
    ((crate::tcb_base() + offset) as *mut usize).write(value);
}

/// The calling thread's record; null on a thread that has none yet.
#[inline]
fn rec() -> *mut ThreadRec {
    tcb_word(JIT_TCB_USER) as *mut ThreadRec
}

/// The calling thread's `malloc` magazines; `None` on a thread that has no record yet. Only
/// this thread touches them, and only with signals held.
#[inline]
pub(crate) fn current_alloc_cache() -> Option<*mut heap::TlsAllocCache> {
    let rec = rec();
    if rec.is_null() {
        None
    } else {
        Some(unsafe { (*rec).alloc_cache.get() })
    }
}

pub(crate) fn current_sched_nice() -> c_int {
    unsafe { rec().as_ref() }.map_or(0, |t| t.sched_nice.get())
}

pub(crate) fn set_current_sched_nice(nice: c_int) {
    if let Some(t) = unsafe { rec().as_ref() } { t.sched_nice.set(nice); }
}

pub(crate) fn current_sched_policy() -> c_int {
    unsafe { rec().as_ref() }.map_or(0, |t| t.sched_policy.get())
}

pub(crate) fn set_current_sched_policy(policy: c_int) {
    if let Some(t) = unsafe { rec().as_ref() } { t.sched_policy.set(policy); }
}

/// Holds the calling thread's file calls to the folder `prefix` (an absolute path such as
/// `/apps/hostile`: that folder and everything below it), or with `None` lifts the limit.
/// Every call that names a path outside it fails with `EACCES`; what is open already stays
/// open. Threads the thread starts afterwards are held to the same folder. `"/"` is the whole
/// tree, which is no limit. A path that is not absolute names no folder, and one longer than
/// 128 bytes cannot be kept: either holds the thread to nothing at all, never to everything.
pub fn set_domain_fs_cap(prefix: Option<&str>) {
    let rec = rec();
    if rec.is_null() {
        return;
    }
    // A path never holds a NUL, so this one-byte folder name matches no path.
    const DENY_ALL: &[u8] = b"\0";
    let prefix: &[u8] = match prefix {
        None => b"",
        Some(folder) if !folder.starts_with('/') => DENY_ALL,
        Some(folder) => match folder.trim_end_matches('/').as_bytes() {
            trimmed if trimmed.len() > FS_CAP_MAX => DENY_ALL,
            trimmed => trimmed, // empty for "/": the root holds every path
        },
    };
    unsafe {
        let kept = &mut *(*rec).fs_cap.get();
        kept[..prefix.len()].copy_from_slice(prefix);
        (*rec).fs_cap_len.set(prefix.len() as u8);
    }
}

/// The folder the calling thread's file calls are held to, copied to `buf`; `None` when
/// they are not held to any.
pub fn current_domain_fs_cap(buf: &mut [u8; FS_CAP_MAX]) -> Option<&str> {
    let rec = rec();
    if rec.is_null() {
        return None;
    }
    let len = unsafe { (*rec).fs_cap_len.get() } as usize;
    if len == 0 {
        return None;
    }
    *buf = unsafe { *(*rec).fs_cap.get() };
    core::str::from_utf8(&buf[..len]).ok()
}

/// Thread-local extensions of the file capability, exposed beside its setter.
pub mod set_domain_fs_cap {
    pub use crate::fs_store::{base_git, DomainEnv, GitTreeMount, SourceOverlay};
    use alloc::sync::Arc;

    /// Whether the calling thread runs bound to a domain's environment (a lease's), as the
    /// threads it starts do.
    pub fn bound() -> bool {
        super::domain_env().is_some()
    }

    /// Installs on the calling thread only. Children inherit a strong reference.
    pub fn set_domain_env(env: Option<Arc<DomainEnv>>) -> Option<Arc<DomainEnv>> {
        // SAFETY: only the current thread accesses this cell. A signal sees
        // either the old or the new binding, never a partially moved Arc.
        let thread = unsafe { super::rec().as_ref() }?;
        super::hold_signals();
        let old = thread.domain.replace(env);
        super::release_signals();
        old
    }
}

pub(crate) fn domain_env() -> Option<Arc<crate::fs_store::DomainEnv>> {
    // SAFETY: a thread owns its record through its final TLS destructor.
    let thread = unsafe { rec().as_ref() }?;
    hold_signals();
    let env = thread.domain.take();
    let inherited = env.clone();
    thread.domain.set(env);
    release_signals();
    inherited
}

/// Routes stdout and stderr of this thread and its future children to a writable file.
/// None or an invalid sink restores the kernel console.
pub fn set_console_sink(fd: Option<c_int>) {
    // SAFETY: the calling thread owns the record until it returns to the kernel.
    if let Some(thread) = unsafe { rec().as_ref() } {
        thread.replace_console_sink(fd.and_then(crate::fs_store::console_file));
    }
}

/// Keep a signal handler from replacing the sink while the caller borrows its strong count.
#[inline]
pub(crate) fn with_console_sink<T>(f: impl FnOnce(*const OpenFile) -> T) -> Option<T> {
    // SAFETY: only this thread replaces its sink. Recheck after deferring signals.
    let thread = unsafe { rec().as_ref() }?;
    if thread.console_sink.get().is_null() {
        return None;
    }
    hold_signals();
    let sink = thread.console_sink.get();
    let result = (!sink.is_null()).then(|| f(sink));
    release_signals();
    result
}

/// Keeps signal handlers off the calling thread until the matching `release_signals`. The
/// fences keep the compiler from moving the lock's own accesses across the depth's update:
/// the kernel's upcall reads `lock_depth` on this thread, between any two instructions.
#[inline]
pub(crate) fn hold_signals() {
    let rec = rec();
    if !rec.is_null() {
        let depth = unsafe { &(*rec).lock_depth };
        depth.set(depth.get() + 1);
        core::sync::atomic::compiler_fence(Ordering::SeqCst);
    }
}

/// Ends a `hold_signals`. The last one runs a kick that was put off meanwhile, here and now.
#[inline]
pub(crate) fn release_signals() {
    let rec = rec();
    if rec.is_null() {
        return;
    }
    let rec = unsafe { &*rec };
    core::sync::atomic::compiler_fence(Ordering::SeqCst);
    let depth = rec.lock_depth.get() - 1;
    rec.lock_depth.set(depth);
    core::sync::atomic::compiler_fence(Ordering::SeqCst);
    if depth == 0 && rec.kick_deferred.replace(false) {
        run_pending_now();
    }
}

pub(crate) unsafe fn init_main_thread() {
    let rec = MAIN_THREAD.get();
    (*rec).tid.store(tcb_word(JIT_TCB_TID) as u64, Ordering::Release);
    (*rec).stack.set((tcb_word(JIT_TCB_STACK_LO), tcb_word(JIT_TCB_STACK_HI)));
    (*(*rec).alloc_cache.get()).enabled = true;
    set_tcb_word(JIT_TCB_USER, rec as usize);
    THREADS.lock().push(RecPtr(rec));
}

/// Moves a joinable thread's state to `to` (`FINISHED` or `DETACHED`), leaving the record's
/// ownership bits as they are. `Err` with the state it found otherwise.
fn transition_joinable(state: &AtomicU32, to: u32) -> Result<(), u32> {
    let mut s = state.load(Ordering::Acquire);
    loop {
        if (s & STATE_MASK) != JOINABLE {
            return Err(s & STATE_MASK);
        }
        let next = (s & !STATE_MASK) | to;
        match state.compare_exchange_weak(s, next, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return Ok(()),
            Err(now) => s = now,
        }
    }
}

/// The record of thread `tid`; null for none, or for one on its way out.
fn find_thread(tid: u64) -> *mut ThreadRec {
    if tid == 0 {
        return core::ptr::null_mut();
    }
    THREADS
        .lock()
        .iter()
        .map(|r| r.0)
        .find(|&r| unsafe {
            (*r).tid.load(Ordering::Acquire) == tid && ((*r).state.load(Ordering::Acquire) & REAP_WANTED) == 0
        })
        .unwrap_or(core::ptr::null_mut())
}

unsafe fn do_forget_thread(rec: *mut ThreadRec) {
    THREADS.lock().retain(|r| r.0 != rec);
    // A failed spawn never reached run_thread_exit.
    (*rec).replace_console_sink(None);
    drop((*rec).domain.take());
    if rec != MAIN_THREAD.get() {
        heap::free(rec as *mut c_void);
    }
}

/// Done with `rec`: it goes now, or when its creator lets go of it (`CREATOR_PIN`). The two
/// read-modify-writes of `state` are ordered, so exactly one side frees it.
unsafe fn forget_thread(rec: *mut ThreadRec) {
    let prev = (*rec).state.fetch_or(REAP_WANTED, Ordering::AcqRel);
    if (prev & (CREATOR_PIN | REAP_WANTED)) == 0 {
        do_forget_thread(rec);
    }
}

// ---------------------------------------------------------------------------------------------
// Thread attributes
// ---------------------------------------------------------------------------------------------

#[cfg(target_arch = "aarch64")]
const ATTR_REST: usize = 5;
#[cfg(not(target_arch = "aarch64"))]
const ATTR_REST: usize = 4;

/// What this library keeps in a `pthread_attr_t` (56 bytes in x86-64 glibc, 64 in aarch64 glibc).
#[repr(C)]
pub struct Attr {
    stack_size: usize,
    guard_size: usize,
    stack_addr: usize,
    _rest: [usize; ATTR_REST],
}

#[no_mangle]
pub unsafe extern "C" fn pthread_attr_init(attr: *mut Attr) -> c_int {
    attr.write(Attr { stack_size: JIT_STACK_DEFAULT, guard_size: STACK_GUARD, stack_addr: 0, _rest: [0; ATTR_REST] });
    0
}

#[no_mangle]
pub extern "C" fn pthread_attr_destroy(_attr: *mut Attr) -> c_int {
    0
}

#[no_mangle]
pub unsafe extern "C" fn pthread_attr_setstacksize(attr: *mut Attr, size: usize) -> c_int {
    (*attr).stack_size = size;
    0
}

/// Recorded and reported back; a thread always runs on the stack the kernel makes for it.
#[no_mangle]
pub unsafe extern "C" fn pthread_attr_setstack(attr: *mut Attr, addr: *mut c_void, size: usize) -> c_int {
    (*attr).stack_addr = addr as usize;
    (*attr).stack_size = size;
    0
}

#[no_mangle]
pub unsafe extern "C" fn pthread_attr_getstack(attr: *const Attr, addr: *mut *mut c_void, size: *mut usize) -> c_int {
    addr.write((*attr).stack_addr as *mut c_void);
    size.write((*attr).stack_size);
    0
}

#[no_mangle]
pub unsafe extern "C" fn pthread_attr_setguardsize(attr: *mut Attr, size: usize) -> c_int {
    (*attr).guard_size = size;
    0
}

#[no_mangle]
pub unsafe extern "C" fn pthread_attr_getguardsize(attr: *const Attr, size: *mut usize) -> c_int {
    size.write((*attr).guard_size);
    0
}

/// The attributes thread `thread` runs with: its stack as `[addr, addr + size)`.
#[no_mangle]
pub unsafe extern "C" fn pthread_getattr_np(thread: u64, attr: *mut Attr) -> c_int {
    let rec = find_thread(thread);
    if rec.is_null() {
        return ESRCH;
    }
    let (lo, hi) = (*rec).stack.get();
    attr.write(Attr { stack_size: hi - lo, guard_size: STACK_GUARD, stack_addr: lo, _rest: [0; ATTR_REST] });
    0
}

// ---------------------------------------------------------------------------------------------
// Threads
// ---------------------------------------------------------------------------------------------

#[no_mangle]
pub extern "C" fn pthread_self() -> u64 {
    tcb_word(JIT_TCB_TID) as u64
}

/// A new thread's first code: its record goes behind `fs`, the thread's function runs, then
/// its thread-local destructors; returning to the kernel ends the thread.
extern "C" fn thread_main(arg: *mut u8) {
    let rec_ptr = arg as *mut ThreadRec;
    unsafe {
        let rec = &*rec_ptr;
        // Published here too, so the thread finds its own record before its creator is back.
        rec.tid.store(tcb_word(JIT_TCB_TID) as u64, Ordering::Release);
        rec.stack.set((tcb_word(JIT_TCB_STACK_LO), tcb_word(JIT_TCB_STACK_HI)));
        (*rec.alloc_cache.get()).enabled = true;
        set_tcb_word(JIT_TCB_USER, rec_ptr as usize);
        if let Some(start) = rec.start.take() {
            let mut run = || rec.result.set(start(rec.arg.get()));
            if let Some(env) = domain_env() { env.source.enter(&mut run); } else { run(); }
        }
        run_thread_exit(rec);
        // No signal reaches the thread from here on.
        rec.blocked.set(u64::MAX);
        if transition_joinable(&rec.state, FINISHED).is_err() {
            // Detached: nobody else will look at the record.
            set_tcb_word(JIT_TCB_USER, 0);
            forget_thread(rec_ptr);
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn pthread_create(out: *mut u64, attr: *const Attr, start: StartFn, arg: *mut c_void) -> c_int {
    let rec_ptr = heap::malloc(core::mem::size_of::<ThreadRec>()) as *mut ThreadRec;
    if rec_ptr.is_null() {
        return EAGAIN;
    }
    rec_ptr.write(ThreadRec::new());
    let rec = &*rec_ptr;
    rec.start.set(Some(start));
    rec.arg.set(arg);
    let me = self::rec();
    if !me.is_null() {
        rec.blocked.set((*me).blocked.get());
        // A thread held to a folder starts threads that are held to it too.
        rec.domain.set(domain_env());
        rec.fs_cap_len.set((*me).fs_cap_len.get());
        *rec.fs_cap.get() = *(*me).fs_cap.get();
        let _ = with_console_sink(|sink| {
            // SAFETY: the parent holds a strong count until the child owns its own.
            Arc::increment_strong_count(sink);
            rec.console_sink.set(sink);
        });
    }
    let stack_size = if attr.is_null() { 0 } else { (*attr).stack_size };
    // Listed before the spawn, with no id yet (nobody finds it by id 0) and pinned: the list's
    // lock is not held across the kernel's spawn, and the record outlives a thread that ends
    // and is detached before its id is back here.
    rec.state.store(JOINABLE | CREATOR_PIN, Ordering::Relaxed);
    THREADS.lock().push(RecPtr(rec_ptr));
    let tid = (pal().thread_spawn)(thread_main, rec_ptr as *mut u8, stack_size, 0);
    if tid == 0 {
        // The thread never started: nobody else has seen the record.
        do_forget_thread(rec_ptr);
        return EAGAIN;
    }
    rec.tid.store(tid, Ordering::Release);
    let prev = rec.state.fetch_and(!CREATOR_PIN, Ordering::AcqRel);
    if (prev & REAP_WANTED) != 0 {
        do_forget_thread(rec_ptr);
    }
    if !out.is_null() {
        out.write(tid);
    }
    0
}

/// Waits for `thread`'s end in the kernel: 0, or a negative errno. A kick's handlers run and the
/// wait goes on: a join never ends early.
fn join_in_kernel(thread: u64) -> c_int {
    loop {
        match (pal().thread_join)(thread) {
            e if e == -EINTR => run_pending_now(),
            done => return done,
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn pthread_join(thread: u64, result: *mut *mut c_void) -> c_int {
    let rec = find_thread(thread);
    if rec.is_null() {
        return ESRCH;
    }
    if ((*rec).state.load(Ordering::Acquire) & STATE_MASK) == DETACHED || thread == pthread_self() {
        return EINVAL;
    }
    let joined = join_in_kernel(thread);
    if joined != 0 {
        return -joined;
    }
    if !result.is_null() {
        result.write((*rec).result.get());
    }
    forget_thread(rec);
    0
}

#[no_mangle]
pub unsafe extern "C" fn pthread_detach(thread: u64) -> c_int {
    let rec = find_thread(thread);
    if rec.is_null() {
        return ESRCH;
    }
    match transition_joinable(&(*rec).state, DETACHED) {
        Ok(_) => {
            let detached = (pal().thread_detach)(thread);
            if detached != 0 && thread == pthread_self() {
                // Another thread waits to join this one and frees the record.
                (*rec).state.fetch_and(!STATE_MASK, Ordering::AcqRel);
                return -detached;
            }
            0
        }
        // Its code has ended already: once the kernel's thread is gone too (a join that does
        // not wait long), nothing reads the record any more.
        Err(FINISHED) => {
            join_in_kernel(thread);
            forget_thread(rec);
            0
        }
        Err(_) => EINVAL,
    }
}

#[no_mangle]
pub unsafe extern "C" fn pthread_setname_np(thread: u64, name: *const c_char) -> c_int {
    // The kernel names the calling thread; another thread's name stays as it is.
    if thread == pthread_self() {
        let name = crate::cstr(name);
        (pal().thread_set_name)(name.as_ptr(), name.len());
    }
    0
}

#[no_mangle]
pub unsafe extern "C" fn pthread_getname_np(thread: u64, out: *mut c_char, cap: usize) -> c_int {
    if cap == 0 {
        return crate::ERANGE;
    }
    let len = (pal().thread_get_name)(thread, out as *mut u8, cap - 1);
    out.add(len).write(0);
    0
}

/// Every thread's CPU clock is the one clock there is.
#[no_mangle]
pub unsafe extern "C" fn pthread_getcpuclockid(_thread: u64, clock: *mut c_int) -> c_int {
    clock.write(crate::syscall::CLOCK_THREAD_CPUTIME_ID);
    0
}

// ---------------------------------------------------------------------------------------------
// Keys and thread-exit calls
// ---------------------------------------------------------------------------------------------

/// A key's destructor: 0 free, 1 taken without one, else the function.
static KEY_DESTRUCTORS: [AtomicUsize; KEYS] = [const { AtomicUsize::new(0) }; KEYS];

#[no_mangle]
pub unsafe extern "C" fn pthread_key_create(key: *mut u32, destructor: Option<Destructor>) -> c_int {
    let value = destructor.map_or(1, |d| d as usize);
    for (i, slot) in KEY_DESTRUCTORS.iter().enumerate() {
        if slot.compare_exchange(0, value, Ordering::AcqRel, Ordering::Relaxed).is_ok() {
            key.write(i as u32);
            return 0;
        }
    }
    EAGAIN
}

/// The key is not handed out again: another thread may still hold a value under it.
#[no_mangle]
pub extern "C" fn pthread_key_delete(key: u32) -> c_int {
    match KEY_DESTRUCTORS.get(key as usize) {
        Some(slot) if slot.load(Ordering::Acquire) != 0 => {
            slot.store(1, Ordering::Release);
            0
        }
        _ => EINVAL,
    }
}

#[no_mangle]
pub unsafe extern "C" fn pthread_getspecific(key: u32) -> *mut c_void {
    let rec = rec();
    if rec.is_null() || key as usize >= KEYS {
        return core::ptr::null_mut();
    }
    (*(*rec).values.get())[key as usize]
}

#[no_mangle]
pub unsafe extern "C" fn pthread_setspecific(key: u32, value: *const c_void) -> c_int {
    let rec = rec();
    if rec.is_null() || key as usize >= KEYS {
        return EINVAL;
    }
    (*(*rec).values.get())[key as usize] = value as *mut c_void;
    0
}

/// Registers `run(object)` for the calling thread's end: how Rust's `thread_local!` values
/// with destructors are dropped.
#[no_mangle]
pub unsafe extern "C" fn __cxa_thread_atexit_impl(run: Destructor, object: *mut c_void, _dso: *mut c_void) -> c_int {
    let rec = rec();
    let call = heap::malloc(core::mem::size_of::<ExitCall>()) as *mut ExitCall;
    if rec.is_null() || call.is_null() {
        return -1;
    }
    call.write(ExitCall { run, object, next: (*rec).exit_calls.get() });
    (*rec).exit_calls.set(call);
    0
}

/// A thread's end: the registered calls, newest first, then the keys' destructors; again
/// while either leaves something behind, as a destructor may store a new value. Then the
/// thread's `malloc` magazines go back to the shared lists, and what it frees afterwards too.
unsafe fn run_thread_exit(rec: &ThreadRec) {
    for _ in 0..8 {
        let mut ran = false;
        loop {
            let call = rec.exit_calls.get();
            if call.is_null() {
                break;
            }
            rec.exit_calls.set((*call).next);
            let (run, object) = ((*call).run, (*call).object);
            heap::free(call as *mut c_void);
            run(object);
            ran = true;
        }
        for (key, slot) in KEY_DESTRUCTORS.iter().enumerate() {
            let destructor = slot.load(Ordering::Acquire);
            let value = (*rec.values.get())[key];
            if destructor > 1 && !value.is_null() {
                (*rec.values.get())[key] = core::ptr::null_mut();
                let destructor: Destructor = core::mem::transmute(destructor);
                destructor(value);
                ran = true;
            }
        }
        if !ran {
            break;
        }
    }
    rec.replace_console_sink(None);
    drop(rec.domain.take());
    heap::flush_thread_cache(rec.alloc_cache.get());
}

// ---------------------------------------------------------------------------------------------
// Waiting, and the pthread locks libgcc's unwinder takes
// ---------------------------------------------------------------------------------------------

/// Sleeps while `*word == expected`, for at most `timeout_ns` (-1: no limit). 0, or a
/// negative errno. A kick ends the sleep with `-EINTR` after its signal handlers ran.
pub(crate) fn futex_wait(word: *const u32, expected: u32, timeout_ns: i64) -> i32 {
    let result = (pal().futex_wait)(word, expected, timeout_ns);
    if result == -EINTR {
        // The kernel handed the kick over with the wake-up: what it was for runs here.
        run_pending_now();
    }
    result
}

pub(crate) fn futex_wake(word: *const u32, count: u32) -> u32 {
    (pal().futex_wake)(word, count)
}

/// While it lives a signal handler ends the calling thread's wait on `word`, also one that runs on
/// the way to the sleep: it bumps `word`, so a `futex_wait` on the value read before it returns at
/// once. A signal the mask holds back, or one without a handler, ends nothing. They nest: a
/// handler may wait too.
pub(crate) struct SignalWatch<'a> {
    rec: *const ThreadRec,
    outer: *const AtomicU32,
    handled: u32,
    _word: core::marker::PhantomData<&'a AtomicU32>,
}

impl<'a> SignalWatch<'a> {
    pub(crate) fn new(word: &'a AtomicU32) -> Self {
        let rec = rec();
        // SAFETY: a thread's record lives as long as the thread runs.
        let (outer, handled) = match unsafe { rec.as_ref() } {
            Some(rec) => (rec.signal_word.replace(word), rec.handled.get()),
            None => (core::ptr::null(), 0),
        };
        Self { rec, outer, handled, _word: core::marker::PhantomData }
    }

    /// Whether a handler ran since `new`.
    pub(crate) fn interrupted(&self) -> bool {
        // SAFETY: as in `new`; the raw pointer keeps the watch on its thread.
        unsafe { self.rec.as_ref() }.is_some_and(|rec| rec.handled.get() != self.handled)
    }
}

impl Drop for SignalWatch<'_> {
    fn drop(&mut self) {
        // SAFETY: as in `new`.
        if let Some(rec) = unsafe { self.rec.as_ref() } { rec.signal_word.set(self.outer); }
    }
}

/// `nanosleep`: a relative sleep on the monotonic clock. It always sleeps the whole time, so
/// `remain` is never written. What the standard library's `thread::sleep` calls.
#[no_mangle]
pub unsafe extern "C" fn nanosleep(request: *const crate::syscall::Timespec, remain: *mut crate::syscall::Timespec) -> c_int {
    match crate::syscall::clock_nanosleep(1, 0, request, remain) {
        0 => 0,
        errno => fail(errno),
    }
}

/// Sleeps for `ns` nanoseconds, signal handlers running in between.
pub(crate) fn sleep_ns(ns: u64) {
    let word = AtomicU32::new(0);
    let deadline = (pal().monotonic_ns)().saturating_add(ns);
    loop {
        let now = (pal().monotonic_ns)();
        if now >= deadline {
            return;
        }
        if futex_wait(word.as_ptr(), 0, (deadline - now).min(i64::MAX as u64) as i64) == -ETIMEDOUT {
            return;
        }
    }
}

/// The first word of a `pthread_mutex_t` (whose static initialiser is all zero) is a
/// `RawFutexMutex`: 0 free, 1 held, 2 held with a thread waiting.
#[no_mangle]
pub unsafe extern "C" fn pthread_mutex_lock(mutex: *mut c_void) -> c_int {
    RawFutexMutex::from_word(mutex as *const u32).lock_raw();
    0
}

#[no_mangle]
pub unsafe extern "C" fn pthread_mutex_unlock(mutex: *mut c_void) -> c_int {
    RawFutexMutex::from_word(mutex as *const u32).unlock_raw();
    0
}

/// The first word of a `pthread_cond_t` counts its broadcasts.
#[no_mangle]
pub unsafe extern "C" fn pthread_cond_wait(cond: *mut c_void, mutex: *mut c_void) -> c_int {
    let word = &*(cond as *const AtomicU32);
    let seen = word.load(Ordering::Acquire);
    pthread_mutex_unlock(mutex);
    futex_wait(word.as_ptr(), seen, -1);
    pthread_mutex_lock(mutex);
    0
}

#[no_mangle]
pub unsafe extern "C" fn pthread_cond_broadcast(cond: *mut c_void) -> c_int {
    let word = &*(cond as *const AtomicU32);
    word.fetch_add(1, Ordering::AcqRel);
    futex_wake(word.as_ptr(), u32::MAX);
    0
}

/// A `pthread_once_t`: 0 not run, 1 running, 2 done.
#[no_mangle]
pub unsafe extern "C" fn pthread_once(once: *mut c_int, run: extern "C" fn()) -> c_int {
    let word = &*(once as *const AtomicU32);
    loop {
        match word.compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => {
                run();
                word.store(2, Ordering::Release);
                futex_wake(word.as_ptr(), u32::MAX);
                return 0;
            }
            Err(2) => return 0,
            Err(_) => {
                futex_wait(word.as_ptr(), 1, -1);
            }
        }
    }
}

/// The first word of a `pthread_rwlock_t` (whose static initialiser is all zero) is a
/// writer-fair `RawFutexRwLock`: a waiting writer holds off new readers.
#[no_mangle]
pub unsafe extern "C" fn pthread_rwlock_rdlock(rwlock: *mut c_void) -> c_int {
    RawFutexRwLock::from_word(rwlock as *const u32).read_lock_raw();
    0
}

#[no_mangle]
pub unsafe extern "C" fn pthread_rwlock_wrlock(rwlock: *mut c_void) -> c_int {
    RawFutexRwLock::from_word(rwlock as *const u32).write_lock_raw();
    0
}

#[no_mangle]
pub unsafe extern "C" fn pthread_rwlock_unlock(rwlock: *mut c_void) -> c_int {
    RawFutexRwLock::from_word(rwlock as *const u32).unlock_raw();
    0
}

// ---------------------------------------------------------------------------------------------
// Signals
// ---------------------------------------------------------------------------------------------

const SIG_DFL: usize = 0;
const SIG_IGN: usize = 1;
const SIG_ERR: usize = usize::MAX;
const SA_SIGINFO: c_int = 4;
const SA_NODEFER: c_int = 0x4000_0000;
const SA_RESETHAND: c_int = 0x8000_0000u32 as c_int;
const SS_DISABLE: c_int = 2;
const SIG_BLOCK: c_int = 0;
const SIG_UNBLOCK: c_int = 1;
const SIG_SETMASK: c_int = 2;
/// `si_code` values.
const SI_USER: c_int = 0;
const SI_KERNEL: c_int = 0x80;
const SI_TKILL: c_int = -6;
const SEGV_MAPERR: c_int = 1;
const SEGV_ACCERR: c_int = 2;
const FPE_INTDIV: c_int = 1;
const ILL_ILLOPN: c_int = 2;
const TRAP_BRKPT: c_int = 1;

/// glibc's `struct sigaction` on x86-64.
#[repr(C)]
pub struct SigAction {
    handler: usize,
    mask: [u64; 16],
    flags: c_int,
    _pad: c_int,
    restorer: usize,
}

/// One signal's registered action, each field on its own: a handler reads them from the
/// fault hook, where no lock may be taken.
struct Action {
    handler: AtomicUsize,
    mask: AtomicU64,
    flags: AtomicU32,
    restorer: AtomicUsize,
}

static ACTIONS: [Action; SIGMAX as usize + 1] =
    [const { Action { handler: AtomicUsize::new(SIG_DFL), mask: AtomicU64::new(0), flags: AtomicU32::new(0), restorer: AtomicUsize::new(0) } }; SIGMAX as usize + 1];

#[inline]
fn bit(signal: c_int) -> u64 {
    1 << (signal - 1)
}

#[no_mangle]
pub extern "C" fn __libc_current_sigrtmin() -> c_int {
    SIGRTMIN
}

#[no_mangle]
pub extern "C" fn __libc_current_sigrtmax() -> c_int {
    SIGMAX
}

#[no_mangle]
pub unsafe extern "C" fn sigemptyset(set: *mut [u64; 16]) -> c_int {
    set.write([0; 16]);
    0
}

#[no_mangle]
pub unsafe extern "C" fn sigaddset(set: *mut [u64; 16], signal: c_int) -> c_int {
    if !(1..=SIGMAX).contains(&signal) {
        return fail(EINVAL);
    }
    (*set)[0] |= bit(signal);
    0
}

#[no_mangle]
pub unsafe extern "C" fn sigaction(signal: c_int, new: *const SigAction, old: *mut SigAction) -> c_int {
    if !(1..=SIGMAX).contains(&signal) {
        return fail(EINVAL);
    }
    let action = &ACTIONS[signal as usize];
    if !old.is_null() {
        let mut mask = [0u64; 16];
        mask[0] = action.mask.load(Ordering::Acquire);
        old.write(SigAction {
            handler: action.handler.load(Ordering::Acquire),
            mask,
            flags: action.flags.load(Ordering::Acquire) as c_int,
            _pad: 0,
            restorer: action.restorer.load(Ordering::Acquire),
        });
    }
    if !new.is_null() {
        action.mask.store((*new).mask[0], Ordering::Release);
        action.flags.store((*new).flags as u32, Ordering::Release);
        action.restorer.store((*new).restorer, Ordering::Release);
        action.handler.store((*new).handler, Ordering::Release);
    }
    0
}

#[no_mangle]
pub extern "C" fn signal(signal: c_int, handler: usize) -> usize {
    if !(1..=SIGMAX).contains(&signal) {
        crate::set_errno(EINVAL);
        return SIG_ERR;
    }
    let action = &ACTIONS[signal as usize];
    action.mask.store(0, Ordering::Release);
    action.flags.store(0, Ordering::Release);
    action.handler.swap(handler, Ordering::AcqRel)
}

#[no_mangle]
pub unsafe extern "C" fn pthread_sigmask(how: c_int, set: *const [u64; 16], old: *mut [u64; 16]) -> c_int {
    let rec = rec();
    if rec.is_null() {
        return EINVAL;
    }
    let rec = &*rec;
    let before = rec.blocked.get();
    if !old.is_null() {
        let mut mask = [0u64; 16];
        mask[0] = before;
        old.write(mask);
    }
    if !set.is_null() {
        let set = (*set)[0];
        rec.blocked.set(match how {
            SIG_BLOCK => before | set,
            SIG_UNBLOCK => before & !set,
            SIG_SETMASK => set,
            _ => return EINVAL,
        });
        if rec.pending.load(Ordering::Acquire) & !rec.blocked.get() != 0 {
            // A signal that waited behind the mask is taken at the thread's next interrupt.
            (pal().thread_kick)(rec.tid.load(Ordering::Acquire));
        }
    }
    0
}

/// glibc's `stack_t`.
#[repr(C)]
pub struct StackT {
    sp: usize,
    flags: c_int,
    size: usize,
}

#[no_mangle]
pub unsafe extern "C" fn sigaltstack(new: *const StackT, old: *mut StackT) -> c_int {
    let rec = rec();
    if rec.is_null() {
        return fail(EINVAL);
    }
    let (sp, flags, size) = (*rec).alt_stack.get();
    if !old.is_null() {
        old.write(StackT { sp, flags, size });
    }
    if !new.is_null() {
        (*rec).alt_stack.set(((*new).sp, (*new).flags, (*new).size));
    }
    0
}

#[no_mangle]
pub unsafe extern "C" fn pthread_kill(thread: u64, signal: c_int) -> c_int {
    if !(0..=SIGMAX).contains(&signal) {
        return EINVAL;
    }
    if thread == 0 {
        return ESRCH;
    }
    // Found and marked under the list's lock: the record cannot be freed in between.
    let threads = THREADS.lock();
    let Some(rec) = threads.iter().map(|r| r.0).find(|&r| (*r).tid.load(Ordering::Acquire) == thread) else { return ESRCH };
    let st = (*rec).state.load(Ordering::Acquire);
    if (st & STATE_MASK) == FINISHED || (st & REAP_WANTED) != 0 {
        return ESRCH;
    }
    if signal != 0 {
        (*rec).pending.fetch_or(bit(signal), Ordering::AcqRel);
    }
    drop(threads);
    if signal != 0 {
        (pal().thread_kick)(thread);
    }
    0
}

/// Runs the calling thread's handler for `signal` here and now.
#[no_mangle]
pub unsafe extern "C" fn raise(signal: c_int) -> c_int {
    if !(1..=SIGMAX).contains(&signal) {
        return fail(EINVAL);
    }
    let rec = rec();
    if rec.is_null() {
        return fail(EINVAL);
    }
    let rec = &*rec;
    if rec.blocked.get() & bit(signal) != 0 {
        rec.pending.fetch_or(bit(signal), Ordering::AcqRel);
        return 0;
    }
    let mut context = here();
    if !deliver(rec, signal, &mut context, SI_TKILL, 0) {
        default_action(signal);
    }
    0
}

#[no_mangle]
pub unsafe extern "C" fn kill(pid: c_int, signal: c_int) -> c_int {
    if pid != crate::syscall::PID && pid != 0 {
        return fail(ESRCH);
    }
    if signal == 0 {
        return 0;
    }
    raise(signal)
}

/// Sleeps until a signal handler has run.
#[no_mangle]
pub extern "C" fn pause() -> c_int {
    let word = AtomicU32::new(0);
    while futex_wait(word.as_ptr(), 0, -1) != -EINTR {}
    fail(EINTR)
}

/// What a signal without a handler does: the ones that end a process end the image.
fn default_action(signal: c_int) {
    // SIGCHLD, SIGCONT, SIGURG, SIGWINCH and the stop signals do nothing here.
    if !matches!(signal, 17 | 18 | 19 | 20 | 21 | 22 | 23 | 28) {
        crate::_exit(128 + signal);
    }
}

/// `abort`: the handler for `signal` if there is one, and then the end either way.
pub(crate) fn raise_fatal(signal: c_int) -> ! {
    let rec = rec();
    if !rec.is_null() {
        let mut context = here();
        unsafe { deliver(&*rec, signal, &mut context, SI_TKILL, 0) };
    }
    crate::_exit(128 + signal)
}

/// A context for a handler that is called outside the kernel's upcall: it names this place.
#[inline(always)]
fn here() -> FaultContext {
    let (rsp, rbp): (u64, u64);
    #[cfg(target_arch = "x86_64")]
    unsafe {
        core::arch::asm!("mov {sp}, rsp", "mov {bp}, rbp", sp = out(reg) rsp, bp = out(reg) rbp, options(nomem, nostack, preserves_flags));
    }
    #[cfg(target_arch = "aarch64")]
    unsafe {
        core::arch::asm!("mov {s}, sp", "mov {f}, x29", s = out(reg) rsp, f = out(reg) rbp, options(nomem, nostack, preserves_flags));
    }
    FaultContext { vector: FAULT_VEC_KICK, error_code: 0, cr2: 0, rip: here as *const () as u64, rsp, rbp, rdi: 0, rsi: 0, lr: 0 }
}

#[cfg(target_arch = "x86_64")]
const UC_GREGS: usize = 40;
#[cfg(target_arch = "x86_64")]
const UC_SIGMASK: usize = 296;
#[cfg(target_arch = "x86_64")]
const UC_FPREGS_PTR: usize = 224;
#[cfg(target_arch = "x86_64")]
const UC_FPREGS_MEM: usize = 424;
#[cfg(target_arch = "x86_64")]
const UC_LEN: usize = 968;
#[cfg(target_arch = "x86_64")]
const REG_RDI: usize = 8;
#[cfg(target_arch = "x86_64")]
const REG_RSI: usize = 9;
#[cfg(target_arch = "x86_64")]
const REG_RBP: usize = 10;
#[cfg(target_arch = "x86_64")]
const REG_RSP: usize = 15;
#[cfg(target_arch = "x86_64")]
const REG_RIP: usize = 16;
#[cfg(target_arch = "x86_64")]
const REG_ERR: usize = 19;
#[cfg(target_arch = "x86_64")]
const REG_TRAPNO: usize = 20;
#[cfg(target_arch = "x86_64")]
const REG_CR2: usize = 22;

#[cfg(target_arch = "aarch64")]
const UC_SIGMASK: usize = 40;
#[cfg(target_arch = "aarch64")]
const UC_MCONTEXT: usize = 176;
#[cfg(target_arch = "aarch64")]
const UC_FAULT_ADDR: usize = UC_MCONTEXT;
#[cfg(target_arch = "aarch64")]
const UC_X0: usize = UC_MCONTEXT + 8;
#[cfg(target_arch = "aarch64")]
const UC_X1: usize = UC_MCONTEXT + 16;
#[cfg(target_arch = "aarch64")]
const UC_FP: usize = UC_MCONTEXT + 8 + 29 * 8;
#[cfg(target_arch = "aarch64")]
const UC_LR: usize = UC_FP + 8;
#[cfg(target_arch = "aarch64")]
const UC_SP: usize = 432;
#[cfg(target_arch = "aarch64")]
const UC_PC: usize = 440;
#[cfg(target_arch = "aarch64")]
const UC_LEN: usize = 512;

#[repr(C, align(16))]
struct UContext([u8; UC_LEN]);

#[repr(C, align(8))]
struct SigInfo([u8; 128]);

/// Calls the handler registered for `signal` with `context` as its `ucontext_t`, and writes
/// the registers it changed back. False when the signal has no handler.
unsafe fn deliver(rec: &ThreadRec, signal: c_int, context: &mut FaultContext, code: c_int, fault_addr: u64) -> bool {
    let action = &ACTIONS[signal as usize];
    let handler = action.handler.load(Ordering::Acquire);
    if handler == SIG_DFL {
        return false;
    }
    if handler == SIG_IGN {
        return true;
    }
    let flags = action.flags.load(Ordering::Acquire) as c_int;
    if flags & SA_RESETHAND != 0 {
        action.handler.store(SIG_DFL, Ordering::Release);
    }

    let mut info = SigInfo([0; 128]);
    let info_ptr = info.0.as_mut_ptr();
    (info_ptr as *mut c_int).write(signal);
    (info_ptr.add(8) as *mut c_int).write(code);
    if code == SI_TKILL || code == SI_USER {
        (info_ptr.add(16) as *mut c_int).write(crate::syscall::PID); // si_pid
    } else {
        (info_ptr.add(16) as *mut u64).write(fault_addr); // si_addr
    }

    let before = rec.blocked.get();
    // The handler may interrupt a guarded copy. Its own copies and faults are not that one's.
    let guard = rec.guard_resume.replace(0);
    let mut uc = UContext([0; UC_LEN]);
    let uc_ptr = uc.0.as_mut_ptr();
    let (alt_sp, alt_flags, alt_size) = rec.alt_stack.get();
    (uc_ptr.add(16) as *mut usize).write(alt_sp);
    (uc_ptr.add(24) as *mut c_int).write(alt_flags);
    (uc_ptr.add(32) as *mut usize).write(alt_size);
    #[cfg(target_arch = "x86_64")]
    {
        let gregs = uc_ptr.add(UC_GREGS) as *mut u64;
        gregs.add(REG_RDI).write(context.rdi);
        gregs.add(REG_RSI).write(context.rsi);
        gregs.add(REG_RBP).write(context.rbp);
        gregs.add(REG_RSP).write(context.rsp);
        gregs.add(REG_RIP).write(context.rip);
        gregs.add(REG_ERR).write(context.error_code);
        gregs.add(REG_TRAPNO).write(context.vector);
        gregs.add(REG_CR2).write(context.cr2);
        (uc_ptr.add(UC_FPREGS_PTR) as *mut usize).write(uc_ptr.add(UC_FPREGS_MEM) as usize);
    }
    #[cfg(target_arch = "aarch64")]
    {
        (uc_ptr.add(UC_FAULT_ADDR) as *mut u64).write(context.cr2);
        (uc_ptr.add(UC_X0) as *mut u64).write(context.rdi);
        (uc_ptr.add(UC_X1) as *mut u64).write(context.rsi);
        (uc_ptr.add(UC_FP) as *mut u64).write(context.rbp);
        (uc_ptr.add(UC_LR) as *mut u64).write(context.lr);
        (uc_ptr.add(UC_SP) as *mut u64).write(context.rsp);
        (uc_ptr.add(UC_PC) as *mut u64).write(context.rip);
    }
    (uc_ptr.add(UC_SIGMASK) as *mut u64).write(before);

    // While the handler runs its own signal stays out, with the others its action names.
    rec.blocked.set(before | action.mask.load(Ordering::Acquire) | if flags & SA_NODEFER != 0 { 0 } else { bit(signal) });
    if flags & SA_SIGINFO != 0 {
        let handler: extern "C" fn(c_int, *mut u8, *mut u8) = core::mem::transmute(handler);
        handler(signal, info_ptr, uc_ptr);
    } else {
        let handler: extern "C" fn(c_int) = core::mem::transmute(handler);
        handler(signal);
    }
    rec.handled.set(rec.handled.get().wrapping_add(1));
    // SAFETY: a `SignalWatch` on this thread borrows the word.
    if let Some(word) = rec.signal_word.get().as_ref() { word.fetch_add(1, Ordering::SeqCst); }
    let interrupted_at = context.rip;
    // As a return from a Linux handler does: the mask and the registers come from the context.
    rec.blocked.set((uc_ptr.add(UC_SIGMASK) as *const u64).read());
    #[cfg(target_arch = "x86_64")]
    {
        let gregs = uc_ptr.add(UC_GREGS) as *const u64;
        context.rdi = gregs.add(REG_RDI).read();
        context.rsi = gregs.add(REG_RSI).read();
        context.rbp = gregs.add(REG_RBP).read();
        context.rsp = gregs.add(REG_RSP).read();
        context.rip = gregs.add(REG_RIP).read();
    }
    #[cfg(target_arch = "aarch64")]
    {
        context.rdi = (uc_ptr.add(UC_X0) as *const u64).read();
        context.rsi = (uc_ptr.add(UC_X1) as *const u64).read();
        context.rbp = (uc_ptr.add(UC_FP) as *const u64).read();
        context.rsp = (uc_ptr.add(UC_SP) as *const u64).read();
        context.rip = (uc_ptr.add(UC_PC) as *const u64).read();
    }
    if context.rip == interrupted_at {
        rec.guard_resume.set(guard);
    } else {
        // The thread goes on elsewhere: a wait it was in is never dropped, a copy never ends.
        rec.signal_word.set(core::ptr::null());
    }
    true
}

/// Runs the handlers of the signals raised for the calling thread that its mask lets through.
/// True when a handler ran.
unsafe fn run_pending(rec: &ThreadRec, context: &mut FaultContext) -> bool {
    let mut ran = false;
    loop {
        let ready = rec.pending.load(Ordering::Acquire) & !rec.blocked.get();
        if ready == 0 {
            return ran;
        }
        let signal = ready.trailing_zeros() as c_int + 1;
        rec.pending.fetch_and(!bit(signal), Ordering::AcqRel);
        if deliver(rec, signal, context, SI_TKILL, 0) {
            ran = true;
        } else {
            default_action(signal);
        }
    }
}

/// The same from ordinary code (a sleep that a kick ended, or the release of the last lock
/// a kick was put off behind): the handlers see this place as the interrupted one, and a
/// register they change is not followed. Out of line: its signal frames stay off the stack
/// of every lock release.
#[cold]
#[inline(never)]
fn run_pending_now() {
    let rec = rec();
    if rec.is_null() {
        return;
    }
    let rec = unsafe { &*rec };
    if rec.lock_depth.get() != 0 {
        rec.kick_deferred.set(true);
        return;
    }
    let mut context = here();
    unsafe { run_pending(rec, &mut context) };
}

/// The kernel's upcall: a fault of the image's code on this thread, or a kick for it.
pub(crate) extern "C" fn fault_hook(context: *mut FaultContext) -> PalFaultAction {
    let context = unsafe { &mut *context };
    let rec = rec();
    if rec.is_null() {
        return if context.vector == FAULT_VEC_KICK { PalFaultAction::Ignore } else { PalFaultAction::Die };
    }
    let rec = unsafe { &*rec };
    if context.vector == FAULT_VEC_KICK {
        if rec.lock_depth.get() != 0 {
            rec.kick_deferred.set(true);
            return PalFaultAction::Ignore;
        }
        return if unsafe { run_pending(rec, context) } { PalFaultAction::Resume } else { PalFaultAction::Ignore };
    }
    // A guarded copy that touched memory which is not there continues at its failure exit.
    let resume = rec.guard_resume.replace(0);
    if resume != 0 {
        context.rip = resume as u64;
        return PalFaultAction::Resume;
    }
    let (signal, code, addr) = match context.vector {
        FAULT_VEC_DIVIDE => (SIGFPE, FPE_INTDIV, context.rip),
        FAULT_VEC_SIMD => (SIGFPE, 0, context.rip),
        FAULT_VEC_BREAKPOINT => (SIGTRAP, TRAP_BRKPT, context.rip),
        FAULT_VEC_INVALID_OPCODE => (SIGILL, ILL_ILLOPN, context.rip),
        FAULT_VEC_PAGE_FAULT => {
            #[cfg(target_arch = "aarch64")]
            let reason = PageFaultKind::arm64(context.error_code);
            #[cfg(target_arch = "x86_64")]
            let reason = PageFaultKind::x86_64(context.error_code);
            let code = match reason {
                PageFaultKind::Unmapped => SEGV_MAPERR,
                PageFaultKind::Access => SEGV_ACCERR,
                PageFaultKind::Other => SI_KERNEL,
            };
            (SIGSEGV, code, context.cr2)
        }
        FAULT_VEC_GENERAL_PROTECTION => (SIGSEGV, SI_KERNEL, 0),
        _ => return PalFaultAction::Die,
    };
    // A fault inside this library's own tables, or in the handler for the same fault, has
    // nobody left to handle it.
    let handler = ACTIONS[signal as usize].handler.load(Ordering::Acquire);
    if rec.lock_depth.get() != 0 || rec.blocked.get() & bit(signal) != 0 || handler == SIG_DFL || handler == SIG_IGN {
        return PalFaultAction::Die;
    }
    if unsafe { deliver(rec, signal, context, code, addr) } {
        PalFaultAction::Resume
    } else {
        PalFaultAction::Die
    }
}

/// Copies `len` bytes that may not be there: false when reading `src` (or writing `dst`)
/// faulted, with nothing else disturbed.
pub(crate) unsafe fn copy_guarded(dst: *mut u8, src: *const u8, len: usize) -> bool {
    let rec = rec();
    if rec.is_null() {
        return false;
    }
    let slot = (*rec).guard_resume.as_ptr();
    let ok: u64;
    #[cfg(target_arch = "x86_64")]
    core::arch::asm!(
        "lea {t}, [rip + 3f]",
        "mov qword ptr [{slot}], {t}",
        "rep movsb",
        "mov qword ptr [{slot}], 0",
        "mov {t}, 1",
        "jmp 4f",
        "3:",
        "xor {t:e}, {t:e}",
        "4:",
        slot = in(reg) slot,
        t = out(reg) ok,
        inout("rcx") len => _,
        inout("rdi") dst => _,
        inout("rsi") src => _,
        options(nostack),
    );
    #[cfg(target_arch = "aarch64")]
    core::arch::asm!(
        "adr {t}, 3f",
        "str {t}, [{slot}]",
        "cbz {len}, 2f",
        "1:",
        "ldrb {b:w}, [{src}], #1",
        "strb {b:w}, [{dst}], #1",
        "subs {len}, {len}, #1",
        "b.ne 1b",
        "2:",
        "str xzr, [{slot}]",
        "mov {t}, #1",
        "b 4f",
        "3:",
        "mov {t}, #0",
        "4:",
        slot = in(reg) slot,
        t = out(reg) ok,
        b = out(reg) _,
        dst = inout(reg) dst => _,
        src = inout(reg) src => _,
        len = inout(reg) len => _,
        options(nostack),
    );
    ok != 0
}
