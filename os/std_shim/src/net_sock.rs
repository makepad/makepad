//! Sockets, served by the network domain.
//!
//! The network stack is a program the JIT compiles (`makepad-net`), running in a domain of its
//! own. At its start it hands the image a table of its socket functions (`NetSocketOps`); from
//! then on the C library's socket calls (`socket`, `connect`, `send`, ...) go to that table.
//! Every function takes the stack itself as its first argument (`ctx`), so the stack finds its
//! state without statics, whichever domain's thread calls it.
//!
//! The stack's functions never block: they answer `-EAGAIN` or `-EINPROGRESS`. A blocking
//! descriptor's call waits here, through `sock_wait`, for what it needs (data, room, a
//! connection), within its `SO_RCVTIMEO` / `SO_SNDTIMEO`, and for as long as it takes without one:
//! an idle socket wakes nobody. `unregister_net_ops` ends the waits (`end_waits`) before it waits for
//! the calls, so it never waits for one that would never end.
//!
//! Addresses cross the table as `ip_be` (the four octets as `sockaddr_in` holds them, read as a
//! native `u32`) and `port` (the port number). Results are a value or a negative errno.
//!
//! Cost: one table call per socket call, plus one wait per time the call has to sleep; data is
//! copied once, between the caller's buffer and the stack's.

pub use crate::fs_store::{recv, send};
use crate::fs_store::{install_socket, socket_id, SocketId, MSG_DONTWAIT};
use crate::sync::{DrainBarrier, DrainGuard};
use crate::syscall::IoVec;
use crate::{fail, fail_long, pal, Lock, EAFNOSUPPORT, EAGAIN, EBADF, EFAULT, EINPROGRESS, EINVAL, ENOPROTOOPT};
use alloc::boxed::Box;
use alloc::vec::Vec;
use core::ffi::{c_char, c_int, c_void};
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, Ordering};

/// The network domain's socket functions. `ctx` is its `NetStack`, passed back in every call.
#[repr(C)]
pub struct NetSocketOps {
    /// Heap-allocated `NetStack` pointer owned by the `makepad-net` domain.
    /// Passed into every callback so cross-domain callers never read the caller's TLS_SLOT_DOMAIN.
    pub ctx: *mut u8,
    pub sock_open: extern "C" fn(ctx: *mut u8, domain: i32, kind: i32, proto: i32) -> i32,
    pub sock_bind: extern "C" fn(ctx: *mut u8, id: u32, ip_be: u32, port: u16) -> i32,
    pub sock_listen: extern "C" fn(ctx: *mut u8, id: u32, backlog: i32) -> i32,
    pub sock_accept: extern "C" fn(ctx: *mut u8, id: u32, out_ip_be: *mut u32, out_port: *mut u16, nonblock: u32) -> i32,
    pub sock_connect: extern "C" fn(ctx: *mut u8, id: u32, ip_be: u32, port: u16, nonblock: u32) -> i32,
    pub sock_send: extern "C" fn(ctx: *mut u8, id: u32, data: *const u8, len: usize, flags: i32, dst_ip_be: u32, dst_port: u16) -> isize,
    pub sock_recv: extern "C" fn(ctx: *mut u8, id: u32, out: *mut u8, len: usize, flags: i32, out_ip_be: *mut u32, out_port: *mut u16) -> isize,
    pub sock_shutdown: extern "C" fn(ctx: *mut u8, id: u32, how: i32) -> i32,
    pub sock_close: extern "C" fn(ctx: *mut u8, id: u32) -> i32,
    pub sock_poll_events: extern "C" fn(ctx: *mut u8, id: u32, want: i16) -> i16,
    pub sock_wait: extern "C" fn(ctx: *mut u8, id: u32, want: i16, timeout_ms: i32) -> i16,
    pub sock_set_opt: extern "C" fn(ctx: *mut u8, id: u32, opt: u32, val: i64) -> i32,
    pub sock_get_addr: extern "C" fn(ctx: *mut u8, id: u32, peer: u32, out_ip_be: *mut u32, out_port: *mut u16) -> i32,
    pub sock_resolve: extern "C" fn(ctx: *mut u8, name: *const u8, name_len: usize, out_ips: *mut [u8; 4], max_ips: usize) -> i32,
}

impl NetSocketOps {
    /// The stack's word that socket `id` became ready for `events`, in the bits of `sock_poll_events`.
    /// It may hold the socket's locks: this wakes the epolls that watch it and calls nothing back.
    pub extern "C" fn notify_ready(id: u32, events: i16) {
        crate::fs_store::socket_ready(id, events);
    }
}

/// `sock_set_opt`: takes the socket's pending error (`SO_ERROR`) and returns it (0: none).
pub const OPT_TAKE_ERROR: u32 = 0x100;
/// `sock_set_opt`: `SO_REUSEADDR`, `val` 0 or 1.
pub const OPT_REUSEADDR: u32 = 0x101;
/// `sock_set_opt`: `SO_BROADCAST`, `val` 0 or 1.
pub const OPT_BROADCAST: u32 = 0x102;
/// `sock_set_opt`: `IP_ADD_MEMBERSHIP`, `val` = IPv4 multicast address as native `u32`.
pub const OPT_ADD_MEMBERSHIP: u32 = 0x103;
// Keep these in sync with makepad_os_net::tcp. Both the resident stack and
// the JIT domain use the same NetSocketOps table.
const OPT_TYPE: u32 = 0x104;
// A negative value reads the socket's timeout in milliseconds. Zero disables it.
const OPT_RCVTIMEO: u32 = 0x105;
const OPT_SNDTIMEO: u32 = 0x106;
const OPT_POLL_GEN: u32 = 0x107;
const OPT_POLL_SIGNAL: u32 = 0x108;
// `SO_SNDBUF` of a TCP socket; a negative value reads it.
const OPT_SNDBUF: u32 = 0x109;
// `SO_RCVBUF` of a UDP socket; a negative value reads it.
const OPT_RCVBUF: u32 = 0x10A;

const AF_INET: c_int = 2;
const SOCK_STREAM: c_int = 1;
const SOCK_DGRAM: c_int = 2;
const SOCK_NONBLOCK: c_int = 0o4000;
const SOL_SOCKET: c_int = 1;
const IPPROTO_IP: c_int = 0;
const IPPROTO_TCP: c_int = 6;
const SO_REUSEADDR: c_int = 2;
const SO_TYPE: c_int = 3;
const SO_ERROR: c_int = 4;
const SO_BROADCAST: c_int = 6;
const SO_SNDBUF: c_int = 7;
const SO_RCVBUF: c_int = 8;
const SO_RCVTIMEO: c_int = 20;
const SO_SNDTIMEO: c_int = 21;
const IP_ADD_MEMBERSHIP: c_int = 35;
const POLLIN: i16 = 1;
const POLLOUT: i16 = 4;
const POLLERR: i16 = 8;
const POLLHUP: i16 = 0x10;
const EAI_NONAME: c_int = -2;
const EAI_AGAIN: c_int = -3;
const EAI_FAMILY: c_int = -6;
const EAI_SERVICE: c_int = -8;
const AI_PASSIVE: c_int = 1;

static NET_OPS: AtomicPtr<NetSocketOps> = AtomicPtr::new(core::ptr::null_mut());
/// Calls into the table that have not returned; closed while no table is registered.
static NET_DRAIN: DrainBarrier = DrainBarrier::new_closed();
/// How many tables went: the number of the one that is or comes next. It moves only while no call
/// is in a table, so whoever holds `Ops` reads the number of that table.
static PROVIDER: AtomicU64 = AtomicU64::new(0);
/// Serializes cold register/unregister lifecycle transitions while keeping `Ops::get()` lock-free.
static NET_LIFECYCLE: Lock<()> = Lock::new(());

/// Calls that sleep in the stack or are about to: the futex `end_waits` sleeps on.
static WAITING: AtomicU32 = AtomicU32::new(0);
/// The highest socket number any call waited on since the table came.
static HIGHEST_WAITED: AtomicU32 = AtomicU32::new(0);
/// The table is going: no call gets it any more (`Ops::get`), and none that has it goes to sleep.
static ENDING: AtomicBool = AtomicBool::new(false);
/// Marks an id that is a ticket of the poll sets.
const POLL_SET: u32 = 1 << 31;

/// A call counted in `WAITING`.
struct Waiting;

impl Waiting {
    /// None: the table is going. Either this sees `ENDING`, or `end_waits` sees the call.
    fn enter(id: u32) -> Option<Waiting> {
        if id & POLL_SET == 0 { HIGHEST_WAITED.fetch_max(id, Ordering::SeqCst); }
        WAITING.fetch_add(1, Ordering::SeqCst);
        let waiting = Waiting;
        (!ENDING.load(Ordering::SeqCst)).then_some(waiting)
    }
}

impl Drop for Waiting {
    fn drop(&mut self) {
        if WAITING.fetch_sub(1, Ordering::SeqCst) == 1 && ENDING.load(Ordering::SeqCst) {
            crate::pthread::futex_wake(WAITING.as_ptr(), u32::MAX);
        }
    }
}

/// Wakes every sleeping call and returns once all are out. The stack goes with the table, and its
/// sockets with it, so they are closed here: that ends a wait whatever it is for. The table is
/// still registered.
fn end_waits(ops: &NetSocketOps) {
    // A call that got the table before `ENDING` can still open a socket under a closed one's
    // number, and a waiter that looks its socket up only then sleeps on that: so it goes round
    // again. No later call opens one.
    const RETRY_NS: i64 = 10_000_000;
    ENDING.store(true, Ordering::SeqCst);
    loop {
        let waiting = WAITING.load(Ordering::SeqCst);
        if waiting == 0 { return; }
        for id in 0..=HIGHEST_WAITED.load(Ordering::SeqCst) {
            (ops.sock_close)(ops.ctx, id);
        }
        (ops.sock_set_opt)(ops.ctx, 0, OPT_POLL_SIGNAL, 0);
        crate::pthread::futex_wait(WAITING.as_ptr(), waiting, RETRY_NS);
    }
}

/// Makes `ops` the socket functions. False when a table is registered already.
///
/// # Safety
/// `ops` and its `ctx` stay valid until `unregister_net_ops` has returned.
pub unsafe fn register_net_ops(ops: *const NetSocketOps) -> bool {
    if ops.is_null() {
        return false;
    }
    let _life = NET_LIFECYCLE.lock();
    if !NET_OPS.load(Ordering::Acquire).is_null() {
        return false;
    }
    // The barrier is closed: no call of the last table is left to raise it.
    HIGHEST_WAITED.store(0, Ordering::Relaxed);
    ENDING.store(false, Ordering::SeqCst);
    NET_OPS.store(ops as *mut NetSocketOps, Ordering::Release);
    NET_DRAIN.reopen();
    true
}

/// Takes the socket functions away and returns once no call is in them: from then on
/// socket calls fail, and the table and its stack may go.
pub fn unregister_net_ops() {
    let _life = NET_LIFECYCLE.lock();
    let ops = NET_OPS.load(Ordering::Acquire);
    if ops.is_null() {
        return;
    }
    // SAFETY: a registered table is valid until this function has returned.
    end_waits(unsafe { &*ops });
    // Sleeps on the barrier's futex until every in-flight `Ops` has dropped.
    NET_DRAIN.close_and_drain();
    NET_OPS.store(core::ptr::null_mut(), Ordering::Release);
    PROVIDER.fetch_add(1, Ordering::SeqCst);
    // Whoever is woken asks `poll_events`, which has no table to ask by now.
    crate::fs_store::sockets_down();
}

/// The table, held for one call.
struct Ops {
    ops: &'static NetSocketOps,
    _drain: DrainGuard<'static>,
}

impl Ops {
    /// None without a table, and from the moment it starts to go: a loop that asks again (`poll`)
    /// sees its sockets fail and ends, and no new socket takes the number of a closed one.
    fn get() -> Option<Ops> {
        let _drain = NET_DRAIN.enter()?;
        if ENDING.load(Ordering::Acquire) {
            return None;
        }
        let ptr = NET_OPS.load(Ordering::Acquire);
        if ptr.is_null() {
            return None;
        }
        Some(Ops { ops: unsafe { &*ptr }, _drain })
    }

    /// The table `socket` was opened in; none once that went, whatever came after it.
    fn of(socket: SocketId) -> Option<Ops> {
        Ops::get().filter(|_| socket.provider == provider())
    }
}

/// The number of the network whose sockets are opened now: another network has another one.
pub(crate) fn provider() -> u64 {
    PROVIDER.load(Ordering::SeqCst)
}

fn socket_option(socket: SocketId, opt: u32, val: i64) -> i32 {
    let Some(ops) = Ops::of(socket) else { return -EBADF };
    (ops.ops.sock_set_opt)(ops.ops.ctx, socket.id, opt, val)
}

/// The last descriptor of `socket` went.
pub(crate) fn on_close(socket: SocketId) {
    if let Some(ops) = Ops::of(socket) {
        (ops.ops.sock_close)(ops.ops.ctx, socket.id);
    }
}

/// What the socket is ready for of `want` (`POLLIN`, `POLLOUT`), plus `POLLERR`/`POLLHUP`: just
/// those when its network went.
pub(crate) fn poll_events(socket: SocketId, want: i16) -> i16 {
    match Ops::of(socket) {
        Some(ops) => (ops.ops.sock_poll_events)(ops.ops.ctx, socket.id, want),
        None => POLLERR | POLLHUP,
    }
}

/// Socket IDs fit in a nonnegative i32. With the high bit set, sock_wait
/// waits for a change since this generation, including one during the scan. The next network
/// counts from the start again, so a ticket names its network as a socket does; one taken
/// without a network is nobody's, and a wait on it returns at once.
pub(crate) fn poll_ticket() -> SocketId {
    let Some(ops) = Ops::get() else { return SocketId { id: POLL_SET, provider: u64::MAX } };
    let generation = (ops.ops.sock_set_opt)(ops.ops.ctx, 0, OPT_POLL_GEN, 0) as u32;
    SocketId { id: generation | POLL_SET, provider: provider() }
}

/// Wakes the `poll`s that sleep on the network's poll sets: a change outside the network
/// (a socket pair's) may make one of their descriptors ready.
pub(crate) fn poll_signal() {
    if let Some(ops) = Ops::get() {
        (ops.ops.sock_set_opt)(ops.ops.ctx, 0, OPT_POLL_SIGNAL, 0);
    }
}

/// Sleep until readiness, a generation change or the end of the table, on a socket or a
/// `poll_ticket`; not at all once its network went. The deadline is absolute so retries cannot
/// extend it.
pub(crate) fn wait(on: SocketId, want: i16, deadline: Option<u64>) -> i16 {
    // Held throughout: the table stays while the call is in it.
    let Some(ops) = Ops::of(on) else { return POLLERR | POLLHUP };
    let Some(_waiting) = Waiting::enter(on.id) else { return POLLERR | POLLHUP };
    loop {
        let timeout = match deadline {
            None => -1,
            Some(deadline) => match deadline.checked_sub((pal().monotonic_ns)()) {
                Some(left) if left > 0 => left.div_ceil(1_000_000).min(i32::MAX as u64) as i32,
                _ => return 0,
            },
        };
        let ready = (ops.ops.sock_wait)(ops.ops.ctx, on.id, want, timeout);
        if ready != 0 {
            return ready;
        }
    }
}

/// Only a blocked call needs its socket's timeout. Keep the same deadline if
/// another reader or writer consumes the readiness before this one retries.
fn wait_for(socket: SocketId, want: i16, deadline: &mut Option<u64>) -> Result<(), i32> {
    if deadline.is_none() {
        let opt = if want & POLLIN != 0 { OPT_RCVTIMEO } else { OPT_SNDTIMEO };
        let ms = socket_option(socket, opt, -1);
        if ms < 0 {
            return Err(-ms);
        }
        if ms > 0 {
            *deadline = Some((pal().monotonic_ns)().saturating_add(ms as u64 * 1_000_000));
        }
    }
    if wait(socket, want, *deadline) == 0 { Err(EAGAIN) } else { Ok(()) }
}

fn sockaddr_in(addr: *const c_void, len: u32) -> Result<(u32, u16), i32> {
    if addr.is_null() {
        return Err(EFAULT);
    }
    if len < 16 {
        return Err(EINVAL);
    }
    let bytes = unsafe { core::slice::from_raw_parts(addr as *const u8, 16) };
    if u16::from_ne_bytes([bytes[0], bytes[1]]) != AF_INET as u16 {
        return Err(EAFNOSUPPORT);
    }
    let port = u16::from_be_bytes([bytes[2], bytes[3]]);
    Ok((u32::from_ne_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]), port))
}

/// Writes a `sockaddr_in` to `addr` (as much as `*len` allows) and its length to `*len`.
unsafe fn put_sockaddr_in(addr: *mut c_void, len: *mut u32, ip_be: u32, port: u16) {
    if addr.is_null() || len.is_null() {
        return;
    }
    let mut bytes = [0u8; 16];
    bytes[..2].copy_from_slice(&(AF_INET as u16).to_ne_bytes());
    bytes[2..4].copy_from_slice(&port.to_be_bytes());
    bytes[4..8].copy_from_slice(&ip_be.to_ne_bytes());
    let n = (*len as usize).min(16);
    core::ptr::copy_nonoverlapping(bytes.as_ptr(), addr as *mut u8, n);
    *len = 16;
}

/// The socket behind `fd`, or `-1` with `errno` set.
macro_rules! sock {
    ($fd:expr, $fail:ident) => {
        match socket_id($fd) {
            Ok(found) => found,
            Err(errno) => return $fail(errno),
        }
    };
}

// ---------------------------------------------------------------------------------------------
// The C library's socket calls
// ---------------------------------------------------------------------------------------------

#[no_mangle]
pub extern "C" fn socket(domain: c_int, kind: c_int, protocol: c_int) -> c_int {
    if domain != AF_INET {
        return fail(EAFNOSUPPORT);
    }
    // SOCK_CLOEXEC means nothing without other processes; SOCK_NONBLOCK is the descriptor's.
    let nonblock = kind & SOCK_NONBLOCK != 0;
    let base = kind & 0xFF;
    if base != SOCK_STREAM && base != SOCK_DGRAM {
        return fail(EINVAL);
    }
    let Some(ops) = Ops::get() else { return fail(EAFNOSUPPORT) };
    let id = (ops.ops.sock_open)(ops.ops.ctx, domain, base, protocol);
    if id < 0 {
        return fail(-id);
    }
    // `ops` is still held: the descriptor takes this table's number.
    install_socket(id as u32, nonblock)
}

#[no_mangle]
pub extern "C" fn bind(fd: c_int, addr: *const c_void, len: u32) -> c_int {
    let (socket, _) = sock!(fd, fail);
    let (ip, port) = match sockaddr_in(addr, len) {
        Ok(found) => found,
        Err(errno) => return fail(errno),
    };
    let Some(ops) = Ops::of(socket) else { return fail(EBADF) };
    status((ops.ops.sock_bind)(ops.ops.ctx, socket.id, ip, port))
}

#[no_mangle]
pub extern "C" fn listen(fd: c_int, backlog: c_int) -> c_int {
    let (socket, _) = sock!(fd, fail);
    // Linux's std asks for -1: the system's own default.
    let backlog = if backlog <= 0 { 128 } else { backlog };
    let Some(ops) = Ops::of(socket) else { return fail(EBADF) };
    status((ops.ops.sock_listen)(ops.ops.ctx, socket.id, backlog))
}

fn status(result: i32) -> c_int {
    if result < 0 {
        fail(-result)
    } else {
        0
    }
}

#[no_mangle]
pub unsafe extern "C" fn accept(fd: c_int, addr: *mut c_void, len: *mut u32) -> c_int {
    accept4(fd, addr, len, 0)
}

#[no_mangle]
pub unsafe extern "C" fn accept4(fd: c_int, addr: *mut c_void, len: *mut u32, flags: c_int) -> c_int {
    let (socket, nonblock) = sock!(fd, fail);
    let mut deadline = None;
    loop {
        let (mut ip, mut port) = (0u32, 0u16);
        let Some(ops) = Ops::of(socket) else { return fail(EBADF) };
        let got = (ops.ops.sock_accept)(ops.ops.ctx, socket.id, &mut ip, &mut port, u32::from(nonblock));
        if got >= 0 {
            // `ops` is still held: the descriptor takes this table's number.
            put_sockaddr_in(addr, len, ip, port);
            return install_socket(got as u32, flags & SOCK_NONBLOCK != 0);
        }
        drop(ops);
        if got != -EAGAIN || nonblock {
            return fail(-got);
        }
        if let Err(errno) = wait_for(socket, POLLIN, &mut deadline) {
            return fail(errno);
        }
    }
}

#[no_mangle]
pub extern "C" fn connect(fd: c_int, addr: *const c_void, len: u32) -> c_int {
    let (socket, nonblock) = sock!(fd, fail);
    let (ip, port) = match sockaddr_in(addr, len) {
        Ok(found) => found,
        Err(errno) => return fail(errno),
    };
    let started = match Ops::of(socket) {
        Some(ops) => (ops.ops.sock_connect)(ops.ops.ctx, socket.id, ip, port, u32::from(nonblock)),
        None => return fail(EBADF),
    };
    if started != -EINPROGRESS || nonblock {
        return status(started);
    }
    // A blocking connect waits for the handshake's end, whichever way it went.
    if let Err(errno) = wait_for(socket, POLLOUT | POLLERR | POLLHUP, &mut None) {
        return fail(if errno == EAGAIN { crate::ETIMEDOUT } else { errno });
    }
    match socket_option(socket, OPT_TAKE_ERROR, 0) {
        0 => 0,
        errno => fail(errno.abs()),
    }
}

#[no_mangle]
pub extern "C" fn shutdown(fd: c_int, how: c_int) -> c_int {
    if let Some(done) = crate::fs_store::local_shutdown(fd, how) {
        return done;
    }
    let (socket, _) = sock!(fd, fail);
    let Some(ops) = Ops::of(socket) else { return fail(EBADF) };
    status((ops.ops.sock_shutdown)(ops.ops.ctx, socket.id, how))
}

/// Sends `data` on `socket` (to `dst` for a datagram), waiting for room when the
/// descriptor blocks. Returns the bytes taken or `-1` with `errno` set.
fn send_to(socket: SocketId, nonblock: bool, data: &[u8], flags: c_int, dst: Option<(u32, u16)>) -> isize {
    let nonblock = nonblock || flags & MSG_DONTWAIT != 0;
    let mut deadline = None;
    let (ip, port) = dst.unwrap_or((0, 0));
    loop {
        let sent = match Ops::of(socket) {
            Some(ops) => (ops.ops.sock_send)(ops.ops.ctx, socket.id, data.as_ptr(), data.len(), flags & !MSG_DONTWAIT, ip, port),
            None => return fail_long(EBADF),
        };
        if sent >= 0 {
            return sent;
        }
        if sent != -(EAGAIN as isize) || nonblock {
            return fail_long(-sent as i32);
        }
        if let Err(errno) = wait_for(socket, POLLOUT, &mut deadline) {
            return fail_long(errno);
        }
    }
}

/// Receives into `out` from `socket`, waiting for data when the descriptor blocks; the
/// sender's address goes to `from`. Returns the bytes read (0: the end of the stream) or `-1`
/// with `errno` set.
fn recv_into(socket: SocketId, nonblock: bool, out: &mut [u8], flags: c_int, from: Option<&mut (u32, u16)>) -> isize {
    let nonblock = nonblock || flags & MSG_DONTWAIT != 0;
    let mut deadline = None;
    let (mut ip, mut port) = (0u32, 0u16);
    loop {
        let got = match Ops::of(socket) {
            Some(ops) => (ops.ops.sock_recv)(ops.ops.ctx, socket.id, out.as_mut_ptr(), out.len(), flags & !MSG_DONTWAIT, &mut ip, &mut port),
            None => return fail_long(EBADF),
        };
        if got >= 0 {
            if let Some(from) = from {
                *from = (ip, port);
            }
            return got;
        }
        if got != -(EAGAIN as isize) || nonblock {
            return fail_long(-got as i32);
        }
        if let Err(errno) = wait_for(socket, POLLIN, &mut deadline) {
            return fail_long(errno);
        }
    }
}

/// `write` on a socket descriptor.
pub(crate) fn send_from_fd(socket: SocketId, nonblock: bool, data: &[u8], flags: c_int) -> isize {
    send_to(socket, nonblock, data, flags, None)
}

/// `read` on a socket descriptor.
pub(crate) fn recv_from_fd(socket: SocketId, nonblock: bool, out: &mut [u8], flags: c_int) -> isize {
    recv_into(socket, nonblock, out, flags, None)
}

#[no_mangle]
pub unsafe extern "C" fn sendto(fd: c_int, data: *const c_void, len: usize, flags: c_int, addr: *const c_void, addr_len: u32) -> isize {
    let (socket, nonblock) = sock!(fd, fail_long);
    if data.is_null() && len != 0 {
        return fail_long(EFAULT);
    }
    let dst = if addr.is_null() {
        None
    } else {
        match sockaddr_in(addr, addr_len) {
            Ok(dst) => Some(dst),
            Err(errno) => return fail_long(errno),
        }
    };
    send_to(socket, nonblock, core::slice::from_raw_parts(data as *const u8, len), flags, dst)
}

#[no_mangle]
pub unsafe extern "C" fn recvfrom(fd: c_int, out: *mut c_void, len: usize, flags: c_int, addr: *mut c_void, addr_len: *mut u32) -> isize {
    let (socket, nonblock) = sock!(fd, fail_long);
    if out.is_null() && len != 0 {
        return fail_long(EFAULT);
    }
    let mut from = (0u32, 0u16);
    let got = recv_into(socket, nonblock, core::slice::from_raw_parts_mut(out as *mut u8, len), flags, Some(&mut from));
    if got >= 0 {
        put_sockaddr_in(addr, addr_len, from.0, from.1);
    }
    got
}

/// glibc's `struct msghdr` on x86-64.
#[repr(C)]
pub struct MsgHdr {
    name: *mut c_void,
    name_len: u32,
    iov: *const IoVec,
    iov_len: usize,
    control: *mut c_void,
    control_len: usize,
    flags: c_int,
}

/// Sends the pieces as one write (one datagram), to `dst` when given.
pub(crate) unsafe fn sendmsg_pieces(fd: c_int, pieces: *const IoVec, count: usize, flags: c_int, dst: Option<(u32, u16)>) -> isize {
    let (socket, nonblock) = sock!(fd, fail_long);
    let mut data = Vec::new();
    for i in 0..count {
        let piece = &*pieces.add(i);
        if piece.len != 0 {
            data.extend_from_slice(core::slice::from_raw_parts(piece.base, piece.len));
        }
    }
    send_to(socket, nonblock, &data, flags, dst)
}

/// Receives once and spreads what came over the pieces; the sender goes to `from`.
pub(crate) unsafe fn recvmsg_pieces(fd: c_int, pieces: *const IoVec, count: usize, flags: c_int) -> isize {
    recvmsg_from(fd, pieces, count, flags, None)
}

unsafe fn recvmsg_from(fd: c_int, pieces: *const IoVec, count: usize, flags: c_int, from: Option<&mut (u32, u16)>) -> isize {
    let (socket, nonblock) = sock!(fd, fail_long);
    let total: usize = (0..count).map(|i| (*pieces.add(i)).len).sum();
    let mut buf = alloc::vec![0u8; total];
    let got = recv_into(socket, nonblock, &mut buf, flags, from);
    if got <= 0 {
        return got;
    }
    let mut at = 0;
    for i in 0..count {
        let piece = &*pieces.add(i);
        let n = piece.len.min(got as usize - at);
        core::ptr::copy_nonoverlapping(buf.as_ptr().add(at), piece.base, n);
        at += n;
        if at == got as usize {
            break;
        }
    }
    got
}

#[no_mangle]
pub unsafe extern "C" fn sendmsg(fd: c_int, message: *const MsgHdr, flags: c_int) -> isize {
    if message.is_null() {
        return fail_long(EFAULT);
    }
    let m = &*message;
    let dst = if m.name.is_null() {
        None
    } else {
        match sockaddr_in(m.name, m.name_len) {
            Ok(dst) => Some(dst),
            Err(errno) => return fail_long(errno),
        }
    };
    sendmsg_pieces(fd, m.iov, m.iov_len, flags, dst)
}

#[no_mangle]
pub unsafe extern "C" fn recvmsg(fd: c_int, message: *mut MsgHdr, flags: c_int) -> isize {
    if message.is_null() {
        return fail_long(EFAULT);
    }
    let m = &mut *message;
    let mut from = (0u32, 0u16);
    let got = recvmsg_from(fd, m.iov, m.iov_len, flags, Some(&mut from));
    if got >= 0 {
        put_sockaddr_in(m.name, &mut m.name_len, from.0, from.1);
        m.control_len = 0;
        m.flags = 0;
    }
    got
}

/// A `struct timeval` as milliseconds (0: no timeout).
unsafe fn timeval_ms(value: *const c_void, len: u32) -> Result<u64, i32> {
    if value.is_null() {
        return Err(EFAULT);
    }
    if len < 16 {
        return Err(EINVAL);
    }
    let words = value as *const i64;
    let (secs, usecs) = (words.read_unaligned(), words.add(1).read_unaligned());
    if secs < 0 || !(0..1_000_000).contains(&usecs) {
        return Err(EINVAL);
    }
    // A timeout below a millisecond is a millisecond, not none.
    Ok((secs as u64).saturating_mul(1000).saturating_add((usecs as u64).div_ceil(1000)))
}

#[no_mangle]
pub unsafe extern "C" fn setsockopt(fd: c_int, level: c_int, name: c_int, value: *const c_void, len: u32) -> c_int {
    let (socket, _) = sock!(fd, fail);
    match (level, name) {
        (SOL_SOCKET, SO_RCVTIMEO | SO_SNDTIMEO) => {
            let ms = match timeval_ms(value, len) {
                Ok(ms) => ms,
                Err(errno) => return fail(errno),
            };
            let opt = if name == SO_RCVTIMEO { OPT_RCVTIMEO } else { OPT_SNDTIMEO };
            status(socket_option(socket, opt, ms.min(i32::MAX as u64) as i64))
        }
        (SOL_SOCKET, SO_REUSEADDR) => {
            if value.is_null() || len < 4 {
                return fail(EINVAL);
            }
            let on = (value as *const c_int).read_unaligned() != 0;
            status(socket_option(socket, OPT_REUSEADDR, i64::from(on)))
        }
        (SOL_SOCKET, SO_BROADCAST) => {
            if value.is_null() || len < 4 {
                return fail(EINVAL);
            }
            let on = (value as *const c_int).read_unaligned() != 0;
            status(socket_option(socket, OPT_BROADCAST, i64::from(on)))
        }
        (IPPROTO_IP, IP_ADD_MEMBERSHIP) => {
            if value.is_null() || len < 8 {
                return fail(EINVAL);
            }
            let group_be = (value as *const u32).read_unaligned();
            status(socket_option(socket, OPT_ADD_MEMBERSHIP, i64::from(group_be)))
        }
        (SOL_SOCKET, SO_SNDBUF | SO_RCVBUF) => {
            if value.is_null() || len < 4 {
                return fail(EINVAL);
            }
            let bytes = (value as *const c_int).read_unaligned();
            let opt = if name == SO_SNDBUF { OPT_SNDBUF } else { OPT_RCVBUF };
            status(socket_option(socket, opt, i64::from(bytes.max(0))))
        }
        // The rest is taken and has no effect here: SO_KEEPALIVE, SO_LINGER,
        // TCP_NODELAY (no Nagle delay), IP_TTL.
        (SOL_SOCKET | IPPROTO_TCP | IPPROTO_IP, _) => 0,
        _ => fail(ENOPROTOOPT),
    }
}

#[no_mangle]
pub unsafe extern "C" fn getsockopt(fd: c_int, level: c_int, name: c_int, value: *mut c_void, len: *mut u32) -> c_int {
    let (socket, _) = sock!(fd, fail);
    if value.is_null() || len.is_null() {
        return fail(EFAULT);
    }
    let int = |v: c_int| -> c_int {
        if *len < 4 {
            return fail(EINVAL);
        }
        (value as *mut c_int).write_unaligned(v);
        *len = 4;
        0
    };
    match (level, name) {
        (SOL_SOCKET, SO_ERROR | SO_TYPE) => {
            let opt = if name == SO_ERROR { OPT_TAKE_ERROR } else { OPT_TYPE };
            let result = socket_option(socket, opt, 0);
            if result < 0 { return fail(-result); }
            int(result)
        }
        (SOL_SOCKET, SO_SNDBUF | SO_RCVBUF) => {
            let bytes = socket_option(socket, if name == SO_SNDBUF { OPT_SNDBUF } else { OPT_RCVBUF }, -1);
            if bytes < 0 { return fail(-bytes); }
            int(bytes)
        }
        (SOL_SOCKET, SO_RCVTIMEO | SO_SNDTIMEO) => {
            if *len < 16 {
                return fail(EINVAL);
            }
            let opt = if name == SO_RCVTIMEO { OPT_RCVTIMEO } else { OPT_SNDTIMEO };
            let ms = socket_option(socket, opt, -1);
            if ms < 0 { return fail(-ms); }
            let words = value as *mut i64;
            words.write_unaligned(i64::from(ms / 1000));
            words.add(1).write_unaligned(i64::from(ms % 1000 * 1000));
            *len = 16;
            0
        }
        (IPPROTO_TCP, 1) => int(1),  // TCP_NODELAY: on, in effect
        (IPPROTO_IP, 2) => int(64),  // IP_TTL
        (SOL_SOCKET | IPPROTO_TCP | IPPROTO_IP, _) => int(0),
        _ => fail(ENOPROTOOPT),
    }
}

unsafe fn get_addr(fd: c_int, peer: u32, addr: *mut c_void, len: *mut u32) -> c_int {
    let (socket, _) = sock!(fd, fail);
    if addr.is_null() || len.is_null() {
        return fail(EFAULT);
    }
    let (mut ip, mut port) = (0u32, 0u16);
    let got = match Ops::of(socket) {
        Some(ops) => (ops.ops.sock_get_addr)(ops.ops.ctx, socket.id, peer, &mut ip, &mut port),
        None => return fail(EBADF),
    };
    if got < 0 {
        return fail(-got);
    }
    put_sockaddr_in(addr, len, ip, port);
    0
}

#[no_mangle]
pub unsafe extern "C" fn getsockname(fd: c_int, addr: *mut c_void, len: *mut u32) -> c_int {
    get_addr(fd, 0, addr, len)
}

/// `ENOTCONN` for a socket with no peer (the network domain says so).
#[no_mangle]
pub unsafe extern "C" fn getpeername(fd: c_int, addr: *mut c_void, len: *mut u32) -> c_int {
    get_addr(fd, 1, addr, len)
}

// ---------------------------------------------------------------------------------------------
// Names
// ---------------------------------------------------------------------------------------------

/// glibc's `struct addrinfo` on x86-64.
#[repr(C)]
pub struct AddrInfo {
    flags: c_int,
    family: c_int,
    socktype: c_int,
    protocol: c_int,
    addr_len: u32,
    addr: *mut c_void,
    canon_name: *mut c_char,
    next: *mut AddrInfo,
}

/// One answer: the entry and the address it points at, freed together.
#[repr(C)]
struct AddrInfoBlock {
    info: AddrInfo,
    addr: [u8; 16],
}

/// A dotted-quad IPv4 address.
fn parse_ipv4(text: &[u8]) -> Option<[u8; 4]> {
    let mut octets = [0u8; 4];
    let mut parts = text.split(|&b| b == b'.');
    for octet in octets.iter_mut() {
        let part = parts.next()?;
        if part.is_empty() || part.len() > 3 || !part.iter().all(u8::is_ascii_digit) {
            return None;
        }
        let value = part.iter().fold(0u32, |v, &d| v * 10 + u32::from(d - b'0'));
        *octet = u8::try_from(value).ok()?;
    }
    parts.next().is_none().then_some(octets)
}

/// Reloads the resolver configuration, which there is none of. (Linux std names it after a
/// failed lookup on a C library older than 2.26; `gnu_get_libc_version` answers 2.39.)
#[no_mangle]
pub extern "C" fn __res_init() -> c_int {
    0
}

/// Resolves numeric IPv4, `localhost`, `.local` mDNS, and recursive DNS names via `NetSocketOps::sock_resolve`.
#[no_mangle]
pub unsafe extern "C" fn getaddrinfo(node: *const c_char, service: *const c_char, hints: *const AddrInfo, res: *mut *mut AddrInfo) -> c_int {
    if res.is_null() || (node.is_null() && service.is_null()) {
        return EAI_NONAME;
    }
    let (hint_flags, hint_family, hint_socktype, hint_protocol) = match hints.as_ref() {
        Some(h) => (h.flags, h.family, h.socktype, h.protocol),
        None => (0, 0, 0, 0),
    };
    if hint_family != 0 && hint_family != AF_INET {
        return EAI_FAMILY;
    }
    let mut resolved = [[0u8; 4]; 16];
    let count: usize = if node.is_null() {
        resolved[0] = if hint_flags & AI_PASSIVE != 0 { [0, 0, 0, 0] } else { [127, 0, 0, 1] };
        1
    } else {
        let name = crate::cstr(node);
        if name.eq_ignore_ascii_case(b"localhost") {
            resolved[0] = [127, 0, 0, 1];
            1
        } else if let Some(octets) = parse_ipv4(name) {
            resolved[0] = octets;
            1
        } else {
            let Some(ops) = Ops::get() else { return EAI_AGAIN };
            let n = (ops.ops.sock_resolve)(ops.ops.ctx, name.as_ptr(), name.len(), resolved.as_mut_ptr(), resolved.len());
            if n <= 0 {
                return if n == -EAGAIN { EAI_AGAIN } else { EAI_NONAME };
            }
            (n as usize).min(resolved.len())
        }
    };
    let port = if service.is_null() {
        0
    } else {
        let text = crate::cstr(service);
        if text.is_empty() || text.len() > 5 || !text.iter().all(u8::is_ascii_digit) {
            return EAI_SERVICE;
        }
        match u16::try_from(text.iter().fold(0u32, |v, &d| v * 10 + u32::from(d - b'0'))) {
            Ok(port) => port,
            Err(_) => return EAI_SERVICE,
        }
    };
    let socktype = if hint_socktype == 0 { SOCK_STREAM } else { hint_socktype };
    let protocol = if hint_protocol != 0 { hint_protocol } else if socktype == SOCK_DGRAM { 17 } else { IPPROTO_TCP };
    let mut head: *mut AddrInfo = core::ptr::null_mut();
    for &octets in resolved[..count].iter().rev() {
        let mut addr = [0u8; 16];
        addr[..2].copy_from_slice(&(AF_INET as u16).to_ne_bytes());
        addr[2..4].copy_from_slice(&port.to_be_bytes());
        addr[4..8].copy_from_slice(&octets);
        let block = Box::into_raw(Box::new(AddrInfoBlock {
            info: AddrInfo { flags: 0, family: AF_INET, socktype, protocol, addr_len: 16, addr: core::ptr::null_mut(), canon_name: core::ptr::null_mut(), next: head },
            addr,
        }));
        (*block).info.addr = (*block).addr.as_mut_ptr() as *mut c_void;
        head = block as *mut AddrInfo;
    }
    *res = head;
    0
}

#[no_mangle]
pub unsafe extern "C" fn freeaddrinfo(mut info: *mut AddrInfo) {
    while !info.is_null() {
        let next = (*info).next;
        drop(Box::from_raw(info as *mut AddrInfoBlock));
        info = next;
    }
}

#[no_mangle]
pub extern "C" fn gai_strerror(code: c_int) -> *const c_char {
    let text: &'static [u8] = match code {
        EAI_NONAME => b"Name or service not known\0",
        EAI_AGAIN => b"Temporary failure in name resolution\0",
        EAI_FAMILY => b"ai_family not supported\0",
        EAI_SERVICE => b"Servname not supported for ai_socktype\0",
        _ => b"Unknown error\0",
    };
    text.as_ptr() as *const c_char
}
