//! Socket pairs: `socketpair(AF_UNIX, SOCK_STREAM)`, two connected descriptors in this image.
//!
//! There is one address space, so a pair is two byte queues behind one lock. A write never
//! waits: it queues its bytes or fails with `EPIPE`. A read takes what is queued, waits for
//! more, or sees the end of the stream once the other end stopped writing.
//!
//! Code waits for a pair in `poll` (a cancel signal beside network sockets). Every change of
//! any pair bumps `GENERATION` and wakes its futex, where a set of only pairs sleeps, and the
//! network domain's poll sets, where a set that mixes them with network sockets sleeps. A `poll`
//! on an `eventfd` or an `epoll` sleeps there too; those bump it only while a `poll` is running.

use super::epoll::WatchList;
use super::*;
use alloc::collections::VecDeque;

const AF_UNIX: c_int = 1;
const SOCK_STREAM: c_int = 1;
const SOCK_NONBLOCK: c_int = 0o4000;
const MSG_PEEK: c_int = 0x02;
const MSG_NOSIGNAL: c_int = 0x4000;
const POLLHUP: i16 = 0x10;
const POLLRDHUP: i16 = 0x2000;
const EPIPE: i32 = 32;
const EPROTONOSUPPORT: i32 = 93;
const EAFNOSUPPORT: i32 = 97;

/// Bumped by every change to any pair, before its futex wakes.
static GENERATION: AtomicU32 = AtomicU32::new(0);
/// The `poll` calls that may sleep.
static POLLS: AtomicU32 = AtomicU32::new(0);

#[derive(Default)]
struct Pair {
    /// The bytes end `s` wrote that the other end has not read.
    queued: [VecDeque<u8>; 2],
    /// End `s` writes no more (`SHUT_WR`, or its last close).
    done_writing: [bool; 2],
    /// End `s` reads no more (`SHUT_RD`, or its last close).
    done_reading: [bool; 2],
}

impl Pair {
    /// `POLLIN` with bytes or the end of the stream to read, `POLLOUT` always (a write never
    /// waits), `POLLRDHUP` at the end of the stream, `POLLHUP` once `side` is shut both ways.
    fn events(&self, side: usize) -> i16 {
        let peer = 1 - side;
        let read_shut = self.done_writing[peer] || self.done_reading[side];
        let write_shut = self.done_reading[peer] || self.done_writing[side];
        let mut ready = POLLOUT;
        if read_shut { ready |= POLLIN | POLLRDHUP; }
        if !self.queued[peer].is_empty() { ready |= POLLIN; }
        if read_shut && write_shut { ready |= POLLHUP; }
        ready
    }
}

struct Shared {
    pair: Lock<Pair>,
    /// The epolls that watch each end.
    watchers: [Lock<WatchList>; 2],
}

impl Shared {
    /// Changes the pair and tells the watchers what each end is newly ready for.
    fn change(&self, change: impl FnOnce(&mut Pair)) {
        let news = {
            let mut pair = self.pair.lock();
            let before = [0, 1].map(|side| pair.events(side));
            change(&mut pair);
            [0, 1].map(|side| pair.events(side) & !before[side])
        };
        for (watchers, news) in self.watchers.iter().zip(news) {
            if news != 0 { watchers.lock().notify(news); }
        }
        changed();
    }
}

/// One end of a pair. Its last descriptor's close shuts it down both ways.
pub(super) struct LocalEnd {
    shared: Arc<Shared>,
    side: usize,
}

impl Drop for LocalEnd {
    fn drop(&mut self) {
        self.shared.change(|pair| {
            pair.done_writing[self.side] = true;
            pair.done_reading[self.side] = true;
            pair.queued[1 - self.side].clear();
        });
    }
}

impl LocalEnd {
    /// What this end is ready for of `want`, and `POLLHUP`.
    pub(super) fn events(&self, want: i16) -> i16 {
        self.shared.pair.lock().events(self.side) & (want | POLLHUP)
    }

    pub(super) fn watchers(&self) -> &Lock<WatchList> {
        &self.shared.watchers[self.side]
    }

    pub(super) fn recv(&self, out: &mut [u8], nonblock: bool, flags: c_int) -> isize {
        if flags & !(MSG_DONTWAIT | MSG_PEEK) != 0 { return fail_long(EOPNOTSUPP); }
        let peer = 1 - self.side;
        loop {
            let seen = GENERATION.load(Ordering::SeqCst);
            let mut pair = self.shared.pair.lock();
            let queued = &mut pair.queued[peer];
            if !queued.is_empty() || out.is_empty() {
                let n = out.len().min(queued.len());
                for (dst, byte) in out.iter_mut().zip(queued.iter()) { *dst = *byte; }
                if flags & MSG_PEEK == 0 { queued.drain(..n); }
                return n as isize;
            }
            if pair.done_writing[peer] || pair.done_reading[self.side] { return 0; }
            drop(pair);
            if nonblock || flags & MSG_DONTWAIT != 0 { return fail_long(EAGAIN); }
            crate::pthread::futex_wait(GENERATION.as_ptr(), seen, -1);
        }
    }

    pub(super) fn send(&self, data: &[u8], flags: c_int) -> isize {
        // Local writes never block and report a closed peer as EPIPE without a signal.
        if flags & !(MSG_DONTWAIT | MSG_NOSIGNAL) != 0 { return fail_long(EOPNOTSUPP); }
        let peer = 1 - self.side;
        let mut pair = self.shared.pair.lock();
        if pair.done_writing[self.side] || pair.done_reading[peer] { return fail_long(EPIPE); }
        pair.queued[self.side].extend(data);
        drop(pair);
        // News to an edge-triggered watcher also on top of unread bytes.
        if !data.is_empty() { self.shared.watchers[peer].lock().notify(POLLIN); }
        changed();
        data.len() as isize
    }

    fn shutdown(&self, how: c_int) -> Result<(), i32> {
        let (read, write) = match how {
            0 => (true, false),
            1 => (false, true),
            2 => (true, true),
            _ => return Err(EINVAL),
        };
        self.shared.change(|pair| {
            pair.done_reading[self.side] |= read;
            pair.done_writing[self.side] |= write;
        });
        Ok(())
    }
}

fn changed() {
    GENERATION.fetch_add(1, Ordering::SeqCst);
    crate::pthread::futex_wake(GENERATION.as_ptr(), u32::MAX);
    crate::net_sock::poll_signal();
}

/// A `poll` that may sleep, counted from before its scan to its end.
pub(super) struct Polling;

impl Polling {
    pub(super) fn enter() -> Self {
        POLLS.fetch_add(1, Ordering::SeqCst);
        Polling
    }
}

impl Drop for Polling {
    fn drop(&mut self) { POLLS.fetch_sub(1, Ordering::SeqCst); }
}

/// An `eventfd` or an `epoll` changed: wakes every `poll` that sleeps. Either that `poll` is
/// counted by now, or its scan comes after the change.
pub(super) fn changed_for_polls() {
    if POLLS.load(Ordering::SeqCst) != 0 { changed(); }
}

/// `changed_for_polls` without the network's poll sets, for a change the network makes itself: it
/// holds its locks, and signals the sets itself right after.
pub(super) fn wake_local_polls() {
    if POLLS.load(Ordering::SeqCst) != 0 {
        GENERATION.fetch_add(1, Ordering::SeqCst);
        crate::pthread::futex_wake(GENERATION.as_ptr(), u32::MAX);
    }
}

/// Sampled before a `poll` scan: [`wait_change`] returns at once if any pair changed since.
pub(super) fn generation() -> u32 {
    GENERATION.load(Ordering::SeqCst)
}

/// Sleeps until a pair changes after `seen` or the monotonic clock reaches `until`.
pub(super) fn wait_change(seen: u32, until: Option<u64>) {
    let timeout = until.map_or(-1, |end| end.saturating_sub((pal().monotonic_ns)()).min(i64::MAX as u64) as i64);
    if timeout != 0 {
        crate::pthread::futex_wait(GENERATION.as_ptr(), seen, timeout);
    }
}

/// `shutdown` for a descriptor of a pair; `None` for any other descriptor.
pub(crate) fn local_shutdown(fd: c_int, how: c_int) -> Option<c_int> {
    let opened = file(fd)?;
    let Node::LocalStream(end) = &opened.node else { return None };
    Some(end.shutdown(how).map_or_else(fail, |()| 0))
}

/// # Safety
/// `out` must point at two writable descriptors.
#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn socketpair(domain: c_int, kind: c_int, _protocol: c_int, out: *mut c_int) -> c_int {
    if domain != AF_UNIX {
        return fail(EAFNOSUPPORT);
    }
    // SOCK_CLOEXEC means nothing without other processes; SOCK_NONBLOCK is the descriptors'.
    if kind & 0xFF != SOCK_STREAM {
        return fail(EPROTONOSUPPORT);
    }
    if out.is_null() {
        return fail(EFAULT);
    }
    let flags = O_RDWR | if kind & SOCK_NONBLOCK != 0 { O_NONBLOCK } else { 0 };
    let shared = Arc::new(Shared {
        pair: Lock::new(Pair::default()),
        watchers: [const { Lock::new(WatchList::new()) }; 2],
    });
    let mut fds = [-1; 2];
    for (side, fd) in fds.iter_mut().enumerate() {
        let opened = open_file(Node::LocalStream(LocalEnd { shared: shared.clone(), side }), flags, b"socketpair:");
        *fd = FS.lock().install(opened, 0);
        if *fd < 0 {
            if side == 1 { close(fds[0]); }
            return -1;
        }
    }
    unsafe { out.cast::<[c_int; 2]>().write_unaligned(fds) };
    0
}

#[cfg(all(test, feature = "self-tests"))]
mod tests {
    use super::*;
    use crate::fs_store::test_env::{await_parked, TEST_SERIAL};

    fn errno() -> i32 { unsafe { *__errno_location() } }

    fn pair(kind: c_int) -> [c_int; 2] {
        let mut fds = [-1; 2];
        assert_eq!(unsafe { socketpair(AF_UNIX, kind, 0, fds.as_mut_ptr()) }, 0);
        fds
    }

    #[test]
    fn unix_stream_send_wakes_a_mixed_poll_and_recv_drains_it() {
        let _serial = TEST_SERIAL.lock().unwrap();
        let network = install_socket(7, false);
        assert!(network >= 0);
        let [poke, wait] = pair(SOCK_STREAM | 0o2000000);
        let mut fds = [network, wait].map(|fd| PollFd { fd, events: POLLIN, revents: 0 });
        let on: c_int = 1;
        let mut buf = [0u8; 8];
        // SAFETY: the ioctl value, poll entries and byte buffers live through each call.
        unsafe {
            for fd in [poke, wait] {
                assert_eq!(ioctl(fd, 0x5421, &on as *const c_int as usize), 0);
            }
            assert_eq!(poll(fds.as_mut_ptr(), 2, 0), 0);
            assert_eq!(send(poke, b"x".as_ptr().cast(), 1, MSG_NOSIGNAL), 1);
            assert_eq!(poll(fds.as_mut_ptr(), 2, 0), 1);
            assert_eq!((fds[0].revents, fds[1].revents), (0, POLLIN));
            assert_eq!(recv(wait, buf.as_mut_ptr().cast(), buf.len(), 0), 1);
            assert_eq!(buf[0], b'x');
            assert_eq!(recv(wait, buf.as_mut_ptr().cast(), buf.len(), 0), -1);
            assert_eq!(errno(), EAGAIN);
            assert_eq!(poll(fds.as_mut_ptr(), 2, 0), 0);
        }
        for fd in [network, poke, wait] { assert_eq!(close(fd), 0); }
    }

    #[test]
    fn local_message_flags_are_per_call_and_preserve_shutdown() {
        let _serial = TEST_SERIAL.lock().unwrap();
        let [a, b] = pair(SOCK_STREAM);
        let mut buf = [0u8; 4];
        // SAFETY: the input literal and output buffer cover the requested byte counts.
        unsafe {
            assert_eq!(recv(b, buf.as_mut_ptr().cast(), buf.len(), MSG_DONTWAIT), -1);
            assert_eq!(errno(), EAGAIN);
            assert_eq!(fcntl(b, 3, 0) & O_NONBLOCK, 0);
            assert_eq!(send(a, b"go".as_ptr().cast(), 2, MSG_PEEK), -1);
            assert_eq!(errno(), EOPNOTSUPP);
            assert_eq!(send(a, b"go".as_ptr().cast(), 2, MSG_DONTWAIT | MSG_NOSIGNAL), 2);
            assert_eq!(recv(b, buf.as_mut_ptr().cast(), buf.len(), MSG_PEEK), 2);
            assert_eq!(&buf[..2], b"go");
            assert_eq!(local_shutdown(a, 1), Some(0));
            assert_eq!(recv(b, buf.as_mut_ptr().cast(), buf.len(), 0), 2);
            assert_eq!(recv(b, buf.as_mut_ptr().cast(), buf.len(), 0), 0);
            assert_eq!(send(a, b"x".as_ptr().cast(), 1, MSG_NOSIGNAL), -1);
            assert_eq!(errno(), EPIPE);
        }
        for fd in [a, b] { assert_eq!(close(fd), 0); }
    }

    #[test]
    fn a_pair_carries_bytes_both_ways_and_ends_like_a_stream() {
        let _serial = TEST_SERIAL.lock().unwrap();
        let mut none = [-1; 2];
        assert_eq!(unsafe { socketpair(2, SOCK_STREAM, 0, none.as_mut_ptr()) }, -1);
        assert_eq!(errno(), EAFNOSUPPORT);
        assert_eq!(unsafe { socketpair(AF_UNIX, 2, 0, none.as_mut_ptr()) }, -1);
        assert_eq!(errno(), EPROTONOSUPPORT);

        // std's UnixStream::pair asks for SOCK_CLOEXEC (0o2000000).
        let [a, b] = pair(SOCK_STREAM | SOCK_NONBLOCK | 0o2000000);
        let mut buf = [0u8; 8];
        assert_eq!(unsafe { read(b, buf.as_mut_ptr().cast(), buf.len()) }, -1);
        assert_eq!(errno(), EAGAIN);
        assert_eq!(unsafe { write(a, b"ping".as_ptr().cast(), 4) }, 4);
        assert_eq!(unsafe { write(b, b"pong".as_ptr().cast(), 4) }, 4);
        assert_eq!(unsafe { read(b, buf.as_mut_ptr().cast(), 2) }, 2);
        assert_eq!(unsafe { read(b, buf[2..].as_mut_ptr().cast(), 6) }, 2);
        assert_eq!(&buf[..4], b"ping");
        assert_eq!(unsafe { read(a, buf.as_mut_ptr().cast(), 8) }, 4);
        assert_eq!(&buf[..4], b"pong");

        let mut fds = [PollFd { fd: a, events: POLLIN | POLLOUT, revents: 0 }, PollFd { fd: b, events: POLLIN, revents: 0 }];
        assert_eq!(unsafe { poll(fds.as_mut_ptr(), 2, 0) }, 1);
        assert_eq!((fds[0].revents, fds[1].revents), (POLLOUT, 0));

        // A's SHUT_WR: B reads the end of the stream, A can no longer write.
        assert_eq!(local_shutdown(a, 1), Some(0));
        assert_eq!(local_shutdown(a, 7), Some(-1));
        assert_eq!(errno(), EINVAL);
        assert_eq!(unsafe { poll(fds.as_mut_ptr(), 2, 0) }, 2);
        assert_eq!(fds[1].revents, POLLIN);
        assert_eq!(unsafe { read(b, buf.as_mut_ptr().cast(), 8) }, 0);
        assert_eq!(unsafe { write(a, b"x".as_ptr().cast(), 1) }, -1);
        assert_eq!(errno(), EPIPE);

        // B's last close: A is shut both ways and still reads what B wrote before it.
        assert_eq!(unsafe { write(b, b"late".as_ptr().cast(), 4) }, 4);
        assert_eq!(close(b), 0);
        fds[0].events = POLLIN;
        assert_eq!(unsafe { poll(fds.as_mut_ptr(), 1, 0) }, 1);
        assert_eq!(fds[0].revents, POLLIN | POLLHUP);
        assert_eq!(unsafe { read(a, buf.as_mut_ptr().cast(), 8) }, 4);
        assert_eq!(unsafe { read(a, buf.as_mut_ptr().cast(), 8) }, 0);
        assert_eq!(local_shutdown(0, 1), None);
        assert_eq!(close(a), 0);
    }

    #[test]
    fn poll_and_a_blocking_read_wake_when_the_other_end_changes() {
        let _serial = TEST_SERIAL.lock().unwrap();
        // The connect race's cancel signal: poll sleeps on one end until the other's SHUT_WR.
        let [stop, wake] = pair(SOCK_STREAM);
        let waker = std::thread::spawn(move || {
            await_parked(1);
            assert_eq!(local_shutdown(wake, 1), Some(0));
        });
        let mut fds = [PollFd { fd: stop, events: POLLIN, revents: 0 }];
        assert_eq!(unsafe { poll(fds.as_mut_ptr(), 1, -1) }, 1);
        assert_eq!(fds[0].revents, POLLIN);
        waker.join().unwrap();
        let mut buf = [0u8; 4];
        assert_eq!(unsafe { read(stop, buf.as_mut_ptr().cast(), 4) }, 0);

        let [r, w] = pair(SOCK_STREAM);
        let writer = std::thread::spawn(move || {
            await_parked(1);
            assert_eq!(unsafe { write(w, b"go".as_ptr().cast(), 2) }, 2);
        });
        assert_eq!(unsafe { read(r, buf.as_mut_ptr().cast(), 4) }, 2);
        assert_eq!(&buf[..2], b"go");
        writer.join().unwrap();
        for fd in [stop, wake, r, w] { assert_eq!(close(fd), 0); }
    }
}
