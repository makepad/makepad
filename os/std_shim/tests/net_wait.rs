//! How a blocked socket call sleeps and ends (`src/net_sock.rs`), over a fake network stack and
//! the few pieces of the crate that file uses. The library itself is not linked: it defines the C
//! allocator.
#![allow(dead_code)]

extern crate alloc;

#[path = "../src/net_sock.rs"]
mod net_sock;

use fs_store::SocketId;
use net_sock::{on_close, poll_events, poll_ticket, provider, register_net_ops, unregister_net_ops, wait, NetSocketOps, OPT_TAKE_ERROR};
use std::cell::Cell;
use std::collections::BTreeMap;
use std::ffi::{c_char, c_int, CStr};
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

const EAFNOSUPPORT: i32 = 97;
const EAGAIN: i32 = 11;
const EBADF: i32 = 9;
const EFAULT: i32 = 14;
const EINPROGRESS: i32 = 115;
const EINVAL: i32 = 22;
const ENOPROTOOPT: i32 = 92;
const ETIMEDOUT: i32 = 110;

thread_local! { static ERRNO: Cell<i32> = const { Cell::new(0) }; }
fn fail(errno: i32) -> c_int { ERRNO.set(errno); -1 }
fn fail_long(errno: i32) -> isize { ERRNO.set(errno); -1 }
unsafe fn cstr<'a>(text: *const c_char) -> &'a [u8] { CStr::from_ptr(text).to_bytes() }

struct Lock<T>(Mutex<T>);
impl<T> Lock<T> {
    const fn new(value: T) -> Self { Self(Mutex::new(value)) }
    fn lock(&self) -> MutexGuard<'_, T> { self.0.lock().unwrap() }
}

struct Pal { monotonic_ns: fn() -> u64 }
fn pal() -> Pal {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    Pal { monotonic_ns: || START.get_or_init(Instant::now).elapsed().as_nanos() as u64 }
}

mod syscall {
    #[repr(C)]
    pub struct IoVec { pub base: *mut u8, pub len: usize }
}

mod fs_store {
    use std::ffi::{c_int, c_void};
    pub const MSG_DONTWAIT: c_int = 0x40;
    #[derive(Clone, Copy)]
    pub struct SocketId { pub id: u32, pub provider: u64 }
    // As the descriptor table's do for a socket.
    pub unsafe fn recv(fd: c_int, out: *mut c_void, len: usize, flags: c_int) -> isize {
        crate::net_sock::recv_from_fd(crate::of_now(fd as u32), false, std::slice::from_raw_parts_mut(out.cast(), len), flags)
    }
    pub unsafe fn send(fd: c_int, data: *const c_void, len: usize, flags: c_int) -> isize {
        crate::net_sock::send_from_fd(crate::of_now(fd as u32), false, std::slice::from_raw_parts(data.cast(), len), flags)
    }
    pub fn install_socket(id: u32, _: bool) -> c_int { id as c_int }
    pub fn socket_id(fd: c_int) -> Result<(SocketId, bool), i32> { Ok((crate::of_now(fd as u32), false)) }
    pub fn local_shutdown(_: c_int, _: c_int) -> Option<c_int> { None }
    pub fn socket_ready(_: u32, _: i16) {}
    /// Whoever this wakes asks for the events at once.
    pub fn sockets_down() {
        assert_eq!(crate::poll_events(crate::of_now(0), crate::POLLIN), crate::POLLERR | crate::POLLHUP);
        crate::DOWNS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// A futex over one condition variable.
mod pthread {
    use super::*;
    static GATE: Mutex<()> = Mutex::new(());
    static WOKEN: Condvar = Condvar::new();

    pub fn futex_wait(word: *const u32, expected: u32, timeout_ns: i64) -> i32 {
        let held = GATE.lock().unwrap();
        // SAFETY: the word is a static of `net_sock`.
        if unsafe { &*word.cast::<AtomicU32>() }.load(Ordering::SeqCst) == expected {
            let _ = WOKEN.wait_timeout(held, Duration::from_nanos(timeout_ns as u64)).unwrap();
        }
        0
    }

    pub fn futex_wake(_: *const u32, _: u32) -> u32 {
        let _held = GATE.lock().unwrap();
        WOKEN.notify_all();
        1
    }
}

mod sync {
    use super::*;
    /// `(closed, calls, reopened how often)`.
    pub struct DrainBarrier(Mutex<(bool, u32, u32)>, Condvar);
    pub struct DrainGuard<'a>(&'a DrainBarrier);
    impl DrainBarrier {
        pub const fn new_closed() -> Self { Self(Mutex::new((true, 0, 0)), Condvar::new()) }
        pub fn enter(&self) -> Option<DrainGuard<'_>> {
            let mut state = self.0.lock().unwrap();
            if state.0 { return None; }
            state.1 += 1;
            Some(DrainGuard(self))
        }
        pub fn close_and_drain(&self) {
            let mut state = self.0.lock().unwrap();
            state.0 = true;
            drop(self.1.wait_while(state, |s| s.1 != 0).unwrap());
        }
        pub fn reopen(&self) {
            let mut state = self.0.lock().unwrap();
            (state.0, state.2) = (false, state.2 + 1);
            self.1.notify_all();
        }
    }
    impl Drop for DrainGuard<'_> {
        fn drop(&mut self) {
            let mut state = self.0.0.lock().unwrap();
            state.1 -= 1;
            self.0.1.notify_all();
            if OUTLIVE.get() == Outlive::Now {
                OUTLIVE.set(Outlive::No);
                let networks = state.2;
                drop(self.0.1.wait_while(state, |s| s.2 == networks).unwrap());
            }
        }
    }
}

const POLLIN: i16 = 1;
const POLLOUT: i16 = 4;
const POLLERR: i16 = 8;
const POLLHUP: i16 = 0x10;

/// Whether the calling thread, once a wait of its ends with the network, comes back out of the
/// table only when the next network is there.
#[derive(Clone, Copy, PartialEq)]
enum Outlive { No, Next, Now }
thread_local! { static OUTLIVE: Cell<Outlive> = const { Cell::new(Outlive::No) }; }

/// The stack: which open sockets have data, and the generation of the poll sets. Waits behave as
/// `makepad_os_net`'s do. While it is `busy` nothing can be sent, connected or accepted.
struct Stack { sockets: BTreeMap<u32, bool>, generation: u32, recv_ms: i32, busy: bool }
static STACK: Mutex<Stack> = Mutex::new(Stack { sockets: BTreeMap::new(), generation: 0, recv_ms: 0, busy: false });
static CHANGED: Condvar = Condvar::new();
/// Calls of `sock_wait`, and those inside one.
static WAIT_CALLS: AtomicUsize = AtomicUsize::new(0);
static ASLEEP: AtomicUsize = AtomicUsize::new(0);
/// Calls that reached `sock_open`, and `socket` calls refused while the network went.
static OPENED: AtomicUsize = AtomicUsize::new(0);
static REFUSED: AtomicUsize = AtomicUsize::new(0);
/// How often the epolls were told that the network went.
static DOWNS: AtomicUsize = AtomicUsize::new(0);

fn of_now(id: u32) -> SocketId { SocketId { id, provider: provider() } }

fn change(f: impl FnOnce(&mut Stack)) {
    f(&mut STACK.lock().unwrap());
    CHANGED.notify_all();
}

extern "C" fn sock_wait(_: *mut u8, id: u32, _want: i16, timeout_ms: i32) -> i16 {
    WAIT_CALLS.fetch_add(1, Ordering::SeqCst);
    let ready = |s: &Stack| match id >> 31 {
        0 => s.sockets.get(&id).map_or(POLLERR | POLLHUP, |&data| if data { POLLIN } else { 0 }),
        _ => i16::from(s.generation != id & !(1 << 31)),
    };
    let stack = STACK.lock().unwrap();
    ASLEEP.fetch_add(1, Ordering::SeqCst);
    let idle = |s: &mut Stack| ready(s) == 0;
    let stack = if timeout_ms < 0 { CHANGED.wait_while(stack, idle).unwrap() }
        else { CHANGED.wait_timeout_while(stack, Duration::from_millis(timeout_ms as u64), idle).unwrap().0 };
    ASLEEP.fetch_sub(1, Ordering::SeqCst);
    if ready(&stack) & POLLHUP != 0 && OUTLIVE.get() == Outlive::Next { OUTLIVE.set(Outlive::Now); }
    ready(&stack)
}

extern "C" fn sock_close(_: *mut u8, id: u32) -> i32 {
    let mut open = false;
    change(|s| { open = s.sockets.remove(&id).is_some(); s.generation += 1; });
    // Only the table's end closes sockets here. A program that opens one right now must not get
    // the number that just became free.
    if net_sock::socket(2, 1, 0) == -1 { REFUSED.fetch_add(1, Ordering::SeqCst); }
    if open { 0 } else { -EBADF }
}

extern "C" fn sock_set_opt(_: *mut u8, _: u32, opt: u32, _: i64) -> i32 {
    match opt {
        0x105 => STACK.lock().unwrap().recv_ms,
        0x106 => 0,
        0x107 => STACK.lock().unwrap().generation as i32,
        0x108 => { change(|s| s.generation += 1); 0 }
        OPT_TAKE_ERROR => 0,
        _ => panic!("option {opt:#x}"),
    }
}

extern "C" fn sock_recv(_: *mut u8, id: u32, _: *mut u8, _: usize, _: i32, _: *mut u32, _: *mut u16) -> isize {
    match STACK.lock().unwrap().sockets.get(&id) {
        Some(true) => 1,
        Some(false) => -EAGAIN as isize,
        None => -EBADF as isize,
    }
}

/// The lowest free number, as the stack gives out.
extern "C" fn sock_open(_: *mut u8, _: i32, _: i32, _: i32) -> i32 {
    OPENED.fetch_add(1, Ordering::SeqCst);
    let mut id = 0;
    change(|s| {
        id = (0..).find(|id| !s.sockets.contains_key(id)).unwrap();
        s.sockets.insert(id, false);
    });
    id as i32
}
extern "C" fn sock_bind(_: *mut u8, _: u32, _: u32, _: u16) -> i32 { unreachable!() }
extern "C" fn sock_listen(_: *mut u8, _: u32, _: i32) -> i32 { unreachable!() }
fn unless_busy(busy: i32, done: i32) -> i32 { if STACK.lock().unwrap().busy { -busy } else { done } }
extern "C" fn sock_accept(_: *mut u8, _: u32, _: *mut u32, _: *mut u16, _: u32) -> i32 { unless_busy(EAGAIN, 9) }
extern "C" fn sock_connect(_: *mut u8, _: u32, _: u32, _: u16, _: u32) -> i32 { unless_busy(EINPROGRESS, 0) }
extern "C" fn sock_send(_: *mut u8, _: u32, _: *const u8, len: usize, _: i32, _: u32, _: u16) -> isize { unless_busy(EAGAIN, len as i32) as isize }
extern "C" fn sock_shutdown(_: *mut u8, _: u32, _: i32) -> i32 { unreachable!() }
extern "C" fn sock_poll_events(_: *mut u8, id: u32, _: i16) -> i16 {
    STACK.lock().unwrap().sockets.get(&id).map_or(POLLERR | POLLHUP, |&data| if data { POLLIN } else { 0 })
}
extern "C" fn sock_get_addr(_: *mut u8, _: u32, _: u32, _: *mut u32, _: *mut u16) -> i32 { unreachable!() }
extern "C" fn sock_resolve(_: *mut u8, _: *const u8, _: usize, _: *mut [u8; 4], _: usize) -> i32 { unreachable!() }

/// A registered table with `sockets` idle sockets. One at a time: the shim holds one table.
fn network(sockets: u32) -> MutexGuard<'static, ()> {
    static SERIAL: Mutex<()> = Mutex::new(());
    let held = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    start(sockets, false);
    held
}

/// The table, with sockets that all have data or none.
fn start(sockets: u32, data: bool) {
    change(|s| *s = Stack { sockets: (0..sockets).map(|id| (id, data)).collect(), generation: 0, recv_ms: 0, busy: false });
    for count in [&WAIT_CALLS, &OPENED, &REFUSED, &DOWNS] { count.store(0, Ordering::SeqCst); }
    let ops: &'static NetSocketOps = Box::leak(Box::new(NetSocketOps {
        ctx: std::ptr::null_mut(), sock_open, sock_bind, sock_listen, sock_accept, sock_connect, sock_send,
        sock_recv, sock_shutdown, sock_close, sock_poll_events, sock_wait, sock_set_opt, sock_get_addr, sock_resolve,
    }));
    // SAFETY: the table is leaked.
    assert!(unsafe { register_net_ops(ops) });
}

fn until_asleep(count: usize) {
    while ASLEEP.load(Ordering::SeqCst) != count { std::thread::yield_now(); }
}

#[test]
fn an_idle_wait_makes_one_call_and_data_ends_it() {
    let _net = network(2);
    let waiter = std::thread::spawn(|| wait(of_now(1), POLLIN, None));
    until_asleep(1);
    // Longer than any slice a poll would sleep.
    std::thread::sleep(Duration::from_millis(450));
    change(|s| { s.sockets.insert(0, true); });
    assert_eq!((WAIT_CALLS.load(Ordering::SeqCst), waiter.is_finished()), (1, false), "it slept through");
    change(|s| { s.sockets.insert(1, true); });
    assert_eq!(waiter.join().unwrap(), POLLIN);
    unregister_net_ops();
}

#[test]
fn a_deadline_and_a_receive_timeout_are_kept() {
    let _net = network(1);
    let start = Instant::now();
    assert_eq!(wait(of_now(0), POLLIN, Some((pal().monotonic_ns)() + 250_000_000)), 0);
    assert!(start.elapsed() >= Duration::from_millis(250), "{:?}", start.elapsed());
    assert_eq!(wait(of_now(0), POLLIN, Some(0)), 0, "a deadline that is past");
    change(|s| s.recv_ms = 30);
    let start = Instant::now();
    let mut byte = 0u8;
    // SAFETY: one byte, owned here.
    unsafe {
        assert_eq!(net_sock::recv(0, (&raw mut byte).cast(), 1, 0), -1);
        assert!(start.elapsed() >= Duration::from_millis(30));
        assert_eq!(net_sock::send(0, (&raw const byte).cast(), 1, 0), 1, "a send with room does not wait");
    }
    unregister_net_ops();
}

#[test]
fn unregistering_ends_every_wait_at_once() {
    for round in 0..50 {
        // The last four are only ever polled: no call waits on one of them alone.
        let _net = network(12);
        std::thread::scope(|scope| {
            let sockets: Vec<_> = (0..8).map(|id| scope.spawn(move || wait(of_now(id), POLLIN, None))).collect();
            let reads: Vec<_> = (0..4).map(|id| scope.spawn(move || net_sock::recv_from_fd(of_now(id), false, &mut [0], 0))).collect();
            // As `poll` does over several descriptors (file_io.rs): it takes a ticket, scans, and waits
            // for a change, whatever the wait says, until a descriptor is ready.
            let polls: Vec<_> = (8..12).map(|id| scope.spawn(move || loop {
                let ticket = poll_ticket();
                let ready = poll_events(of_now(id), POLLIN);
                if ready != 0 { break ready; }
                wait(ticket, 0, None);
            })).collect();
            // Some rounds meet the calls on their way in.
            if round % 2 == 0 { until_asleep(16); }
            let start = Instant::now();
            unregister_net_ops();
            assert!(start.elapsed() < Duration::from_secs(5));
            for waiter in sockets { assert_eq!(waiter.join().unwrap(), POLLERR | POLLHUP); }
            for read in reads { assert_eq!(read.join().unwrap(), -1); }
            for poll in polls { assert_eq!(poll.join().unwrap(), POLLERR | POLLHUP); }
        });
        assert_eq!(DOWNS.load(Ordering::SeqCst), 1);
        assert_eq!(OPENED.load(Ordering::SeqCst), 0, "a socket was opened while the network went");
        assert!(REFUSED.load(Ordering::SeqCst) > 0 || round % 2 != 0);
        assert_eq!((wait(of_now(0), POLLIN, None), ASLEEP.load(Ordering::SeqCst)), (POLLERR | POLLHUP, 0));
    }
}

#[test]
fn a_socket_is_never_taken_for_one_of_the_next_network() {
    let held = network(2);
    let old = of_now(1);
    assert_eq!(poll_events(old, POLLIN), 0);
    unregister_net_ops();
    drop(held);
    let _net = network(2);
    change(|s| { s.sockets.insert(1, true); });
    // The fake stack opens a socket whenever it closes one.
    on_close(old);
    assert_eq!(OPENED.load(Ordering::SeqCst), 0, "another network's socket was closed");
    assert_eq!((poll_events(old, POLLIN), poll_events(of_now(1), POLLIN)), (POLLERR | POLLHUP, POLLIN));
    on_close(of_now(1));
    assert_eq!(OPENED.load(Ordering::SeqCst), 1);
    unregister_net_ops();
}

/// The next network has sockets with the same ids, with data and room, and counts its poll sets'
/// changes from the start again.
#[test]
fn a_blocked_call_never_goes_on_with_the_next_network() {
    let _net = network(1);
    change(|s| s.busy = true);
    let (old, ticket) = (of_now(0), poll_ticket());
    let addr = [2u8, 0, 0, 80, 127, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0];
    let calls: [(&str, Box<dyn FnOnce() -> isize + Send>); 4] = [
        ("recv", Box::new(move || net_sock::recv_from_fd(old, false, &mut [0], 0))),
        ("send", Box::new(move || net_sock::send_from_fd(old, false, &[0], 0))),
        // SAFETY: no address is asked for.
        ("accept", Box::new(|| unsafe { net_sock::accept4(0, std::ptr::null_mut(), std::ptr::null_mut(), 0) as isize })),
        ("connect", Box::new(move || net_sock::connect(0, addr.as_ptr().cast(), 16) as isize)),
    ];
    let calls = calls.map(|(name, call)| (name, std::thread::spawn(move || {
        OUTLIVE.set(Outlive::Next);
        (call(), ERRNO.get())
    })));
    let waiter = std::thread::spawn(move || wait(old, POLLOUT, None));
    until_asleep(5);
    unregister_net_ops();
    start(1, true);
    for (name, call) in calls { assert_eq!(call.join().unwrap(), (-1, EBADF), "{name}"); }
    assert_eq!(waiter.join().unwrap(), POLLERR | POLLHUP);
    // From before the change, used after it: neither sleeps, nor reaches the network.
    assert_eq!(poll_ticket().id, ticket.id);
    for on in [old, ticket] { assert_eq!(wait(on, POLLIN, None), POLLERR | POLLHUP); }
    assert_eq!(WAIT_CALLS.load(Ordering::SeqCst), 0);
    assert_eq!(wait(of_now(0), POLLIN, None), POLLIN);
    unregister_net_ops();
}
