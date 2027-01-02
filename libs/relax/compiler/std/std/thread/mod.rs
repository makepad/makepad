//! std::thread over pthreads. A spawned thread runs its closure inside the runtime's
//! `catch_panic`, so a panic ends only that thread and `join()` returns Err, as in real std.

use alloc::boxed::Box;
use alloc::ffi::CString;
use alloc::string::String;
use alloc::sync::Arc;
use core::any::Any;
use core::cell::UnsafeCell;
use core::fmt;
use core::marker::PhantomData;
use core::num::NonZeroUsize;
use core::panic::Location;
use core::sync::atomic::Ordering::{Relaxed, SeqCst};
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize};
use core::time::Duration;

use crate::io;
use crate::sync::raw::Parker;
use crate::sys;

mod local;

pub use self::local::{AccessError, KeyCache, LazyKey, LocalKey};
#[cfg(target_family = "wasm")]
pub use self::local::EagerStorage;

pub type Result<T> = core::result::Result<T, Box<dyn Any + Send + 'static>>;

const DEFAULT_MIN_STACK_SIZE: usize = 2 * 1024 * 1024;

/// The stack of a thread spawned without `Builder::stack_size`: `RUST_MIN_STACK` (bytes) when it is set and
/// parses, else 2 MiB; read once (library/std/src/thread/lifecycle.rs: 0 is the not-yet-read sentinel).
fn min_stack() -> usize {
    static MIN: AtomicUsize = AtomicUsize::new(0);
    match MIN.load(Relaxed) {
        0 => {}
        n => return n - 1,
    }
    let amt = crate::env::var_os("RUST_MIN_STACK")
        .and_then(|s| s.to_str().and_then(|s| s.parse().ok()))
        .unwrap_or(DEFAULT_MIN_STACK_SIZE);
    MIN.store(amt + 1, Relaxed);
    amt
}

// ---- ThreadId / Thread

#[derive(Eq, PartialEq, Clone, Copy, Hash, Debug, Ord, PartialOrd)]
pub struct ThreadId(core::num::NonZeroU64);

static THREAD_ID_COUNTER: AtomicU64 = AtomicU64::new(0);

impl ThreadId {
    fn new() -> ThreadId {
        let id = THREAD_ID_COUNTER.fetch_add(1, Relaxed) + 1;
        match core::num::NonZeroU64::new(id) {
            Some(n) => ThreadId(n),
            None => panic!("failed to generate unique thread ID: bitspace exhausted"),
        }
    }
    pub fn as_u64(&self) -> core::num::NonZeroU64 {
        self.0
    }
}

struct Inner {
    name: Option<CString>,
    id: ThreadId,
    parker: Parker,
    /// where `spawn` was called (none for the main thread and threads std did not start): an
    /// unnamed thread's panic says it (`unnamed_note`)
    spawned_at: Option<&'static Location<'static>>,
    /// (Linux) the OS name an unnamed thread starts with, its spawner's: the note names the
    /// thread's OS name only when it set another
    #[cfg(any(target_os = "linux", target_os = "android"))]
    inherited: [u8; 16],
}

#[derive(Clone)]
pub struct Thread {
    inner: Arc<Inner>,
}

impl Thread {
    fn new(name: Option<CString>) -> Thread {
        Thread::spawned(name, None)
    }
    /// (called on the spawning thread)
    fn spawned(name: Option<CString>, spawned_at: Option<&'static Location<'static>>) -> Thread {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let mut inherited = [0u8; 16];
        // (a Linux thread starts with the name of the thread that created it: this one)
        #[cfg(any(target_os = "linux", target_os = "android"))]
        if name.is_none() && spawned_at.is_some() {
            let mut b = [0u8; 64];
            let n = sys::os::thread_os_name(&mut b).min(inherited.len());
            inherited[..n].copy_from_slice(&b[..n]);
        }
        Thread {
            inner: Arc::new(Inner {
                name,
                id: ThreadId::new(),
                parker: Parker::new(),
                spawned_at,
                #[cfg(any(target_os = "linux", target_os = "android"))]
                inherited,
            }),
        }
    }
    pub fn id(&self) -> ThreadId {
        self.inner.id
    }
    pub fn name(&self) -> Option<&str> {
        match &self.inner.name {
            Some(n) => n.to_str().ok(),
            None => None,
        }
    }
    pub fn unpark(&self) {
        self.inner.parker.unpark();
    }
}

/// For a panic on the calling thread `t` (its handle) when std has no name for it: a note line
/// with what else names it, the name it set at the OS and where it was spawned (None: nothing
/// does). The panic's own lines stay rustc's; the note follows them.
pub(crate) fn unnamed_note(t: &Thread) -> Option<String> {
    if t.inner.name.is_some() {
        return None;
    }
    let mut b = [0u8; 64];
    let n = sys::os::thread_os_name(&mut b);
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let n = {
        let had = &t.inner.inherited;
        if b[..n] == had[..had.iter().position(|&c| c == 0).unwrap_or(had.len())] { 0 } else { n }
    };
    let os = if n == 0 { None } else { Some(String::from_utf8_lossy(&b[..n])) };
    match (os, t.inner.spawned_at) {
        (None, None) => None,
        (Some(os), None) => Some(alloc::format!("note: thread '<unnamed>' is named '{}' by the OS\n", os)),
        (None, Some(at)) => Some(alloc::format!("note: thread '<unnamed>' was spawned at {}\n", at)),
        (Some(os), Some(at)) => Some(alloc::format!("note: thread '<unnamed>' is named '{}' by the OS and was spawned at {}\n", os, at)),
    }
}

impl fmt::Debug for Thread {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("Thread").field("id", &self.id()).field("name", &self.name()).finish_non_exhaustive()
    }
}

/// The current thread's Thread handle (set by thread_start, created lazily otherwise).
thread_local! {
    static CURRENT: UnsafeCell<Option<Thread>> = const { UnsafeCell::new(None) };
}

fn set_current(thread: Thread) {
    CURRENT.with(|c| unsafe { *c.get() = Some(thread) });
}

/// A pooled test worker starts its next test (std::relax::test): the thread is that test's, as
/// libtest's thread per test is -- named after it, with a new `ThreadId` and a new parker (an
/// unpark the last test left never reaches this one). Its thread-locals were reset before.
pub(crate) fn __relax_test_set_current(name: &str) {
    let cname = CString::new(name.as_bytes()).ok();
    if let Some(c) = &cname {
        sys::os::set_thread_name(c.as_ptr());
        #[cfg(not(any(relax_web, relax_standalone)))]
        {
            extern "C" { fn __relax_domain_name(name: *const u8); }
            unsafe { __relax_domain_name(c.as_ptr() as *const u8); }
        }
    }
    set_current(Thread::new(cname));
}

fn is_main_thread() -> bool {
    sys::os::is_main_thread()
}

pub fn current() -> Thread {
    let r = CURRENT.try_with(|c| unsafe {
        let slot = &mut *c.get();
        match slot {
            Some(t) => t.clone(),
            None => {
                let name = if is_main_thread() { CString::new("main").ok() } else { None };
                let t = Thread::new(name);
                *slot = Some(t.clone());
                t
            }
        }
    });
    match r {
        Ok(t) => t,
        Err(_) => panic!("use of std::thread::current() is not possible after the thread's local data has been destroyed"),
    }
}

// ---- free functions

pub fn sleep(dur: Duration) {
    crate::sync::raw::sleep(dur)
}

pub fn sleep_ms(ms: u32) {
    sleep(Duration::from_millis(ms as u64))
}

pub fn yield_now() {
    sys::thread_yield()
}

pub fn park() {
    current().inner.parker.park();
}

pub fn park_timeout(dur: Duration) {
    current().inner.parker.park_timeout(dur);
}

pub fn park_timeout_ms(ms: u32) {
    park_timeout(Duration::from_millis(ms as u64))
}

pub fn panicking() -> bool {
    sys::rt::panicking()
}

pub fn available_parallelism() -> io::Result<NonZeroUsize> {
    match NonZeroUsize::new(sys::available_parallelism()) {
        Some(n) => Ok(n),
        None => Err(io::const_error!(io::ErrorKind::NotFound, "the number of hardware threads is not known for the target platform")),
    }
}

// ---- spawning

#[derive(Debug)]
pub struct Builder {
    name: Option<String>,
    stack_size: Option<usize>,
}

impl Builder {
    pub fn new() -> Builder {
        Builder { name: None, stack_size: None }
    }
    pub fn name(mut self, name: String) -> Builder {
        self.name = Some(name);
        self
    }
    pub fn stack_size(mut self, size: usize) -> Builder {
        self.stack_size = Some(size);
        self
    }
    // (#[track_caller] only to know where a thread was spawned, as real std under Miri: the
    // panics these make stay inside std, in fns of their own)
    #[track_caller]
    pub fn spawn<F, T>(self, f: F) -> io::Result<JoinHandle<T>>
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        unsafe { self.spawn_unchecked(f) }
    }

    /// rustc 1.82.0 (thread_spawn_unchecked): spawns a thread whose closure and result may borrow local data.
    ///
    /// # Safety
    /// All borrows in the closure and its result must remain valid for their uses, including their drops.
    /// Joining the thread before the borrowed data goes out of scope satisfies this requirement.
    #[track_caller]
    pub unsafe fn spawn_unchecked<F, T>(self, f: F) -> io::Result<JoinHandle<T>>
    where
        F: FnOnce() -> T + Send,
        T: Send,
    {
        unsafe { Ok(JoinHandle(self.spawn_unchecked_(f, None, Location::caller())?)) }
    }

    #[track_caller]
    pub fn spawn_scoped<'scope, 'env, F, T>(self, scope: &'scope Scope<'scope, 'env>, f: F) -> io::Result<ScopedJoinHandle<'scope, T>>
    where
        F: FnOnce() -> T + Send + 'scope,
        T: Send + 'scope,
    {
        unsafe { Ok(ScopedJoinHandle(self.spawn_unchecked_(f, Some(scope.data.clone()), Location::caller())?)) }
    }

    /// # Safety: the caller must keep the data borrowed by `f` and `T` alive through their uses.
    unsafe fn spawn_unchecked_<'a, F, T>(self, f: F, scope_data: Option<Arc<ScopeData>>, at: &'static Location<'static>) -> io::Result<JoinInner<'a, T>>
    where
        F: FnOnce() -> T + Send,
        T: Send,
    {
        let stack_size = match self.stack_size {
            Some(s) => s,
            None => min_stack(),
        };
        let cname = match self.name {
            Some(name) => match CString::new(name) {
                Ok(c) => Some(c),
                Err(_) => panic!("thread name may not contain interior null bytes"),
            },
            None => None,
        };
        let my_thread = Thread::spawned(cname, Some(at));
        let my_packet: Arc<Packet<'a, T>> = Arc::new(Packet { scope: scope_data, result: UnsafeCell::new(None), _marker: PhantomData });
        if let Some(scope) = &my_packet.scope {
            scope.increment_num_running_threads();
        }
        // The packet's erased scope lifetime is covered by the caller's safety contract.
        let their_packet: Arc<Packet<'static, T>> = core::mem::transmute(my_packet.clone());
        #[cfg(not(any(relax_web, relax_standalone)))]
        let test = unsafe { __relax_test_inherit() };
        let start = Box::new(ThreadStart {
            #[cfg(not(any(relax_web, relax_standalone)))]
            test,
            thread: my_thread.clone(), main: Some(f), packet: their_packet,
        });
        // a refused thread drops its start (and its packet reference) in spawn_native; the last
        // reference, `my_packet` here, then tells the scope this thread is not running (Packet's
        // Drop, as in std: no decrement of its own, which counted the thread out twice and left
        // the scope waiting forever)
        let native = spawn_native(stack_size, start)?;
        Ok(JoinInner { native, thread: my_thread, packet: my_packet })
    }
}

impl Default for Builder {
    fn default() -> Builder {
        Builder::new()
    }
}

#[cfg(not(any(relax_web, relax_standalone)))]
extern "C" {
    fn __relax_test_inherit() -> usize;
    fn __relax_test_adopt(token: usize);
    fn __relax_test_cancel(token: usize);
}

/// What a new thread starts with, in one allocation (with its handle and its packet, as many as
/// std's spawn makes): the program's closure and the thread's reference to the packet. The packet
/// reference is the start's, never the closure's: a panic resets the stack without dropping the
/// closure's captures (R11), and a leaked packet reference would keep a scope waiting for this
/// thread forever. Declaration order is drop order: the packet goes last.
struct ThreadStart<F, T> {
    #[cfg(not(any(relax_web, relax_standalone)))]
    test: usize,
    thread: Thread,
    main: Option<F>,
    packet: Arc<Packet<'static, T>>,
}

impl<F, T> Drop for ThreadStart<F, T> {
    fn drop(&mut self) {
        #[cfg(not(any(relax_web, relax_standalone)))]
        unsafe { __relax_test_cancel(self.test); }
    }
}

/// Relax's code needs more stack per call than rustc's: a frame holds what LLVM keeps in
/// registers or shares between slots (a type parser 1000 generics deep, rustc 1 MiB, Relax over
/// 2 MiB). A thread gets this multiple of the stack the program asked for (or of the 2 MiB
/// default), so recursion that fits natively fits here too; the stack is reserved address space,
/// pages are committed as they are touched.
const STACK_SCALE: usize = 4;

fn spawn_native<F: FnOnce() -> T + Send, T: Send>(stack_size: usize, start: Box<ThreadStart<F, T>>) -> io::Result<sys::NativeThread> {
    let arg = Box::into_raw(start) as *mut u8;
    match sys::spawn_thread(stack_size.saturating_mul(STACK_SCALE), thread_start::<F, T>, arg) {
        Ok(native) => Ok(native),
        Err(r) => {
            drop(unsafe { Box::from_raw(arg as *mut ThreadStart<F, T>) });
            #[cfg(target_family = "wasm")]
            let _ = r;
            #[cfg(target_family = "wasm")]
            return Err(io::Error::UNSUPPORTED_PLATFORM);
            #[cfg(not(target_family = "wasm"))]
            Err(io::Error::from_raw_os_error(r))
        }
    }
}

fn thread_start<F: FnOnce() -> T, T>(arg: *mut u8) {
    // SAFETY: spawn_native handed this thread its unique start allocation.
    let mut start = unsafe { Box::from_raw(arg as *mut ThreadStart<F, T>) };
    #[cfg(not(any(relax_web, relax_standalone)))]
    unsafe { __relax_test_adopt(crate::mem::replace(&mut start.test, 0)); }
    if let Some(name) = &start.thread.inner.name {
        sys::os::set_thread_name(name.as_ptr());
        #[cfg(not(any(relax_web, relax_standalone)))]
        {
            extern "C" { fn __relax_domain_name(name: *const u8); }
            unsafe { __relax_domain_name(name.as_ptr() as *const u8); }
        }
    }
    let result = crate::panic::catch_boundary(crate::panic::AssertUnwindSafe(|| {
        set_current(start.thread.clone());
        let main = start.main.take().unwrap();
        main()
    }));
    // SAFETY: only this thread writes, and the joiner must acquire sole ownership
    // of the packet after we release it. Publish both outcomes outside the recovery point.
    unsafe { *start.packet.result.get() = Some(result) };
    drop(start);
}

struct Packet<'scope, T> {
    scope: Option<Arc<ScopeData>>,
    result: UnsafeCell<Option<Result<T>>>,
    _marker: PhantomData<Option<&'scope ScopeData>>,
}

unsafe impl<'scope, T: Send> Sync for Packet<'scope, T> {}
unsafe impl<'scope, T: Send> Send for Packet<'scope, T> {}

impl<'scope, T> Drop for Packet<'scope, T> {
    fn drop(&mut self) {
        let unhandled_panic = match self.result.get_mut() {
            Some(Err(_)) => true,
            _ => false,
        };
        // drop the result before telling the scope we are done
        *self.result.get_mut() = None;
        if let Some(scope) = &self.scope {
            scope.decrement_num_running_threads(unhandled_panic);
        }
    }
}

struct JoinInner<'scope, T> {
    native: sys::NativeThread,
    thread: Thread,
    packet: Arc<Packet<'scope, T>>,
}

impl<'scope, T> JoinInner<'scope, T> {
    fn join(mut self) -> Result<T> {
        // A self-join can fail immediately or block forever. Dropping the native
        // handle detaches it and leaves the worker responsible for its packet.
        let me = CURRENT.try_with(|c| {
            // SAFETY: the calling thread alone accesses its CURRENT slot.
            unsafe { &*c.get() }.as_ref().is_some_and(|t| t.id() == self.thread.id())
        });
        if me == Ok(true) {
            return Err(Box::new("thread cannot join itself"));
        }
        sys::join_thread(self.native);
        // The native wait can return without a completed worker. Acquire its
        // final release before touching the result, including on an error path.
        let Some(packet) = Arc::get_mut(&mut self.packet) else {
            return Err(Box::new("thread did not finish before join returned"));
        };
        match packet.result.get_mut().take() {
            Some(r) => r,
            None => Err(Box::new("thread exited without a result")),
        }
    }
    fn is_finished(&self) -> bool {
        Arc::strong_count(&self.packet) == 1
    }
}

pub struct JoinHandle<T>(JoinInner<'static, T>);

unsafe impl<T> Send for JoinHandle<T> {}
unsafe impl<T> Sync for JoinHandle<T> {}

impl<T> JoinHandle<T> {
    pub fn thread(&self) -> &Thread {
        &self.0.thread
    }
    pub fn join(self) -> Result<T> {
        self.0.join()
    }
    pub fn is_finished(&self) -> bool {
        self.0.is_finished()
    }
    #[cfg(any(unix, windows))]
    pub(crate) fn as_raw(&self) -> usize {
        self.0.native.raw()
    }
    #[cfg(any(unix, windows))]
    pub(crate) fn into_raw(self) -> usize {
        self.0.native.into_raw()
    }
}

impl<T> fmt::Debug for JoinHandle<T> {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("JoinHandle").finish_non_exhaustive()
    }
}

#[track_caller]
pub fn spawn<F, T>(f: F) -> JoinHandle<T>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    match Builder::new().spawn(f) {
        Ok(h) => h,
        Err(e) => spawn_failed(e),
    }
}

/// (the panic of a spawn that failed: at std's line, not the caller's)
#[inline(never)]
fn spawn_failed(e: io::Error) -> ! {
    panic!("failed to spawn thread: {:?}", e)
}

// ---- scoped threads

struct ScopeData {
    num_running_threads: AtomicUsize,
    a_thread_panicked: AtomicBool,
    main_thread: Thread,
}

impl ScopeData {
    fn increment_num_running_threads(&self) {
        if self.num_running_threads.fetch_add(1, Relaxed) > usize::MAX / 2 {
            self.decrement_num_running_threads(false);
            panic!("too many running threads in thread scope");
        }
    }
    fn decrement_num_running_threads(&self, panic: bool) {
        if panic {
            self.a_thread_panicked.store(true, Relaxed);
        }
        if self.num_running_threads.fetch_sub(1, SeqCst) == 1 {
            self.main_thread.unpark();
        }
    }
}

pub struct Scope<'scope, 'env: 'scope> {
    data: Arc<ScopeData>,
    scope: PhantomData<&'scope mut &'scope ()>,
    env: PhantomData<&'env mut &'env ()>,
}

pub struct ScopedJoinHandle<'scope, T>(JoinInner<'scope, T>);

pub fn scope<'env, F, T>(f: F) -> T
where
    F: for<'scope> FnOnce(&'scope Scope<'scope, 'env>) -> T,
{
    let scope = Scope {
        data: Arc::new(ScopeData { num_running_threads: AtomicUsize::new(0), a_thread_panicked: AtomicBool::new(false), main_thread: current() }),
        scope: PhantomData,
        env: PhantomData,
    };
    // std's scope: a panic of `f` (a spawn the OS refused, say) waits for the threads it started
    // too, which borrow from the frames the panic leaves; it goes on once they are done
    let result = crate::panic::catch_unwind(crate::panic::AssertUnwindSafe(|| f(&scope)));
    while scope.data.num_running_threads.load(SeqCst) != 0 {
        park();
    }
    match result {
        Err(e) => crate::panic::resume_unwind(e),
        Ok(_) if scope.data.a_thread_panicked.load(Relaxed) => panic!("a scoped thread panicked"),
        Ok(result) => result,
    }
}

impl<'scope, 'env> Scope<'scope, 'env> {
    #[track_caller]
    pub fn spawn<F, T>(&'scope self, f: F) -> ScopedJoinHandle<'scope, T>
    where
        F: FnOnce() -> T + Send + 'scope,
        T: Send + 'scope,
    {
        match Builder::new().spawn_scoped(self, f) {
            Ok(h) => h,
            Err(e) => spawn_failed(e),
        }
    }
}

impl<'scope, T> ScopedJoinHandle<'scope, T> {
    pub fn thread(&self) -> &Thread {
        &self.0.thread
    }
    pub fn join(self) -> Result<T> {
        self.0.join()
    }
    pub fn is_finished(&self) -> bool {
        self.0.is_finished()
    }
    #[cfg(any(unix, windows))]
    pub(crate) fn as_raw(&self) -> usize {
        self.0.native.raw()
    }
    #[cfg(any(unix, windows))]
    pub(crate) fn into_raw(self) -> usize {
        self.0.native.into_raw()
    }
}

impl<'scope, 'env> fmt::Debug for Scope<'scope, 'env> {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("Scope")
            .field("num_running_threads", &self.data.num_running_threads.load(Relaxed))
            .field("a_thread_panicked", &self.data.a_thread_panicked.load(Relaxed))
            .field("main_thread", &self.data.main_thread)
            .finish_non_exhaustive()
    }
}

impl<'scope, T> fmt::Debug for ScopedJoinHandle<'scope, T> {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("ScopedJoinHandle").finish_non_exhaustive()
    }
}
