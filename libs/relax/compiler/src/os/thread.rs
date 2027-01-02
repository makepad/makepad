//! Threads: ids (what the unit lock records as owner), names, stack bounds, the watchdog's
//! interrupt, realtime policy queries, fork hooks.
//!
//! - `current()`: the calling thread's id (nonzero; pthread_t on unix).
//! - `name(t)`: a thread's name for diagnostics.
//! - `set_own_name(name)`: names the calling thread at the OS (and for `name`).
//! - `kick(t)`: interrupts thread `t` for the hang watchdog / RELAX_COMPILE_WATCH: the fault
//!   layer's handler then runs on that thread (jit::on_watchdog decides what it does).
//! - `realtime()`: the calling thread runs under a real-time policy (an audio callback thread:
//!   SCHED_FIFO/RR on Linux, a time-constraint policy on macOS).
//! - `fork()`: the C library's fork (unix), for the fork the loader hands to programs.
//! - `exit_now(code)`: ends the process at once (no atexit handlers, no unwinding).

pub use imp::*;

#[cfg(unix)]
mod unix {
    extern "C" {
        pub fn pthread_self() -> usize;
        fn pthread_kill(t: usize, sig: i32) -> i32;
        fn pthread_detach(t: usize) -> i32;
        fn pthread_getname_np(t: usize, name: *mut u8, len: usize) -> i32;
        #[cfg(target_vendor = "apple")]
        fn pthread_setname_np(name: *const std::ffi::c_char) -> i32;
        #[cfg(not(target_vendor = "apple"))]
        fn pthread_setname_np(t: usize, name: *const std::ffi::c_char) -> i32;
        #[link_name = "fork"]
        fn libc_fork() -> i32;
        fn _exit(code: i32) -> !;
    }

    pub fn current() -> u64 {
        unsafe { pthread_self() as u64 }
    }

    /// The calling thread's run ended, so nobody has its handle any more: the system frees the
    /// thread once it is gone. (Refused where it was detached already or a join waits for it.)
    pub fn disown_current() {
        unsafe { pthread_detach(pthread_self()) };
    }

    /// The calling thread's name into `b`: its length (no allocation; a fault report's).
    pub fn own_name(b: &mut [u8; 64]) -> usize {
        unsafe { pthread_getname_np(pthread_self(), b.as_mut_ptr(), b.len()) };
        b.iter().position(|&c| c == 0).unwrap_or(0)
    }

    /// Names of the threads that noted themselves (`note_current`), by handle. Another thread's
    /// name is read from here and never through its handle: `pthread_getname_np` of a thread that
    /// has ended reads its freed descriptor (glibc: `pd->tid` in the unmapped stack) -- the x64
    /// UI-thread segfault in `pthread_getname_np` when a main-stall line named the thread whose
    /// owner request the main thread had waited behind, after that thread ended. Fixed slots and
    /// a spin lock: no allocation, any phase. A handle reused by a new thread is noted again.
    mod names {
        use std::sync::atomic::{AtomicBool, Ordering};
        const N: usize = 1024;
        pub const LEN: usize = 32;
        struct Table {
            lock: AtomicBool,
            next: std::cell::UnsafeCell<usize>,
            slots: std::cell::UnsafeCell<[(u64, [u8; LEN]); N]>,
        }
        unsafe impl Sync for Table {}
        static TABLE: Table = Table { lock: AtomicBool::new(false), next: std::cell::UnsafeCell::new(0), slots: std::cell::UnsafeCell::new([(0, [0; LEN]); N]) };
        fn with<R>(f: impl FnOnce(&mut usize, &mut [(u64, [u8; LEN]); N]) -> R) -> R {
            while TABLE.lock.compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed).is_err() {
                std::hint::spin_loop();
            }
            let r = f(unsafe { &mut *TABLE.next.get() }, unsafe { &mut *TABLE.slots.get() });
            TABLE.lock.store(false, Ordering::Release);
            r
        }
        pub fn put(t: u64, name: &[u8]) {
            let mut b = [0u8; LEN];
            let k = name.len().min(LEN);
            b[..k].copy_from_slice(&name[..k]);
            with(|next, slots| match slots.iter().position(|s| s.0 == t) {
                Some(i) => slots[i].1 = b,
                None => {
                    // (the oldest entry goes when the table is full: its thread most likely ended)
                    slots[*next % N] = (t, b);
                    *next += 1;
                }
            });
        }
        pub fn get(t: u64) -> Option<[u8; LEN]> {
            with(|_, slots| slots.iter().find(|s| s.0 == t).map(|s| s.1))
        }
    }

    thread_local! {
        static NOTED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    /// Names the calling thread at the OS, cut to what it keeps (Linux 15 bytes, macOS 63), and
    /// for `name`.
    pub fn set_own_name(name: &str) {
        let keep = if cfg!(target_vendor = "apple") { 63 } else { 15 };
        let mut k = name.len().min(keep);
        while !name.is_char_boundary(k) {
            k -= 1;
        }
        let mut b = [0u8; 64];
        b[..k].copy_from_slice(&name.as_bytes()[..k]);
        #[cfg(target_vendor = "apple")]
        unsafe { pthread_setname_np(b.as_ptr().cast()) };
        #[cfg(not(target_vendor = "apple"))]
        unsafe { pthread_setname_np(pthread_self(), b.as_ptr().cast()) };
        names::put(current(), &b[..k]);
        let _ = NOTED.try_with(|n| n.set(true));
    }

    /// Records the calling thread's name for `name` (once per thread; one thread-local read after).
    #[inline]
    pub fn note_current() {
        if NOTED.try_with(|n| n.replace(true)).unwrap_or(true) {
            return;
        }
        let mut b = [0u8; 64];
        let n = own_name(&mut b);
        names::put(current(), &b[..n]);
    }

    /// A thread's name, for diagnostics: the calling thread's own, or what a thread noted
    /// (`note_current`) while it ran ("thread <handle>" when it never did).
    pub fn name(t: u64) -> String {
        if t == current() {
            let mut b = [0u8; 64];
            let n = own_name(&mut b);
            return String::from_utf8_lossy(&b[..n]).into_owned();
        }
        match names::get(t) {
            Some(b) => {
                let n = b.iter().position(|&c| c == 0).unwrap_or(names::LEN);
                String::from_utf8_lossy(&b[..n]).into_owned()
            }
            None => format!("thread {t:#x}"),
        }
    }

    /// The kicks on their way to each thread. A delivery of the watchdog's signal is a kick
    /// only when its thread has one pending here (`take_kick`); any other is the program's own and
    /// goes to its handler (`os::fault::not_a_kick`). Real-time signals queue (Linux, Android):
    /// each kick is one delivery and the count is exact. macOS's SIGEMT does not: two kicks
    /// pending at once are one delivery and leave one counted, so a later SIGEMT of the program's
    /// on that thread is taken as a kick (only a program that handles SIGEMT can see that).
    /// The kicker claims a thread's entry (a full chunk links another: nothing allocates in a
    /// handler); the handler only reads and counts down; the thread gives its entries back at its
    /// end with the signal blocked first (`kicks_done`), so no kick counted there arrives on it.
    /// Linux drops a signal still pending on a thread that ends; Darwin hands it to the process,
    /// and another thread takes it: there it is a kick on its way that no thread counts
    /// (`take_moved_kick`).
    mod kicks {
        use std::sync::atomic::{AtomicPtr, AtomicU64, Ordering::SeqCst};
        const N: usize = 64;
        pub struct Entry {
            pub thread: AtomicU64,
            pub pending: AtomicU64,
        }
        struct Chunk {
            entries: [Entry; N],
            next: AtomicPtr<Chunk>,
        }
        #[allow(clippy::declare_interior_mutable_const)]
        const FREE: Entry = Entry { thread: AtomicU64::new(0), pending: AtomicU64::new(0) };
        static FIRST: Chunk = Chunk { entries: [FREE; N], next: AtomicPtr::new(std::ptr::null_mut()) };

        pub fn entries() -> impl Iterator<Item = &'static Entry> {
            let mut c: Option<&'static Chunk> = Some(&FIRST);
            std::iter::from_fn(move || {
                let this = c?;
                c = unsafe { this.next.load(SeqCst).as_ref() };
                Some(this)
            })
            .flat_map(|c| c.entries.iter())
        }

        /// `t`'s entry, claimed when it has none: a free one, else one of a new chunk.
        pub fn claim(t: u64) -> &'static Entry {
            loop {
                if let Some(e) = entries().find(|e| e.thread.load(SeqCst) == t) {
                    return e;
                }
                if let Some(e) = entries().find(|e| e.thread.compare_exchange(0, t, SeqCst, SeqCst).is_ok()) {
                    return e;
                }
                let mut last = &FIRST;
                while let Some(next) = unsafe { last.next.load(SeqCst).as_ref() } {
                    last = next;
                }
                let new = Box::into_raw(Box::new(Chunk { entries: [FREE; N], next: AtomicPtr::new(std::ptr::null_mut()) }));
                if last.next.compare_exchange(std::ptr::null_mut(), new, SeqCst, SeqCst).is_err() {
                    drop(unsafe { Box::from_raw(new) });
                }
            }
        }
    }

    /// Interrupts thread `t` for the hang watchdog / RELAX_COMPILE_WATCH / a run's end: the
    /// watchdog's signal, counted as a kick on its way (`kicks`).
    pub fn kick(t: u64) {
        use std::sync::atomic::Ordering::SeqCst;
        let e = loop {
            let e = kicks::claim(t);
            e.pending.fetch_add(1, SeqCst);
            // (the thread gave the entry back at its end meanwhile: the count goes with it)
            if e.thread.load(SeqCst) == t {
                break e;
            }
            e.pending.fetch_sub(1, SeqCst);
        };
        ON_THE_WAY.fetch_add(1, SeqCst);
        if unsafe { pthread_kill(t as usize, crate::os::fault::watchdog_signal()) } != 0 {
            e.pending.fetch_sub(1, SeqCst);
            ON_THE_WAY.fetch_sub(1, SeqCst);
        }
    }

    /// Kicks sent and not yet taken, on any thread (two that macOS made one delivery stay counted).
    static ON_THE_WAY: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    fn taken() {
        use std::sync::atomic::Ordering::SeqCst;
        let _ = ON_THE_WAY.try_update(SeqCst, SeqCst, |n| n.checked_sub(1));
    }

    /// In the watchdog signal's handler, for a delivery that is no kick of this thread's: is it a
    /// kick sent to a thread that ended before it came? Darwin hands a signal still pending on an
    /// ending thread to the process, and any thread may take it (the kick of a run's end races its
    /// threads' ends). It is taken while kicks sent are not all taken. Linux drops such a signal:
    /// never one there. Async-signal-safe.
    pub fn take_moved_kick() -> bool {
        use std::sync::atomic::Ordering::SeqCst;
        cfg!(target_vendor = "apple") && ON_THE_WAY.try_update(SeqCst, SeqCst, |n| n.checked_sub(1)).is_ok()
    }

    /// In the watchdog signal's handler: is this delivery a kick? (One is counted off.)
    /// Async-signal-safe.
    pub fn take_kick() -> bool {
        use std::sync::atomic::Ordering::SeqCst;
        let me = current();
        let kick = kicks::entries().any(|e| e.thread.load(SeqCst) == me && e.pending.try_update(SeqCst, SeqCst, |n| n.checked_sub(1)).is_ok());
        if kick {
            taken();
        }
        kick
    }

    /// The calling thread ends: the watchdog's signal is blocked on it from here (a kick sent now
    /// is never delivered) and its kick entries go back.
    pub fn kicks_done() {
        use std::sync::atomic::Ordering::SeqCst;
        crate::os::progsig::block_here(crate::os::fault::watchdog_signal());
        let me = current();
        for e in kicks::entries().filter(|e| e.thread.load(SeqCst) == me) {
            ENDED_UNTAKEN.fetch_add(e.pending.swap(0, SeqCst), SeqCst);
            e.thread.store(0, SeqCst);
        }
    }

    /// Kicks still counted on their threads when those ended (`kicks_done`): sent, never taken.
    static ENDED_UNTAKEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    /// What the kick count knows, for a delivery of the watchdog's signal that is no kick
    /// (async-signal-safe): kicks counted on threads now, entries given back with kicks still
    /// counted, kicks still counted on threads that ended, and kicks sent and not yet taken.
    pub fn kick_counts() -> (u64, u64, u64, u64) {
        use std::sync::atomic::Ordering::SeqCst;
        let (mut pending, mut freed) = (0, 0);
        for e in kicks::entries() {
            let n = e.pending.load(SeqCst);
            pending += n;
            if e.thread.load(SeqCst) == 0 && n != 0 {
                freed += 1;
            }
        }
        (pending, freed, ENDED_UNTAKEN.load(SeqCst), ON_THE_WAY.load(SeqCst))
    }

    /// A run's end: ends the system call thread `t` is waiting in (EINTR: no handler restarts one).
    /// The thread itself does the rest.
    pub fn end_kick(t: u64, _waiting: usize) {
        kick(t);
    }

    /// (`end_kick`'s second argument: only Windows needs it)
    pub fn waiting_cell() -> usize {
        0
    }

    pub fn fork() -> i32 {
        unsafe { libc_fork() }
    }

    pub fn exit_now(code: i32) -> ! {
        unsafe { _exit(code) }
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
mod imp {
    pub use super::unix::{current, disown_current, end_kick, waiting_cell, exit_now, fork, kick, kick_counts, kicks_done, name, note_current, own_name, set_own_name, take_kick, take_moved_kick};

    pub fn realtime() -> bool {
        extern "C" {
            fn sched_getscheduler(pid: i32) -> i32;
        }
        // SCHED_FIFO 1, SCHED_RR 2 (pid 0: the calling thread)
        matches!(unsafe { sched_getscheduler(0) }, 1 | 2)
    }
}

#[cfg(target_vendor = "apple")]
mod imp {
    pub use super::unix::{current, disown_current, end_kick, waiting_cell, exit_now, fork, kick, kick_counts, kicks_done, name, note_current, own_name, set_own_name, take_kick, take_moved_kick};
    use super::unix::pthread_self;

    /// A thread with a time-constraint policy (CoreAudio's IO threads, audio workgroups).
    pub fn realtime() -> bool {
        extern "C" {
            fn pthread_mach_thread_np(t: usize) -> u32;
            fn thread_policy_get(thread: u32, flavor: u32, info: *mut u32, count: *mut u32, get_default: *mut u32) -> i32;
        }
        const THREAD_TIME_CONSTRAINT_POLICY: u32 = 2;
        let mut info = [0u32; 4];
        let mut count = 4u32;
        let mut get_default = 0u32;
        let r = unsafe { thread_policy_get(pthread_mach_thread_np(pthread_self()), THREAD_TIME_CONSTRAINT_POLICY, info.as_mut_ptr(), &mut count, &mut get_default) };
        r == 0 && get_default == 0
    }
}

#[cfg(windows)]
mod imp {
    use crate::os::win32::*;

    pub fn current() -> u64 {
        unsafe { GetCurrentThreadId() as u64 }
    }

    /// (a thread's handle is one of what its run held: the run's end closes it)
    pub fn disown_current() {}

    /// (thread ids name ended threads safely: nothing to record)
    #[inline]
    pub fn note_current() {}

    /// A thread's description (SetThreadDescription; std names its threads with it).
    pub fn name(t: u64) -> String {
        unsafe {
            let h = OpenThread(THREAD_QUERY_LIMITED_INFORMATION, 0, t as u32);
            if h == 0 {
                return String::new();
            }
            let mut p: *mut u16 = std::ptr::null_mut();
            let mut s = String::new();
            if GetThreadDescription(h, &mut p) >= 0 && !p.is_null() {
                let mut n = 0;
                while *p.add(n) != 0 {
                    n += 1;
                }
                s = String::from_utf16_lossy(std::slice::from_raw_parts(p, n));
                LocalFree(p as *mut u8);
            }
            CloseHandle(h);
            s
        }
    }

    /// Names the calling thread (its description, which `name` reads).
    pub fn set_own_name(name: &str) {
        let w: Vec<u16> = name.encode_utf16().chain([0]).collect();
        unsafe { SetThreadDescription(GetCurrentThread(), w.as_ptr()) };
    }

    /// The watchdog / RELAX_COMPILE_WATCH interrupt: the thread is suspended and its context read
    /// from this (the watching) thread; the fault layer decides (os::fault::interrupt).
    pub fn kick(t: u64) {
        crate::os::fault::interrupt(t);
    }

    /// A run's end: ends the wait thread `t` is in (os::fault::end_interrupt; `waiting`: its
    /// `waiting_cell`).
    pub fn end_kick(t: u64, waiting: usize) {
        crate::os::fault::end_interrupt(t, waiting)
    }

    /// Where the calling thread says what it waits on, for `end_kick`.
    pub fn waiting_cell() -> usize {
        crate::domain_threads::waits::cell()
    }

    /// A time-critical thread (WASAPI render threads run at THREAD_PRIORITY_TIME_CRITICAL or
    /// in an MMCSS task, which raises the thread into the real-time range).
    pub fn realtime() -> bool {
        const THREAD_PRIORITY_TIME_CRITICAL: i32 = 15;
        unsafe { GetThreadPriority(GetCurrentThread()) >= THREAD_PRIORITY_TIME_CRITICAL }
    }

    pub fn exit_now(code: i32) -> ! {
        unsafe {
            TerminateProcess(GetCurrentProcess(), code as u32);
        }
        std::process::abort()
    }
}
