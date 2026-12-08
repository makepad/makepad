//! What the image's domains talk through: a lock-free channel between two of them, and the
//! functions the image offers the programs it compiles.
//!
//! A program reaches these functions as ordinary `extern "C"` functions (`mkp_*`): the image
//! registers them with the C library layer, whose `dlsym` is where the compiler looks a
//! foreign function up. The `makepados_host_api` crate wraps them in safe functions, and that
//! crate is all a program, trusted or sandboxed, sees of the image.

use makepad_os_core::abi::{KernelPalTable, PixelFormat};
use makepad_os_std_shim as shim;
use std::cell::UnsafeCell;
use std::mem::MaybeUninit;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, AtomicUsize, Ordering};

/// An index on a cache line of its own: the producer's and the consumer's never share one.
#[repr(C, align(64))]
struct AlignedIndex(AtomicUsize);

/// A bounded queue from one producer thread to one consumer thread, without locks and without
/// copies beyond the value itself. `N` is a power of two, at least 2.
///
/// The producer writes `slot[tail & MASK]` and then publishes `tail + 1`; the consumer reads
/// `tail`, takes `slot[head & MASK]` and then publishes `head + 1`. Both indices only grow
/// (they wrap with the machine word, which a power-of-two `N` divides), so `tail - head` is
/// the number of values waiting.
///
/// Cost: no lock and no kernel call while there is something to take or room to put; a wake
/// only when the consumer sleeps.
pub struct IpcChannel<T, const N: usize> {
    head: AlignedIndex,
    tail: AlignedIndex,
    /// 1 while the consumer is about to sleep or sleeps on this word.
    waiters: AtomicU32,
    slots: [UnsafeCell<MaybeUninit<T>>; N],
}

// One thread puts and one takes; a value crosses from the one to the other.
unsafe impl<T: Send, const N: usize> Sync for IpcChannel<T, N> {}

impl<T, const N: usize> IpcChannel<T, N> {
    const MASK: usize = {
        assert!(N >= 2 && N.is_power_of_two(), "an IpcChannel holds a power of two of values, at least 2");
        N - 1
    };

    pub const fn new() -> Self {
        let _ = Self::MASK; // checks `N` where the channel is made
        Self { head: AlignedIndex(AtomicUsize::new(0)), tail: AlignedIndex(AtomicUsize::new(0)), waiters: AtomicU32::new(0), slots: [const { UnsafeCell::new(MaybeUninit::uninit()) }; N] }
    }

    /// Puts `value` in the queue, or hands it back when the queue is full. Producer only.
    pub fn try_push(&self, value: T) -> Result<(), T> {
        let tail = self.tail.0.load(Ordering::Relaxed);
        if tail.wrapping_sub(self.head.0.load(Ordering::Acquire)) == N {
            return Err(value);
        }
        unsafe { (*self.slots[tail & Self::MASK].get()).write(value) };
        self.tail.0.store(tail.wrapping_add(1), Ordering::Release);
        // A consumer that is going to sleep has said so before it looked at `tail` again. The
        // store above is only `Release`, and on x86 it may still sit in this core's store
        // buffer when the load below runs: without the fence both sides can read the other's
        // old value, and the consumer sleeps on a queue that is not empty.
        std::sync::atomic::fence(Ordering::SeqCst);
        if self.waiters.load(Ordering::SeqCst) != 0 {
            self.waiters.store(0, Ordering::SeqCst);
            if let Some(pal) = pal() {
                (pal.futex_wake)(self.waiters.as_ptr(), 1);
            }
        }
        Ok(())
    }

    /// The oldest value in the queue, if there is one. Consumer only.
    pub fn try_pop(&self) -> Option<T> {
        let head = self.head.0.load(Ordering::Relaxed);
        if head == self.tail.0.load(Ordering::Acquire) {
            return None;
        }
        let value = unsafe { (*self.slots[head & Self::MASK].get()).assume_init_read() };
        self.head.0.store(head.wrapping_add(1), Ordering::Release);
        Some(value)
    }

    /// `try_pop` that sleeps for a value: up to `timeout_ns`, without end when that is
    /// negative, not at all when it is 0. Consumer only.
    pub fn pop_wait(&self, pal: &KernelPalTable, timeout_ns: i64) -> Option<T> {
        let deadline = (timeout_ns > 0).then(|| (pal.monotonic_ns)().saturating_add(timeout_ns as u64));
        loop {
            if let Some(value) = self.try_pop() {
                return Some(value);
            }
            let left = match deadline {
                _ if timeout_ns == 0 => return None,
                None => -1,
                Some(deadline) => match deadline.checked_sub((pal.monotonic_ns)()) {
                    Some(left) if left > 0 => left as i64,
                    _ => return None,
                },
            };
            // Say so, then look once more: a value put in between finds the word set and
            // clears it, and the sleep below returns at once.
            self.waiters.store(1, Ordering::SeqCst);
            if let Some(value) = self.try_pop() {
                self.waiters.store(0, Ordering::SeqCst);
                return Some(value);
            }
            (pal.futex_wait)(self.waiters.as_ptr(), 1, left);
            self.waiters.store(0, Ordering::SeqCst);
        }
    }

    /// How many values wait. Exact for the two threads that use the channel while the other
    /// one rests; a moment's count for anybody else.
    pub fn len(&self) -> usize {
        self.tail.0.load(Ordering::Acquire).wrapping_sub(self.head.0.load(Ordering::Acquire))
    }
}

impl<T, const N: usize> Drop for IpcChannel<T, N> {
    fn drop(&mut self) {
        while self.try_pop().is_some() {}
    }
}

/// A bounded queue from any number of threads to one consumer: the window manager's input
/// queue, which the input device's pump and a remote desktop's server both feed.
///
/// A short lock guards the ring (a push or a pop is a few stores under it). Every push counts
/// up `seq` and wakes whoever sleeps on it; `try_push` can also count up and wake one more word
/// (the window manager's work counter), so one sleep covers several sources.
///
/// Cost: one uncontended lock and one wake per push, no allocation.
#[cfg_attr(not(target_arch = "x86_64"), allow(dead_code))]
pub struct MpscChannel<T: Copy, const N: usize> {
    ring: std::sync::Mutex<MpscRing<T, N>>,
    /// Counts pushes; `pop_wait` sleeps on it.
    seq: AtomicU32,
}

#[cfg_attr(not(target_arch = "x86_64"), allow(dead_code))]
struct MpscRing<T: Copy, const N: usize> {
    slots: [Option<T>; N],
    head: usize,
    len: usize,
}

#[cfg_attr(not(target_arch = "x86_64"), allow(dead_code))]
impl<T: Copy, const N: usize> MpscChannel<T, N> {
    pub const fn new() -> Self {
        assert!(N > 0, "an MpscChannel holds at least one value");
        Self { ring: std::sync::Mutex::new(MpscRing { slots: [None; N], head: 0, len: 0 }), seq: AtomicU32::new(0) }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, MpscRing<T, N>> {
        self.ring.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Puts `value` in the queue, or hands it back when the queue is full. Wakes the consumer,
    /// and counts up and wakes `also` too when given. Any thread.
    pub fn try_push(&self, value: T, also: Option<&AtomicU32>) -> Result<(), T> {
        {
            let mut ring = self.lock();
            if ring.len == N {
                return Err(value);
            }
            let at = (ring.head + ring.len) % N;
            ring.slots[at] = Some(value);
            ring.len += 1;
        }
        // After the value is in: a consumer that read the old count before its look finds the
        // count changed and does not sleep.
        self.seq.fetch_add(1, Ordering::SeqCst);
        if let Some(pal) = pal() {
            (pal.futex_wake)(self.seq.as_ptr(), u32::MAX);
        }
        if let Some(word) = also {
            word.fetch_add(1, Ordering::SeqCst);
            if let Some(pal) = pal() {
                (pal.futex_wake)(word.as_ptr(), u32::MAX);
            }
        }
        Ok(())
    }

    /// The oldest value in the queue, if there is one.
    pub fn try_pop(&self) -> Option<T> {
        let mut ring = self.lock();
        if ring.len == 0 {
            return None;
        }
        let head = ring.head;
        let value = ring.slots[head].take();
        ring.head = (head + 1) % N;
        ring.len -= 1;
        value
    }

    /// `try_pop` that sleeps for a value: up to `timeout_ns`, without end when that is
    /// negative, not at all when it is 0.
    pub fn pop_wait(&self, pal: &KernelPalTable, timeout_ns: i64) -> Option<T> {
        let deadline = (timeout_ns > 0).then(|| (pal.monotonic_ns)().saturating_add(timeout_ns as u64));
        loop {
            // The count before the look: a push after the look changes it, and the sleep below
            // returns at once.
            let seq = self.seq.load(Ordering::SeqCst);
            if let Some(value) = self.try_pop() {
                return Some(value);
            }
            let left = match deadline {
                _ if timeout_ns == 0 => return None,
                None => -1,
                Some(deadline) => match deadline.checked_sub((pal.monotonic_ns)()) {
                    Some(left) if left > 0 => left as i64,
                    _ => return None,
                },
            };
            (pal.futex_wait)(self.seq.as_ptr(), seq, left);
        }
    }

    /// How many values wait.
    pub fn len(&self) -> usize {
        self.lock().len
    }

    /// Empties the queue.
    pub fn clear(&self) {
        let mut ring = self.lock();
        ring.slots = [None; N];
        ring.head = 0;
        ring.len = 0;
    }
}

// ---------------------------------------------------------------------------------------------
// The image's services
// ---------------------------------------------------------------------------------------------

static PAL: AtomicPtr<KernelPalTable> = AtomicPtr::new(std::ptr::null_mut());

pub fn pal() -> Option<&'static KernelPalTable> {
    unsafe { PAL.load(Ordering::Acquire).as_ref() }
}

/// The ticks of the counter service, on their way to the program that shows them.
pub static COUNTER_TO_HELLO: IpcChannel<u64, 64> = IpcChannel::new();
/// Set to ask every domain's program to return from its loop.
pub static STOP_DOMAINS: AtomicBool = AtomicBool::new(false);
/// What `hello_live` reported last: the tick it took and the value it rendered for it.
pub static HELLO_LAST_TICK: AtomicU64 = AtomicU64::new(0);
pub static HELLO_LAST_VALUE: AtomicU64 = AtomicU64::new(0);
/// Counts the reports; whoever waits for one sleeps on this word.
pub static HELLO_REPORT_SEQ: AtomicU32 = AtomicU32::new(0);
/// Ticks the counter service could not put because the queue was full.
pub static TICKS_DROPPED: AtomicU64 = AtomicU64::new(0);
/// Ticks the counter service has put.
pub static TICKS_PUSHED: AtomicU64 = AtomicU64::new(0);

/// The functions a compiled program finds by name.
fn host_symbols() -> [(&'static str, usize); 6] {
    [
        ("mkp_ipc_push", mkp_ipc_push as *const () as usize),
        ("mkp_ipc_pop", mkp_ipc_pop as *const () as usize),
        ("mkp_fb_paint_strip", mkp_fb_paint_strip as *const () as usize),
        ("mkp_host_fs_read", mkp_host_fs_read as *const () as usize),
        ("mkp_domain_should_stop", mkp_domain_should_stop as *const () as usize),
        ("mkp_hello_report", mkp_hello_report as *const () as usize),
    ]
}

/// Makes the services reachable: the table for their kernel calls, and their names for the
/// compiler's foreign-function lookup. Before the first program is compiled.
pub fn init(table: &'static KernelPalTable) -> Result<(), String> {
    PAL.store(table as *const KernelPalTable as *mut KernelPalTable, Ordering::Release);
    for (name, addr) in host_symbols() {
        if !shim::register_host_symbol(name, addr) {
            return Err(format!("no place left to register the host function {name}"));
        }
    }
    Ok(())
}

/// A fresh run of the services: nothing queued, nobody asked to stop, nothing reported.
pub fn reset() {
    while COUNTER_TO_HELLO.try_pop().is_some() {}
    STOP_DOMAINS.store(false, Ordering::SeqCst);
    HELLO_LAST_TICK.store(0, Ordering::SeqCst);
    HELLO_LAST_VALUE.store(0, Ordering::SeqCst);
    TICKS_DROPPED.store(0, Ordering::SeqCst);
    TICKS_PUSHED.store(0, Ordering::SeqCst);
}

/// Asks every domain's program to return, and wakes the one that waits for a tick.
pub fn stop_domains() {
    STOP_DOMAINS.store(true, Ordering::SeqCst);
    if let Some(pal) = pal() {
        (pal.futex_wake)(COUNTER_TO_HELLO.waiters.as_ptr(), 1);
    }
}

/// Waits until `hello_live` has reported a value for which `done(tick, value)` holds, for up
/// to `timeout_ms`. Returns the report it stopped at.
pub fn wait_hello_report(timeout_ms: u64, done: impl Fn(u64, u64) -> bool) -> Result<(u64, u64), (u64, u64)> {
    let Some(pal) = pal() else { return Err((0, 0)) };
    let deadline = (pal.monotonic_ns)() + timeout_ms * 1_000_000;
    loop {
        let seq = HELLO_REPORT_SEQ.load(Ordering::SeqCst);
        let report = (HELLO_LAST_TICK.load(Ordering::SeqCst), HELLO_LAST_VALUE.load(Ordering::SeqCst));
        if done(report.0, report.1) {
            return Ok(report);
        }
        let now = (pal.monotonic_ns)();
        if now >= deadline {
            return Err(report);
        }
        (pal.futex_wait)(HELLO_REPORT_SEQ.as_ptr(), seq, (deadline - now) as i64);
    }
}

/// Puts a tick on its way. 0: queued; -1: the queue is full.
extern "C" fn mkp_ipc_push(value: u64) -> i32 {
    match COUNTER_TO_HELLO.try_push(value) {
        Ok(()) => {
            TICKS_PUSHED.fetch_add(1, Ordering::Relaxed);
            0
        }
        Err(_) => {
            TICKS_DROPPED.fetch_add(1, Ordering::Relaxed);
            -1
        }
    }
}

/// Takes the next tick, waiting up to `timeout_ms` for one. 1: `*out` is the tick; 0: none.
extern "C" fn mkp_ipc_pop(out: *mut u64, timeout_ms: u32) -> i32 {
    let Some(pal) = pal() else { return 0 };
    if out.is_null() || STOP_DOMAINS.load(Ordering::SeqCst) {
        return 0;
    }
    match COUNTER_TO_HELLO.pop_wait(pal, i64::from(timeout_ms) * 1_000_000) {
        Some(value) => {
            unsafe { out.write(value) };
            1
        }
        None => 0,
    }
}

/// Fills the rows `y .. y + h` of the screen with the colour `rgb` (`0x00RRGGBB`). 0: done;
/// -1: there is no screen, or the rows are not all on it.
extern "C" fn mkp_fb_paint_strip(y: u32, h: u32, rgb: u32) -> i32 {
    let Some(pal) = pal() else { return -1 };
    let fb = &pal.fb;
    let rows_fit = y.checked_add(h).is_some_and(|end| end <= fb.height);
    let stride = fb.stride_pixels as usize;
    let fits = (fb.height as usize).checked_mul(stride).and_then(|pixels| pixels.checked_mul(4)).is_some_and(|bytes| bytes as u64 <= fb.size);
    if fb.present != 1 || fb.bpp != 32 || pal.fb_va == 0 || !rows_fit || fb.width > fb.stride_pixels || !fits {
        return -1;
    }
    let (r, g, b) = ((rgb >> 16) & 0xff, (rgb >> 8) & 0xff, rgb & 0xff);
    let pixel = match PixelFormat::from_u32(fb.format) {
        PixelFormat::Rgbx8888 => r | g << 8 | b << 16,
        PixelFormat::Bgrx8888 => b | g << 8 | r << 16,
        PixelFormat::Unknown => return -1,
    };
    let base = pal.fb_va as *mut u32;
    for row in y as usize..(y + h) as usize {
        for column in 0..fb.width as usize {
            unsafe { base.add(row * stride + column).write_volatile(pixel) };
        }
    }
    0
}

/// Reads the file `path` as the calling thread may (a thread held to a folder reads nothing
/// outside it), copies its first `cap` bytes to `out` and returns its length, or a negative
/// error number (-13: the thread may not name that path).
extern "C" fn mkp_host_fs_read(path: *const u8, path_len: usize, out: *mut u8, cap: usize) -> i64 {
    const EINVAL: i64 = 22;
    const EIO: i64 = 5;
    if path.is_null() || path_len == 0 || path_len >= 4096 {
        return -EINVAL;
    }
    // The caller's bytes are copied before anything is done with them.
    let path = unsafe { std::slice::from_raw_parts(path, path_len) }.to_vec();
    let Ok(path) = String::from_utf8(path) else { return -EINVAL };
    let read = std::panic::catch_unwind(|| std::fs::read(&path));
    match read {
        Ok(Ok(bytes)) => {
            if !out.is_null() {
                let n = bytes.len().min(cap);
                unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), out, n) };
            }
            bytes.len() as i64
        }
        Ok(Err(e)) => -e.raw_os_error().map_or(EIO, i64::from),
        Err(_) => -EIO,
    }
}

extern "C" fn mkp_domain_should_stop() -> u32 {
    u32::from(STOP_DOMAINS.load(Ordering::SeqCst))
}

/// `hello_live` took `tick` and rendered `rendered` for it.
extern "C" fn mkp_hello_report(tick: u64, rendered: u64) {
    HELLO_LAST_TICK.store(tick, Ordering::SeqCst);
    HELLO_LAST_VALUE.store(rendered, Ordering::SeqCst);
    HELLO_REPORT_SEQ.fetch_add(1, Ordering::SeqCst);
    if let Some(pal) = pal() {
        (pal.futex_wake)(HELLO_REPORT_SEQ.as_ptr(), u32::MAX);
    }
}
