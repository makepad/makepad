//! One thread that waits for every watched socket of the process, and tells whoever armed one
//! that it may be read or written.
//!
//! The thread starts with the first [`Watch`] and is joined when the last one goes. It sleeps in
//! the system's own poller without a timeout, so sockets at rest cost no wakeups.
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::thread::{self, JoinHandle, Thread};

/// How many sockets one turn of the reactor takes in; the rest wait for the next turn.
const BATCH: usize = 64;
/// The end of the free list. No slot has this index, so [`WAKE`] is no socket's token.
const NONE: u32 = u32::MAX;
/// What the poller calls its own wakeup.
const WAKE: u64 = u64::MAX;

/// What an armed socket waits for. A socket that failed, or whose peer ended it, is ready for
/// both. A local `shutdown(Read)` is no such end everywhere: `WSAPoll` does not report it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Interest {
    Read,
    Write,
    /// Whichever comes first. Where the system keeps a filter for each (kqueue), the other one
    /// stays armed until the next arm and may wake once more.
    Either,
}
impl Interest {
    fn reads(self) -> bool { self != Self::Write }
    fn writes(self) -> bool { self != Self::Read }
}

/// What happens when an armed socket is ready. It runs on the reactor's thread with no lock held,
/// and every other socket waits for it: it must neither block nor panic.
#[derive(Clone)]
pub enum Waker {
    /// Sets the flag, then unparks the thread.
    FlagUnpark { flag: Arc<AtomicBool>, thread: Thread },
    Notify(Arc<dyn Fn() + Send + Sync>),
}
impl Waker {
    pub fn notify(f: impl Fn() + Send + Sync + 'static) -> Self { Self::Notify(Arc::new(f)) }

    fn wake(self) {
        match self {
            Self::FlagUnpark { flag, thread } => {
                flag.store(true, Ordering::Release);
                thread.unpark();
            }
            Self::Notify(f) => f(),
        }
    }
}

struct Slot {
    waker: Option<Waker>,
    /// Counts the watches this slot has served: an event for an earlier one finds no waker.
    generation: u32,
    next_free: u32,
}
const _: () = assert!(std::mem::size_of::<Slot>() <= 32);

struct Slots {
    all: Vec<Slot>,
    free: u32,
}
impl Slots {
    fn insert(&mut self, waker: Waker) -> u64 {
        let index = if self.free != NONE {
            let index = self.free;
            let slot = &mut self.all[index as usize];
            self.free = slot.next_free;
            slot.waker = Some(waker);
            index
        } else {
            let index = u32::try_from(self.all.len()).ok().filter(|&i| i != NONE).expect("more sockets than tokens");
            self.all.push(Slot { waker: Some(waker), generation: 0, next_free: NONE });
            index
        };
        u64::from(self.all[index as usize].generation) << 32 | u64::from(index)
    }

    /// The waker's place, while the watch of `token` lives.
    fn waker(&mut self, token: u64) -> Option<&mut Option<Waker>> {
        let slot = self.all.get_mut(token as u32 as usize)?;
        (slot.generation == (token >> 32) as u32).then_some(&mut slot.waker)
    }

    fn remove(&mut self, token: u64) -> Option<Waker> {
        let waker = self.waker(token)?.take();
        let slot = &mut self.all[token as u32 as usize];
        slot.generation = slot.generation.wrapping_add(1);
        slot.next_free = std::mem::replace(&mut self.free, token as u32);
        waker
    }
}

/// What the reactor's thread shares with the watches.
struct Core {
    poller: os::Poller,
    slots: Mutex<Slots>,
    stop: AtomicBool,
}
impl Core {
    fn new() -> io::Result<Self> {
        Ok(Self {
            poller: os::Poller::new()?,
            slots: Mutex::new(Slots { all: Vec::new(), free: NONE }),
            stop: AtomicBool::new(false),
        })
    }

    fn slots(&self) -> MutexGuard<'_, Slots> { self.slots.lock().unwrap_or_else(PoisonError::into_inner) }

    /// Waits for the next sockets to be ready and wakes those who armed them.
    fn turn(&self, events: &mut os::Events) {
        let mut tokens = [WAKE; BATCH];
        let ready = match self.poller.wait(events, &mut tokens) {
            Ok(ready) => ready,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => 0,
            Err(e) => panic!("the socket reactor cannot wait: {e}"),
        };
        let mut wakers = [const { None::<Waker> }; BATCH];
        {
            let mut slots = self.slots();
            for (waker, &token) in wakers.iter_mut().zip(&tokens[..ready]) {
                *waker = slots.waker(token).and_then(|waker| waker.clone());
            }
        }
        wakers.into_iter().take(ready).flatten().for_each(Waker::wake);
    }
}

static SHARED: Mutex<Weak<SocketReactor>> = Mutex::new(Weak::new());

fn shared() -> MutexGuard<'static, Weak<SocketReactor>> { SHARED.lock().unwrap_or_else(PoisonError::into_inner) }

/// The poller and its thread, for as long as somebody holds it or one of its watches.
pub struct SocketReactor {
    core: Arc<Core>,
    thread: Option<JoinHandle<()>>,
}
impl SocketReactor {
    /// The one reactor of the process.
    pub fn shared() -> io::Result<Arc<Self>> {
        let mut shared = shared();
        if let Some(reactor) = shared.upgrade() { return Ok(reactor); }
        let reactor = Self::start()?;
        *shared = Arc::downgrade(&reactor);
        Ok(reactor)
    }

    fn start() -> io::Result<Arc<Self>> {
        let core = Arc::new(Core::new()?);
        let own = core.clone();
        let thread = thread::Builder::new().name("socket-reactor".into()).spawn(move || {
            let mut events = os::Events::new();
            while !own.stop.load(Ordering::Acquire) { own.turn(&mut events); }
        })?;
        Ok(Arc::new(Self { core, thread: Some(thread) }))
    }

    /// Watches `socket`, which must stay open until the watch is dropped and have no other watch.
    /// The poller learns of it with the first [`Watch::arm`]: nothing wakes before.
    pub fn watch(self: &Arc<Self>, socket: &impl os::Socket, waker: Waker) -> Watch {
        let token = self.core.slots().insert(waker);
        Watch { reactor: self.clone(), socket: os::raw(socket), token }
    }
}
impl Drop for SocketReactor {
    fn drop(&mut self) {
        {
            let mut shared = shared();
            if std::ptr::eq(shared.as_ptr(), self) { *shared = Weak::new(); }
        }
        self.core.stop.store(true, Ordering::Release);
        self.core.poller.wake();
        let Some(thread) = self.thread.take() else { return };
        // A waker may own the last watch. The thread then ends after this turn.
        if thread.thread().id() != thread::current().id() { let _ = thread.join(); }
    }
}

/// A socket the reactor knows. Dropping it takes the socket out of the poller before the drop
/// returns: drop the watch first, then close the socket. A wake that is already on its way may
/// still arrive afterwards, but never at the watch of a later socket.
pub struct Watch {
    reactor: Arc<SocketReactor>,
    socket: os::Raw,
    token: u64,
}
impl Watch {
    /// Asks for one wake, now if the socket is ready already. It replaces what was armed before.
    /// The wake is a hint: the socket may turn out to have nothing.
    pub fn arm(&self, interest: Interest) -> io::Result<()> {
        self.reactor.core.poller.arm(self.socket, self.token, interest)
    }

    /// Whom to wake from now on, also for what is armed already. A wake on its way to the
    /// previous waker does not come again: arm after this call to be sure of one.
    pub fn set_waker(&self, waker: Waker) {
        let old = self.reactor.core.slots().waker(self.token).and_then(|place| place.replace(waker));
        // Whatever the old waker owned goes without the lock.
        drop(old);
    }
}
impl Drop for Watch {
    fn drop(&mut self) {
        self.reactor.core.poller.remove(self.socket, self.token);
        let waker = self.reactor.core.slots().remove(self.token);
        drop(waker);
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
mod os {
    use super::{Interest, BATCH, WAKE};
    use std::ffi::c_void;
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    pub use std::os::fd::{AsRawFd as Socket, RawFd as Raw};

    const CLOEXEC: i32 = 0x80000;
    const EFD_NONBLOCK: i32 = 0x800;
    const CTL_ADD: i32 = 1;
    const CTL_DEL: i32 = 2;
    const CTL_MOD: i32 = 3;
    const IN: u32 = 1;
    const OUT: u32 = 4;
    const RDHUP: u32 = 0x2000;
    const ONESHOT: u32 = 1 << 30;
    const ENOENT: i32 = 2;
    const EEXIST: i32 = 17;

    #[cfg_attr(target_arch = "x86_64", repr(C, packed))]
    #[cfg_attr(not(target_arch = "x86_64"), repr(C))]
    #[derive(Clone, Copy)]
    struct Event {
        events: u32,
        token: u64,
    }
    const _: () = assert!(size_of::<Event>() == if cfg!(any(target_arch = "x86_64", target_arch = "x86")) { 12 } else { 16 });

    extern "C" {
        fn epoll_create1(flags: i32) -> i32;
        fn epoll_ctl(epoll: i32, op: i32, fd: i32, event: *mut Event) -> i32;
        fn epoll_wait(epoll: i32, events: *mut Event, max: i32, timeout_ms: i32) -> i32;
        fn eventfd(initial: u32, flags: i32) -> i32;
        fn write(fd: i32, data: *const c_void, len: usize) -> isize;
    }

    pub fn raw(socket: &impl Socket) -> Raw { socket.as_raw_fd() }

    fn owned(fd: i32) -> io::Result<OwnedFd> {
        if fd < 0 { return Err(io::Error::last_os_error()); }
        // SAFETY: the call that just returned this descriptor gave it to nobody else.
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    pub struct Events([Event; BATCH]);
    impl Events {
        pub fn new() -> Self { Self([Event { events: 0, token: 0 }; BATCH]) }
    }

    pub struct Poller {
        epoll: OwnedFd,
        /// Written once, to end the thread, and never read.
        wake: OwnedFd,
    }
    impl Poller {
        pub fn new() -> io::Result<Self> {
            // SAFETY: neither call takes a pointer.
            let (epoll, wake) = unsafe { (owned(epoll_create1(CLOEXEC))?, owned(eventfd(0, EFD_NONBLOCK | CLOEXEC))?) };
            let poller = Self { epoll, wake };
            poller.control(CTL_ADD, poller.wake.as_raw_fd(), WAKE, IN)?;
            Ok(poller)
        }

        fn control(&self, op: i32, fd: Raw, token: u64, events: u32) -> io::Result<()> {
            let mut event = Event { events, token };
            // SAFETY: the event outlives the call, which only reads it.
            let r = unsafe { epoll_ctl(self.epoll.as_raw_fd(), op, fd, &mut event) };
            if r < 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
        }

        pub fn arm(&self, fd: Raw, token: u64, interest: Interest) -> io::Result<()> {
            let read = if interest.reads() { IN | RDHUP } else { 0 };
            let write = if interest.writes() { OUT } else { 0 };
            let set = |op| self.control(op, fd, token, read | write | ONESHOT);
            // The first arm adds the socket: once added, its end and its errors wake even with
            // no interest set. Another thread's first arm may get there in between.
            match set(CTL_MOD) {
                Err(e) if e.raw_os_error() == Some(ENOENT) => match set(CTL_ADD) {
                    Err(e) if e.raw_os_error() == Some(EEXIST) => set(CTL_MOD),
                    added => added,
                },
                changed => changed,
            }
        }

        /// A socket that was never armed is not there to remove.
        pub fn remove(&self, fd: Raw, token: u64) { let _ = self.control(CTL_DEL, fd, token, 0); }

        pub fn wake(&self) {
            let one = 1u64.to_ne_bytes();
            // SAFETY: the eight bytes outlive the call.
            unsafe { write(self.wake.as_raw_fd(), one.as_ptr().cast(), one.len()) };
        }

        /// The tokens of the sockets that are ready, disarmed; how many there are.
        pub fn wait(&self, events: &mut Events, tokens: &mut [u64; BATCH]) -> io::Result<usize> {
            // SAFETY: the kernel writes at most `BATCH` events into the array during the call.
            let n = unsafe { epoll_wait(self.epoll.as_raw_fd(), events.0.as_mut_ptr(), BATCH as i32, -1) };
            let n = usize::try_from(n).map_err(|_| io::Error::last_os_error())?;
            for (token, event) in tokens.iter_mut().zip(&events.0[..n]) { *token = event.token; }
            Ok(n)
        }
    }
}

#[cfg(any(target_vendor = "apple", target_os = "freebsd"))]
mod os {
    use super::{Interest, BATCH, WAKE};
    use std::ffi::c_void;
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    pub use std::os::fd::{AsRawFd as Socket, RawFd as Raw};

    const READ: i16 = -1;
    const WRITE: i16 = -2;
    const USER: i16 = if cfg!(target_os = "freebsd") { -11 } else { -10 };
    const ADD: u16 = 0x1;
    const DELETE: u16 = 0x2;
    const ONESHOT: u16 = 0x10;
    const RECEIPT: u16 = 0x40;
    const TRIGGER: u32 = 0x0100_0000;
    const ENOENT: i64 = 2;
    const F_SETFD: i32 = 2;
    const FD_CLOEXEC: i32 = 1;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Event {
        ident: usize,
        filter: i16,
        flags: u16,
        fflags: u32,
        data: i64,
        token: *mut c_void,
        #[cfg(target_os = "freebsd")]
        ext: [u64; 4],
    }
    // The user data carries a whole token.
    const _: () = assert!(size_of::<*mut c_void>() == size_of::<u64>());

    extern "C" {
        fn kqueue() -> i32;
        fn fcntl(fd: i32, cmd: i32, ...) -> i32;
        fn kevent(queue: i32, changes: *const Event, n: i32, events: *mut Event, max: i32, timeout: *const c_void) -> i32;
    }

    pub fn raw(socket: &impl Socket) -> Raw { socket.as_raw_fd() }

    fn event(ident: usize, filter: i16, flags: u16, fflags: u32, token: u64) -> Event {
        Event {
            ident, filter, flags, fflags, data: 0, token: token as *mut c_void,
            #[cfg(target_os = "freebsd")]
            ext: [0; 4],
        }
    }

    pub struct Events([Event; BATCH]);
    impl Events {
        pub fn new() -> Self { Self([event(0, 0, 0, 0, 0); BATCH]) }
    }

    pub struct Poller(OwnedFd);
    impl Poller {
        pub fn new() -> io::Result<Self> {
            // SAFETY: the call takes nothing.
            let fd = unsafe { kqueue() };
            if fd < 0 { return Err(io::Error::last_os_error()); }
            // SAFETY: kqueue just returned this descriptor and gave it to nobody else.
            let poller = Self(unsafe { OwnedFd::from_raw_fd(fd) });
            // SAFETY: the command takes an integer and no pointer.
            if unsafe { fcntl(fd, F_SETFD, FD_CLOEXEC) } < 0 { return Err(io::Error::last_os_error()); }
            poller.change([event(0, USER, ADD, 0, WAKE)])?;
            Ok(poller)
        }

        /// Makes every change and takes no event: with a receipt asked for each, the receipts
        /// fill the list.
        fn change<const N: usize>(&self, mut changes: [Event; N]) -> io::Result<()> {
            for change in &mut changes { change.flags |= RECEIPT; }
            let mut receipts = changes;
            let n = loop {
                // SAFETY: both lists hold `N` events: the kernel reads the one and writes at most
                // `N` receipts to the other. Without a timeout to read, null waits for nothing here.
                let n = unsafe { kevent(self.0.as_raw_fd(), changes.as_ptr(), N as i32, receipts.as_mut_ptr(), N as i32, std::ptr::null()) };
                if let Ok(n) = usize::try_from(n) { break n; }
                let e = io::Error::last_os_error();
                // Every change can be made twice.
                if e.kind() != io::ErrorKind::Interrupted { return Err(e); }
            };
            // A receipt's own flags need not say what the change was.
            let failed = receipts[..n].iter().zip(&changes)
                .find(|(receipt, change)| receipt.data != 0 && !(receipt.data == ENOENT && change.flags & DELETE != 0));
            failed.map_or(Ok(()), |(receipt, _)| Err(io::Error::from_raw_os_error(receipt.data as i32)))
        }

        pub fn arm(&self, fd: Raw, token: u64, interest: Interest) -> io::Result<()> {
            let flags = |on| if on { ADD | ONESHOT } else { DELETE };
            self.change([
                event(fd as usize, READ, flags(interest.reads()), 0, token),
                event(fd as usize, WRITE, flags(interest.writes()), 0, token),
            ])
        }

        pub fn remove(&self, fd: Raw, token: u64) {
            let _ = self.change([event(fd as usize, READ, DELETE, 0, token), event(fd as usize, WRITE, DELETE, 0, token)]);
        }

        /// Stays pending, to end the thread.
        pub fn wake(&self) { let _ = self.change([event(0, USER, 0, TRIGGER, WAKE)]); }

        /// The tokens of the sockets that are ready, disarmed; how many there are.
        pub fn wait(&self, events: &mut Events, tokens: &mut [u64; BATCH]) -> io::Result<usize> {
            // SAFETY: the kernel writes at most `BATCH` events into the array during the call.
            let n = unsafe { kevent(self.0.as_raw_fd(), std::ptr::null(), 0, events.0.as_mut_ptr(), BATCH as i32, std::ptr::null()) };
            let n = usize::try_from(n).map_err(|_| io::Error::last_os_error())?;
            for (token, event) in tokens.iter_mut().zip(&events.0[..n]) { *token = event.token as u64; }
            Ok(n)
        }
    }
    // SAFETY: the pointers in an event are tokens, which nobody follows.
    unsafe impl Send for Events {}
}

/// `WSAPoll` takes the whole list of sockets with every call, so a change interrupts the wait
/// with a loopback byte and the next call has the new list.
#[cfg(windows)]
mod os {
    use super::{Interest, BATCH, WAKE};
    use std::io::{self, Read, Write};
    use std::net::{Ipv4Addr, TcpListener, TcpStream};
    pub use std::os::windows::io::{AsRawSocket as Socket, RawSocket as Raw};
    use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
    use std::time::Duration;

    /// Not the out-of-band data, which nobody here reads: it would wake every arm.
    const IN: i16 = 0x100;
    const OUT: i16 = 0x10;
    /// Before the next try, when `WSAPoll` itself fails transiently.
    const RETRY: Duration = Duration::from_millis(10);
    /// Upper bound on a single `WSAPoll` sleep so shutdown/deregister still finish even if
    /// Winsock persistently refuses loopback wake writes (`WSAENOBUFS`, etc.).
    const FALLBACK_POLL_MS: i32 = 250;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct PollFd {
        socket: usize,
        events: i16,
        ready: i16,
    }
    #[link(name = "ws2_32")]
    extern "system" {
        fn WSAPoll(fds: *mut PollFd, n: u32, timeout_ms: i32) -> i32;
    }

    pub fn raw(socket: &impl Socket) -> Raw { socket.as_raw_socket() }

    /// The list of one call, with the token of each entry. The first entry is the wakeup.
    #[derive(Default)]
    pub struct Events {
        fds: Vec<PollFd>,
        tokens: Vec<u64>,
    }
    impl Events {
        pub fn new() -> Self { Self::default() }
    }

    struct Armed {
        /// The armed sockets alone.
        list: Events,
        polling: bool,
        /// A wakeup before the next wait could not be sent: that wait must not sleep.
        owed: bool,
        /// False only if the loopback wake pair ever closed/errored; omits it from `WSAPoll`
        /// so `FALLBACK_POLL_MS` keeps progress bounded without spinning on `POLLHUP`/`POLLERR`.
        wake_ok: bool,
        /// How many waits have begun.
        turn: u64,
    }
    impl Default for Armed {
        fn default() -> Self {
            Self { list: Events::default(), polling: false, owed: false, wake_ok: true, turn: 0 }
        }
    }
    impl Armed {
        fn take(&mut self, token: u64) -> bool {
            let Some(at) = self.list.tokens.iter().position(|&t| t == token) else { return false };
            self.list.tokens.swap_remove(at);
            self.list.fds.swap_remove(at);
            true
        }
    }

    pub struct Poller {
        /// Reliable loopback TCP wake pair (`wake_tx` -> `wake_rx`).
        wake_tx: TcpStream,
        wake_rx: TcpStream,
        armed: Mutex<Armed>,
        polled: Condvar,
    }
    impl Poller {
        pub fn new() -> io::Result<Self> {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
            let addr = listener.local_addr()?;
            let wake_tx = TcpStream::connect(addr)?;
            let (wake_rx, _) = listener.accept()?;
            let _ = wake_tx.set_nodelay(true);
            let _ = wake_rx.set_nodelay(true);
            wake_tx.set_nonblocking(true)?;
            wake_rx.set_nonblocking(true)?;
            Ok(Self { wake_tx, wake_rx, armed: Mutex::default(), polled: Condvar::new() })
        }

        fn armed(&self) -> MutexGuard<'_, Armed> { self.armed.lock().unwrap_or_else(PoisonError::into_inner) }

        pub fn arm(&self, socket: Raw, token: u64, interest: Interest) -> io::Result<()> {
            let events = if interest.reads() { IN } else { 0 } | if interest.writes() { OUT } else { 0 };
            let mut armed = self.armed();
            armed.take(token);
            armed.list.tokens.push(token);
            armed.list.fds.push(PollFd { socket: socket as usize, events, ready: 0 });
            if armed.polling { drop(self.interrupt(armed)); }
            Ok(())
        }

        /// Returns once no wait has the socket in its list.
        pub fn remove(&self, _: Raw, token: u64) {
            let mut armed = self.armed();
            if !armed.take(token) || !armed.polling { return; }
            let turn = armed.turn;
            armed = self.interrupt(armed);
            while armed.polling && armed.turn == turn {
                armed = self.polled.wait(armed).unwrap_or_else(PoisonError::into_inner);
            }
        }

        pub fn wake(&self) { drop(self.interrupt(self.armed())); }

        /// Ends the wait that is on, or else the next one. TCP loopback guarantees delivery;
        /// `WouldBlock` means unread wake bytes are already buffered on `wake_rx`. Any other
        /// write failure marks `owed` so the next turn does not sleep while `FALLBACK_POLL_MS`
        /// bounds the current `WSAPoll` call without spinning.
        fn interrupt<'a>(&'a self, mut armed: MutexGuard<'a, Armed>) -> MutexGuard<'a, Armed> {
            if !armed.wake_ok {
                armed.owed = true;
                return armed;
            }
            match (&self.wake_tx).write(&[0]) {
                Ok(n) if n > 0 => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                _ => armed.owed = true,
            }
            armed
        }

        /// The tokens of the sockets that are ready, disarmed; how many there are.
        pub fn wait(&self, events: &mut Events, tokens: &mut [u64; BATCH]) -> io::Result<usize> {
            events.fds.clear();
            events.tokens.clear();
            let (has_wake, timeout_ms) = {
                let mut armed = self.armed();
                let has_wake = armed.wake_ok;
                if has_wake {
                    events.fds.push(PollFd { socket: raw(&self.wake_rx) as usize, events: IN, ready: 0 });
                    events.tokens.push(WAKE);
                }
                events.fds.extend_from_slice(&armed.list.fds);
                events.tokens.extend_from_slice(&armed.list.tokens);
                armed.polling = true;
                armed.turn += 1;
                (has_wake, if std::mem::take(&mut armed.owed) { 0 } else { FALLBACK_POLL_MS })
            };
            let r = if events.fds.is_empty() {
                if timeout_ms > 0 { std::thread::sleep(RETRY); }
                0
            } else {
                // SAFETY: the list is this thread's own and as long as said. Its sockets stay open:
                // `remove` waits for the end of this call.
                unsafe { WSAPoll(events.fds.as_mut_ptr(), events.fds.len() as u32, timeout_ms) }
            };
            let mut armed = self.armed();
            armed.polling = false;
            self.polled.notify_all();
            if r < 0 {
                // The network is down or memory is short. The sockets stay armed for the next turn.
                drop(armed);
                std::thread::sleep(RETRY);
                return Ok(0);
            }
            if has_wake && events.fds[0].ready != 0 {
                let mut drain = [0u8; 64];
                let mut eof = false;
                loop {
                    match (&self.wake_rx).read(&mut drain) {
                        Ok(0) => { eof = true; break; }
                        Ok(_) => {}
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(_) => { eof = true; break; }
                    }
                }
                if eof || (events.fds[0].ready & !IN) != 0 {
                    armed.wake_ok = false;
                }
            }
            let mut n = 0;
            for (fd, &token) in events.fds.iter().zip(&events.tokens) {
                if n == BATCH { break; }
                if token != WAKE && fd.ready != 0 && armed.take(token) {
                    tokens[n] = token;
                    n += 1;
                }
            }
            Ok(n)
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream, UdpSocket};
    use std::sync::mpsc;
    use std::time::Duration;

    const LONG: Duration = Duration::from_secs(20);

    /// A reactor without a thread, whose turns the test takes itself.
    pub(crate) struct Pumped {
        pub(crate) reactor: Arc<SocketReactor>,
        events: os::Events,
    }
    impl Pumped {
        pub(crate) fn new() -> Self {
            let core = Arc::new(Core::new().unwrap());
            Self { reactor: Arc::new(SocketReactor { core, thread: None }), events: os::Events::new() }
        }
        pub(crate) fn turn(&mut self) { self.reactor.core.turn(&mut self.events); }
    }

    /// Two UDP sockets connected to each other.
    pub(crate) fn datagrams() -> (UdpSocket, UdpSocket) {
        let [a, b] = [(); 2].map(|()| UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap());
        a.connect(b.local_addr().unwrap()).unwrap();
        b.connect(a.local_addr().unwrap()).unwrap();
        (a, b)
    }

    fn streams() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let a = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        (a, listener.accept().unwrap().0)
    }

    /// A waker that sets a flag for this thread.
    pub(crate) fn flagged() -> (Arc<AtomicBool>, Waker) {
        let flag = Arc::new(AtomicBool::new(false));
        (flag.clone(), Waker::FlagUnpark { flag, thread: thread::current() })
    }

    /// Waits for the flag and clears it.
    fn woken(flag: &AtomicBool) -> bool {
        let until = std::time::Instant::now() + LONG;
        while !flag.swap(false, Ordering::AcqRel) {
            let left = until.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() { return false; }
            thread::park_timeout(left);
        }
        true
    }

    #[test]
    fn one_arm_is_one_wake() {
        let mut pumped = Pumped::new();
        let ((a, to_a), (b, to_b)) = (datagrams(), datagrams());
        let ((a_ready, wake_a), (b_ready, wake_b)) = (flagged(), flagged());
        let watch_a = pumped.reactor.watch(&a, wake_a);
        let watch_b = pumped.reactor.watch(&b, wake_b);
        to_a.send(&[1]).unwrap();
        to_b.send(&[1]).unwrap();
        // Only `b` is armed, though both have something to read.
        watch_b.arm(Interest::Read).unwrap();
        while !b_ready.swap(false, Ordering::AcqRel) { pumped.turn(); }
        assert!(!a_ready.load(Ordering::Acquire));
        // What is still unread wakes again once armed again, and `b` is no longer.
        watch_a.arm(Interest::Read).unwrap();
        while !a_ready.swap(false, Ordering::AcqRel) { pumped.turn(); }
        assert!(!b_ready.load(Ordering::Acquire));
        // An empty socket can be written, and a later arm replaces an earlier one.
        a.recv(&mut [0]).unwrap();
        for interest in [Interest::Write, Interest::Either] {
            watch_a.arm(Interest::Read).unwrap();
            watch_a.arm(interest).unwrap();
            while !a_ready.swap(false, Ordering::AcqRel) { pumped.turn(); }
        }
        watch_a.arm(Interest::Write).unwrap();
        watch_a.arm(Interest::Read).unwrap();
        watch_b.arm(Interest::Read).unwrap();
        while !b_ready.swap(false, Ordering::AcqRel) { pumped.turn(); }
        assert!(!a_ready.load(Ordering::Acquire));
    }

    #[test]
    fn the_end_of_a_stream_wakes() {
        let reactor = SocketReactor::start().unwrap();
        let ends: &[fn(&TcpStream, TcpStream) -> Option<TcpStream>] = &[
            |_, b| { drop(b); None },
            |_, b| { b.shutdown(Shutdown::Write).unwrap(); Some(b) },
            // `WSAPoll` reports the peer's end alone.
            #[cfg(not(windows))]
            |a, b| { a.shutdown(Shutdown::Read).unwrap(); Some(b) },
        ];
        for (i, end) in ends.iter().enumerate() {
            let (a, b) = streams();
            let (ready, waker) = flagged();
            let watch = reactor.watch(&a, waker);
            watch.arm(Interest::Read).unwrap();
            let _peer = end(&a, b);
            assert!(woken(&ready), "end {i}");
        }
    }

    #[test]
    fn an_unarmed_watch_never_wakes() {
        let mut pumped = Pumped::new();
        let ((ended, peer), (b, to_b)) = (streams(), datagrams());
        let ((early, wake_ended), (ready, wake_b)) = (flagged(), flagged());
        let watch = pumped.reactor.watch(&ended, wake_ended);
        let watch_b = pumped.reactor.watch(&b, wake_b);
        // Both directions end: the system reports that without being asked.
        ended.shutdown(Shutdown::Write).unwrap();
        drop(peer);
        assert_eq!((&ended).read(&mut [0]).unwrap(), 0);
        for _ in 0..3 {
            to_b.send(&[1]).unwrap();
            watch_b.arm(Interest::Read).unwrap();
            while !ready.swap(false, Ordering::AcqRel) { pumped.turn(); }
            b.recv(&mut [0]).unwrap();
        }
        assert!(!early.load(Ordering::Acquire));
        watch.arm(Interest::Read).unwrap();
        while !early.load(Ordering::Acquire) { pumped.turn(); }
    }

    #[test]
    fn the_waker_changes_under_an_armed_watch() {
        let reactor = SocketReactor::start().unwrap();
        let (a, to_a) = datagrams();
        let (first, waker) = flagged();
        let watch = reactor.watch(&a, waker);
        watch.arm(Interest::Read).unwrap();
        let (sent, second) = mpsc::channel();
        watch.set_waker(Waker::notify(move || { let _ = sent.send(()); }));
        assert_eq!(Arc::strong_count(&first), 1, "the old waker is gone");
        to_a.send(&[1]).unwrap();
        second.recv_timeout(LONG).unwrap();
        assert!(!first.load(Ordering::Acquire));
    }

    #[test]
    fn sixty_four_sockets_at_once() {
        let reactor = SocketReactor::start().unwrap();
        thread::scope(|s| {
            for _ in 0..64 {
                let (mut near, mut far) = streams();
                for (socket, starts) in [(&mut near, true), (&mut far, false)].map(|(s, b)| (s.try_clone().unwrap(), b)) {
                    let (reactor, mut socket) = (&reactor, socket);
                    s.spawn(move || {
                        let (ready, waker) = flagged();
                        let watch = reactor.watch(&socket, waker);
                        if starts { socket.write_all(&[0]).unwrap(); }
                        for round in 0..50u8 {
                            watch.arm(Interest::Read).unwrap();
                            assert!(woken(&ready));
                            let mut byte = [0];
                            socket.read_exact(&mut byte).unwrap();
                            assert_eq!(byte[0], round);
                            if starts { byte[0] += 1; }
                            if !starts || round < 49 { socket.write_all(&byte).unwrap(); }
                        }
                    });
                }
            }
        });
    }

    /// The next socket takes the descriptor and the slot of the one before, whose event may be
    /// on its way.
    #[test]
    fn a_new_socket_gets_no_wake_of_the_last_one() {
        let reactor = SocketReactor::start().unwrap();
        thread::scope(|s| {
            for _ in 0..4 {
                s.spawn(|| for _ in 0..250 {
                    let (old, to_old) = datagrams();
                    let watch = reactor.watch(&old, flagged().1);
                    watch.arm(Interest::Read).unwrap();
                    to_old.send(&[1]).unwrap();
                    drop(watch);
                    drop(old);
                    let (new, to_new) = datagrams();
                    let (ready, waker) = flagged();
                    let watch = reactor.watch(&new, waker);
                    watch.arm(Interest::Read).unwrap();
                    thread::yield_now();
                    assert!(!ready.load(Ordering::Acquire));
                    to_new.send(&[1]).unwrap();
                    assert!(woken(&ready));
                });
            }
        });
        assert!(reactor.core.slots().all.len() <= 4, "the slots are used again");
    }

    #[test]
    fn the_thread_ends_with_the_last_watch() {
        let reactor = SocketReactor::shared().unwrap();
        assert!(Arc::ptr_eq(&reactor, &SocketReactor::shared().unwrap()));
        let (a, to_a) = datagrams();
        let watch = reactor.watch(&a, flagged().1);
        let core = Arc::downgrade(&reactor.core);
        drop(reactor);
        assert!(core.strong_count() == 2, "the watch keeps the thread");
        drop(watch);
        assert_eq!(core.strong_count(), 0, "the thread is joined and the poller closed");
        assert!(shared().upgrade().is_none());

        // The last watch may go on the reactor's own thread.
        let reactor = SocketReactor::shared().unwrap();
        let core = Arc::downgrade(&reactor.core);
        let (gone, ended) = mpsc::channel::<()>();
        let own = Arc::new(Mutex::new(None::<Watch>));
        let place = own.clone();
        let watch = reactor.watch(&a, Waker::notify(move || {
            let _ = &gone;
            drop(place.lock().unwrap().take());
        }));
        drop(reactor);
        to_a.send(&[1]).unwrap();
        let mut held = own.lock().unwrap();
        watch.arm(Interest::Read).unwrap();
        *held = Some(watch);
        drop(held);
        // The waker, and the sender in it, goes last.
        assert_eq!(ended.recv_timeout(LONG), Err(mpsc::RecvTimeoutError::Disconnected));
        while core.strong_count() != 0 { thread::yield_now(); }
    }
}
