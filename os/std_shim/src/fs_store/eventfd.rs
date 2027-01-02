//! `eventfd`: a counter behind a descriptor, for one thread to wake another.
//!
//! The count is one atomic. A blocked `read` or `write` sleeps on `seq`, which every change
//! bumps; an `epoll` that watches the descriptor is told by the change itself, and a `poll` by
//! `local_pair`'s generation. Reading and writing allocate nothing.

use super::epoll::{WatchList, EINTR};
use super::*;

const EFD_SEMAPHORE: c_int = 1;
const EFD_CLOEXEC: c_int = 0o2000000;
/// The count a write never goes past; `u64::MAX` itself cannot be written.
const COUNT_MAX: u64 = u64::MAX - 1;

pub(super) struct EventFd {
    count: AtomicU64,
    /// Bumped after every change of `count`: the futex blocked calls sleep on.
    seq: AtomicU32,
    /// Calls asleep on `seq`, or about to be.
    sleepers: AtomicU32,
    semaphore: bool,
    pub(super) watchers: Lock<WatchList>,
}

impl EventFd {
    /// `POLLIN` with a count to read, `POLLOUT` while at least 1 can be added.
    pub(super) fn events(&self) -> i16 {
        let count = self.count.load(Ordering::SeqCst);
        (if count > 0 { POLLIN } else { 0 }) | (if count < COUNT_MAX { POLLOUT } else { 0 })
    }

    /// Moves the count on by `step`, waiting for it to allow that unless `nonblock`. Returns the
    /// count before. A signal handler ends the wait with `EINTR`.
    fn change(&self, nonblock: bool, news: i16, step: impl Fn(u64) -> Option<u64>) -> Result<u64, i32> {
        // From before the first look at the count: a handler that runs after it ends the wait too.
        let signals = (!nonblock).then(|| crate::pthread::SignalWatch::new(&self.seq));
        loop {
            let seen = self.seq.load(Ordering::SeqCst);
            if let Ok(before) = self.count.try_update(Ordering::SeqCst, Ordering::SeqCst, &step) {
                self.changed(news);
                return Ok(before);
            }
            let Some(signals) = &signals else { return Err(EAGAIN) };
            if signals.interrupted() { return Err(EINTR); }
            self.sleepers.fetch_add(1, Ordering::SeqCst);
            let woke = crate::pthread::futex_wait(self.seq.as_ptr(), seen, -1);
            self.sleepers.fetch_sub(1, Ordering::SeqCst);
            // `EINTR` alone may be a signal the mask holds back: the next round tells.
            if !matches!(-woke, 0 | EAGAIN | EINTR) { return Err(-woke); }
        }
    }

    /// Every write is news to an edge-triggered watcher, also one on top of an unread count.
    fn changed(&self, news: i16) {
        self.seq.fetch_add(1, Ordering::SeqCst);
        if self.sleepers.load(Ordering::SeqCst) != 0 {
            crate::pthread::futex_wake(self.seq.as_ptr(), u32::MAX);
        }
        self.watchers.lock().notify(news);
        local_pair::changed_for_polls();
    }

    /// `EFAULT` when the eight bytes at `out` are not there; the count is taken by then, as on Linux.
    ///
    /// # Safety
    /// What is mapped of the `len` bytes at `out` must be the caller's to write.
    pub(super) unsafe fn read(&self, out: *mut u8, len: usize, nonblock: bool) -> isize {
        if len < 8 { return fail_long(EINVAL); }
        let left = |count: u64| if self.semaphore { count.checked_sub(1) } else { (count != 0).then_some(0) };
        match self.change(nonblock, POLLOUT, left) {
            Ok(count) => {
                let value = if self.semaphore { 1 } else { count };
                // SAFETY: a fault ends the copy.
                if unsafe { crate::pthread::copy_guarded(out, (&raw const value).cast(), 8) } { 8 } else { fail_long(EFAULT) }
            }
            Err(errno) => fail_long(errno),
        }
    }

    /// `EFAULT` when the eight bytes at `data` are not there. Adding nothing is no news to anybody.
    ///
    /// # Safety
    /// What is mapped of the `len` bytes at `data` must be readable.
    pub(super) unsafe fn write(&self, data: *const u8, len: usize, nonblock: bool) -> isize {
        if len < 8 { return fail_long(EINVAL); }
        let mut add = 0u64;
        // SAFETY: a fault ends the copy.
        if !unsafe { crate::pthread::copy_guarded((&raw mut add).cast(), data, 8) } { return fail_long(EFAULT); }
        if add == 0 { return 8; }
        if add == u64::MAX { return fail_long(EINVAL); }
        let sum = |count: u64| count.checked_add(add).filter(|&sum| sum <= COUNT_MAX);
        self.change(nonblock, POLLIN, sum).map_or_else(fail_long, |_| 8)
    }
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn eventfd(initial: u32, flags: c_int) -> c_int {
    // EFD_CLOEXEC means nothing without other processes.
    if flags & !(EFD_SEMAPHORE | EFD_CLOEXEC | O_NONBLOCK) != 0 { return fail(EINVAL); }
    let event = Arc::new(EventFd {
        count: AtomicU64::new(u64::from(initial)), seq: AtomicU32::new(0), sleepers: AtomicU32::new(0),
        semaphore: flags & EFD_SEMAPHORE != 0, watchers: Lock::new(WatchList::new()),
    });
    let opened = open_file(Node::EventFd(event), O_RDWR | flags & O_NONBLOCK, b"anon_inode:[eventfd]");
    FS.lock().install(opened, 0)
}

/// # Safety
/// The eight bytes at `value` must be the caller's to write, where they are mapped.
#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn eventfd_read(fd: c_int, value: *mut u64) -> c_int {
    // SAFETY: the caller supplies the eight bytes.
    if unsafe { read(fd, value.cast(), 8) } == 8 { 0 } else { -1 }
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn eventfd_write(fd: c_int, value: u64) -> c_int {
    // SAFETY: `value` lives through the call.
    if unsafe { write(fd, (&raw const value).cast(), 8) } == 8 { 0 } else { -1 }
}

#[cfg(all(test, feature = "self-tests"))]
mod tests {
    use super::*;
    use crate::fs_store::test_env::{FUTEX_ERRNO, TEST_SERIAL};
    use crate::pthread::{inject_kicks_on_hold, signal_hook};
    use core::cell::Cell;

    #[test]
    fn a_handler_right_after_the_first_look_ends_the_call() {
        let _serial = TEST_SERIAL.lock().unwrap();
        let _hook = signal_hook(|| (), 0);
        let fd = eventfd(0, 0);
        let opened = file(fd).unwrap();
        let Node::EventFd(event) = &opened.node else { unreachable!() };
        let looked = Cell::new(false);
        // A call that would sleep fails with this instead.
        FUTEX_ERRNO.set(EINVAL);
        let result = event.change(false, POLLOUT, |count| {
            if !looked.replace(true) {
                inject_kicks_on_hold(1);
                drop(event.watchers.lock());
            }
            (count != 0).then_some(0)
        });
        FUTEX_ERRNO.set(0);
        assert_eq!(result, Err(EINTR));
        drop(opened);
        assert_eq!(close(fd), 0);
    }
}
