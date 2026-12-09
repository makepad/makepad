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
//! connection), within its `SO_RCVTIMEO` / `SO_SNDTIMEO`. Waits are slices of at most
//! `WAIT_SLICE_MS`: between two, the table is looked up again, so `unregister_net_ops` never
//! waits for a call that would never end.
//!
//! Addresses cross the table as `ip_be` (the four octets as `sockaddr_in` holds them, read as a
//! native `u32`) and `port` (the port number). Results are a value or a negative errno.
//!
//! Cost: one table call per socket call, plus one wait per time the call has to sleep; data is
//! copied once, between the caller's buffer and the stack's.

use crate::fs_store::{install_socket, socket_id};
use crate::sync::{DrainBarrier, DrainGuard};
use crate::syscall::IoVec;
use crate::{fail, fail_long, pal, Lock, EAFNOSUPPORT, EAGAIN, EBADF, EFAULT, EINPROGRESS, EINVAL, ENOPROTOOPT};
use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use core::ffi::{c_char, c_int, c_void};
use core::sync::atomic::{AtomicPtr, Ordering};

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

/// `sock_set_opt`: takes the socket's pending error (`SO_ERROR`) and returns it (0: none).
pub const OPT_TAKE_ERROR: u32 = 0x100;
/// `sock_set_opt`: `SO_REUSEADDR`, `val` 0 or 1.
pub const OPT_REUSEADDR: u32 = 0x101;
/// `sock_set_opt`: `SO_BROADCAST`, `val` 0 or 1.
pub const OPT_BROADCAST: u32 = 0x102;
/// `sock_set_opt`: `IP_ADD_MEMBERSHIP`, `val` = IPv4 multicast address as native `u32`.
pub const OPT_ADD_MEMBERSHIP: u32 = 0x103;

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
const SO_RCVTIMEO: c_int = 20;
const SO_SNDTIMEO: c_int = 21;
const IP_ADD_MEMBERSHIP: c_int = 35;
const MSG_DONTWAIT: c_int = 0x40;
const POLLIN: i16 = 1;
const POLLOUT: i16 = 4;
const POLLERR: i16 = 8;
const POLLHUP: i16 = 0x10;
const EAI_NONAME: c_int = -2;
const EAI_FAMILY: c_int = -6;
const EAI_SERVICE: c_int = -8;
const AI_PASSIVE: c_int = 1;
/// The longest a wait sleeps before it looks at the table again.
const WAIT_SLICE_MS: i32 = 200;

static NET_OPS: AtomicPtr<NetSocketOps> = AtomicPtr::new(core::ptr::null_mut());
/// Calls into the table that have not returned; closed while no table is registered.
static NET_DRAIN: DrainBarrier = DrainBarrier::new_closed();
/// Serializes cold register/unregister lifecycle transitions while keeping `Ops::get()` lock-free.
static NET_LIFECYCLE: Lock<()> = Lock::new(());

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
    NET_OPS.store(ops as *mut NetSocketOps, Ordering::Release);
    NET_DRAIN.reopen();
    true
}

/// Takes the socket functions away and returns once no call is in them: from then on
/// socket calls fail, and the table and its stack may go.
pub fn unregister_net_ops() {
    let _life = NET_LIFECYCLE.lock();
    if NET_OPS.load(Ordering::Acquire).is_null() {
        return;
    }
    // Sleeps on the barrier's futex until every in-flight `Ops` has dropped.
    NET_DRAIN.close_and_drain();
    NET_OPS.store(core::ptr::null_mut(), Ordering::Release);
}

/// The table, held for one call.
struct Ops {
    ops: &'static NetSocketOps,
    _drain: DrainGuard<'static>,
}

impl Ops {
    fn get() -> Option<Ops> {
        let _drain = NET_DRAIN.enter()?;
        let ptr = NET_OPS.load(Ordering::Acquire);
        if ptr.is_null() {
            return None;
        }
        Some(Ops { ops: unsafe { &*ptr }, _drain })
    }
}

/// What the stack keeps no record of: a socket's timeouts (ms, 0: none) and type.
#[derive(Clone, Copy, Default)]
struct Meta {
    rcv_timeout_ms: u64,
    snd_timeout_ms: u64,
    kind: c_int,
}

static META: Lock<BTreeMap<u32, Meta>> = Lock::new(BTreeMap::new());

fn meta(id: u32) -> Meta {
    META.lock().get(&id).copied().unwrap_or_default()
}

/// The last descriptor of socket `id` went.
pub(crate) fn on_close(id: u32) {
    META.lock().remove(&id);
    if let Some(ops) = Ops::get() {
        (ops.ops.sock_close)(ops.ops.ctx, id);
    }
}

/// What the socket is ready for of `want` (`POLLIN`, `POLLOUT`), plus `POLLERR`/`POLLHUP`.
pub(crate) fn poll_events(id: u32, want: i16) -> i16 {
    match Ops::get() {
        Some(ops) => (ops.ops.sock_poll_events)(ops.ops.ctx, id, want),
        None => POLLERR | POLLHUP,
    }
}

/// Sleeps until the socket is ready for something in `want`, or `timeout_ms` passed (-1:
/// no end), in slices. Returns what it is ready for (0: the time passed).
pub(crate) fn wait(id: u32, want: i16, timeout_ms: i32) -> i16 {
    let deadline = (timeout_ms >= 0).then(|| (pal().monotonic_ns)().saturating_add(timeout_ms as u64 * 1_000_000));
    loop {
        let slice = match deadline {
            None => WAIT_SLICE_MS,
            Some(deadline) => match deadline.checked_sub((pal().monotonic_ns)()) {
                Some(left) => (left.div_ceil(1_000_000) as i32).min(WAIT_SLICE_MS),
                None => 0,
            },
        };
        let ready = match Ops::get() {
            Some(ops) => (ops.ops.sock_wait)(ops.ops.ctx, id, want, slice),
            None => return POLLERR | POLLHUP,
        };
        if ready != 0 || slice == 0 {
            return ready;
        }
    }
}

/// Waits as a blocking call on socket `id` does: within its timeout (`timeout_ms`, 0: none).
/// False when the time is up.
fn wait_for(id: u32, want: i16, timeout_ms: u64) -> bool {
    let timeout = if timeout_ms == 0 { -1 } else { timeout_ms.min(i32::MAX as u64) as i32 };
    wait(id, want, timeout) != 0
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
    drop(ops);
    if id < 0 {
        return fail(-id);
    }
    META.lock().insert(id as u32, Meta { kind: base, ..Meta::default() });
    install_socket(id as u32, nonblock)
}

#[no_mangle]
pub extern "C" fn bind(fd: c_int, addr: *const c_void, len: u32) -> c_int {
    let (id, _) = sock!(fd, fail);
    let (ip, port) = match sockaddr_in(addr, len) {
        Ok(found) => found,
        Err(errno) => return fail(errno),
    };
    let Some(ops) = Ops::get() else { return fail(EBADF) };
    status((ops.ops.sock_bind)(ops.ops.ctx, id, ip, port))
}

#[no_mangle]
pub extern "C" fn listen(fd: c_int, backlog: c_int) -> c_int {
    let (id, _) = sock!(fd, fail);
    // Linux's std asks for -1: the system's own default.
    let backlog = if backlog <= 0 { 128 } else { backlog };
    let Some(ops) = Ops::get() else { return fail(EBADF) };
    status((ops.ops.sock_listen)(ops.ops.ctx, id, backlog))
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
    let (id, nonblock) = sock!(fd, fail);
    let timeout = meta(id).rcv_timeout_ms;
    loop {
        let (mut ip, mut port) = (0u32, 0u16);
        let got = match Ops::get() {
            Some(ops) => (ops.ops.sock_accept)(ops.ops.ctx, id, &mut ip, &mut port, u32::from(nonblock)),
            None => return fail(EBADF),
        };
        if got >= 0 {
            put_sockaddr_in(addr, len, ip, port);
            META.lock().insert(got as u32, Meta { kind: SOCK_STREAM, ..Meta::default() });
            return install_socket(got as u32, flags & SOCK_NONBLOCK != 0);
        }
        if got != -EAGAIN || nonblock || !wait_for(id, POLLIN, timeout) {
            return fail(-got);
        }
    }
}

#[no_mangle]
pub extern "C" fn connect(fd: c_int, addr: *const c_void, len: u32) -> c_int {
    let (id, nonblock) = sock!(fd, fail);
    let (ip, port) = match sockaddr_in(addr, len) {
        Ok(found) => found,
        Err(errno) => return fail(errno),
    };
    let started = match Ops::get() {
        Some(ops) => (ops.ops.sock_connect)(ops.ops.ctx, id, ip, port, u32::from(nonblock)),
        None => return fail(EBADF),
    };
    if started != -EINPROGRESS || nonblock {
        return status(started);
    }
    // A blocking connect waits for the handshake's end, whichever way it went.
    let timeout = meta(id).snd_timeout_ms;
    if !wait_for(id, POLLOUT | POLLERR | POLLHUP, timeout) {
        return fail(crate::ETIMEDOUT);
    }
    match take_error(id) {
        0 => 0,
        errno => fail(errno),
    }
}

/// The socket's pending error, taken (0: none).
fn take_error(id: u32) -> i32 {
    match Ops::get() {
        Some(ops) => (ops.ops.sock_set_opt)(ops.ops.ctx, id, OPT_TAKE_ERROR, 0).max(0),
        None => EBADF,
    }
}

#[no_mangle]
pub extern "C" fn shutdown(fd: c_int, how: c_int) -> c_int {
    let (id, _) = sock!(fd, fail);
    let Some(ops) = Ops::get() else { return fail(EBADF) };
    status((ops.ops.sock_shutdown)(ops.ops.ctx, id, how))
}

/// Sends `data` on socket `id` (to `dst` for a datagram), waiting for room when the
/// descriptor blocks. Returns the bytes taken or `-1` with `errno` set.
fn send_to(id: u32, nonblock: bool, data: &[u8], flags: c_int, dst: Option<(u32, u16)>) -> isize {
    let nonblock = nonblock || flags & MSG_DONTWAIT != 0;
    let timeout = meta(id).snd_timeout_ms;
    let (ip, port) = dst.unwrap_or((0, 0));
    loop {
        let sent = match Ops::get() {
            Some(ops) => (ops.ops.sock_send)(ops.ops.ctx, id, data.as_ptr(), data.len(), flags & !MSG_DONTWAIT, ip, port),
            None => return fail_long(EBADF),
        };
        if sent >= 0 {
            return sent;
        }
        if sent != -(EAGAIN as isize) || nonblock || !wait_for(id, POLLOUT, timeout) {
            return fail_long(-sent as i32);
        }
    }
}

/// Receives into `out` from socket `id`, waiting for data when the descriptor blocks; the
/// sender's address goes to `from`. Returns the bytes read (0: the end of the stream) or `-1`
/// with `errno` set.
fn recv_into(id: u32, nonblock: bool, out: &mut [u8], flags: c_int, from: Option<&mut (u32, u16)>) -> isize {
    let nonblock = nonblock || flags & MSG_DONTWAIT != 0;
    let timeout = meta(id).rcv_timeout_ms;
    let (mut ip, mut port) = (0u32, 0u16);
    loop {
        let got = match Ops::get() {
            Some(ops) => (ops.ops.sock_recv)(ops.ops.ctx, id, out.as_mut_ptr(), out.len(), flags & !MSG_DONTWAIT, &mut ip, &mut port),
            None => return fail_long(EBADF),
        };
        if got >= 0 {
            if let Some(from) = from {
                *from = (ip, port);
            }
            return got;
        }
        if got != -(EAGAIN as isize) || nonblock || !wait_for(id, POLLIN, timeout) {
            return fail_long(-got as i32);
        }
    }
}

/// `write` on a socket descriptor.
pub(crate) fn send_from_fd(id: u32, nonblock: bool, data: &[u8], flags: c_int) -> isize {
    send_to(id, nonblock, data, flags, None)
}

/// `read` on a socket descriptor.
pub(crate) fn recv_from_fd(id: u32, nonblock: bool, out: &mut [u8], flags: c_int) -> isize {
    recv_into(id, nonblock, out, flags, None)
}

#[no_mangle]
pub unsafe extern "C" fn send(fd: c_int, data: *const c_void, len: usize, flags: c_int) -> isize {
    let (id, nonblock) = sock!(fd, fail_long);
    if data.is_null() && len != 0 {
        return fail_long(EFAULT);
    }
    send_to(id, nonblock, core::slice::from_raw_parts(data as *const u8, len), flags, None)
}

#[no_mangle]
pub unsafe extern "C" fn sendto(fd: c_int, data: *const c_void, len: usize, flags: c_int, addr: *const c_void, addr_len: u32) -> isize {
    let (id, nonblock) = sock!(fd, fail_long);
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
    send_to(id, nonblock, core::slice::from_raw_parts(data as *const u8, len), flags, dst)
}

#[no_mangle]
pub unsafe extern "C" fn recv(fd: c_int, out: *mut c_void, len: usize, flags: c_int) -> isize {
    let (id, nonblock) = sock!(fd, fail_long);
    if out.is_null() && len != 0 {
        return fail_long(EFAULT);
    }
    recv_into(id, nonblock, core::slice::from_raw_parts_mut(out as *mut u8, len), flags, None)
}

#[no_mangle]
pub unsafe extern "C" fn recvfrom(fd: c_int, out: *mut c_void, len: usize, flags: c_int, addr: *mut c_void, addr_len: *mut u32) -> isize {
    let (id, nonblock) = sock!(fd, fail_long);
    if out.is_null() && len != 0 {
        return fail_long(EFAULT);
    }
    let mut from = (0u32, 0u16);
    let got = recv_into(id, nonblock, core::slice::from_raw_parts_mut(out as *mut u8, len), flags, Some(&mut from));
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
    let (id, nonblock) = sock!(fd, fail_long);
    let mut data = Vec::new();
    for i in 0..count {
        let piece = &*pieces.add(i);
        if piece.len != 0 {
            data.extend_from_slice(core::slice::from_raw_parts(piece.base, piece.len));
        }
    }
    send_to(id, nonblock, &data, flags, dst)
}

/// Receives once and spreads what came over the pieces; the sender goes to `from`.
pub(crate) unsafe fn recvmsg_pieces(fd: c_int, pieces: *const IoVec, count: usize, flags: c_int) -> isize {
    recvmsg_from(fd, pieces, count, flags, None)
}

unsafe fn recvmsg_from(fd: c_int, pieces: *const IoVec, count: usize, flags: c_int, from: Option<&mut (u32, u16)>) -> isize {
    let (id, nonblock) = sock!(fd, fail_long);
    let total: usize = (0..count).map(|i| (*pieces.add(i)).len).sum();
    let mut buf = alloc::vec![0u8; total];
    let got = recv_into(id, nonblock, &mut buf, flags, from);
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
    let (id, _) = sock!(fd, fail);
    match (level, name) {
        (SOL_SOCKET, SO_RCVTIMEO | SO_SNDTIMEO) => {
            let ms = match timeval_ms(value, len) {
                Ok(ms) => ms,
                Err(errno) => return fail(errno),
            };
            let mut table = META.lock();
            let meta = table.entry(id).or_default();
            if name == SO_RCVTIMEO {
                meta.rcv_timeout_ms = ms;
            } else {
                meta.snd_timeout_ms = ms;
            }
            0
        }
        (SOL_SOCKET, SO_REUSEADDR) => {
            if value.is_null() || len < 4 {
                return fail(EINVAL);
            }
            let on = (value as *const c_int).read_unaligned() != 0;
            let Some(ops) = Ops::get() else { return fail(EBADF) };
            status((ops.ops.sock_set_opt)(ops.ops.ctx, id, OPT_REUSEADDR, i64::from(on)))
        }
        (SOL_SOCKET, SO_BROADCAST) => {
            if value.is_null() || len < 4 {
                return fail(EINVAL);
            }
            let on = (value as *const c_int).read_unaligned() != 0;
            let Some(ops) = Ops::get() else { return fail(EBADF) };
            status((ops.ops.sock_set_opt)(ops.ops.ctx, id, OPT_BROADCAST, i64::from(on)))
        }
        (IPPROTO_IP, IP_ADD_MEMBERSHIP) => {
            if value.is_null() || len < 8 {
                return fail(EINVAL);
            }
            let group_be = (value as *const u32).read_unaligned();
            let Some(ops) = Ops::get() else { return fail(EBADF) };
            status((ops.ops.sock_set_opt)(ops.ops.ctx, id, OPT_ADD_MEMBERSHIP, i64::from(group_be)))
        }
        // The rest is taken and has no effect here: SO_KEEPALIVE, SO_LINGER,
        // buffer sizes, TCP_NODELAY (every segment goes out at once anyway), IP_TTL.
        (SOL_SOCKET | IPPROTO_TCP | IPPROTO_IP, _) => 0,
        _ => fail(ENOPROTOOPT),
    }
}

#[no_mangle]
pub unsafe extern "C" fn getsockopt(fd: c_int, level: c_int, name: c_int, value: *mut c_void, len: *mut u32) -> c_int {
    let (id, _) = sock!(fd, fail);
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
        (SOL_SOCKET, SO_ERROR) => int(take_error(id)),
        (SOL_SOCKET, SO_TYPE) => int(meta(id).kind),
        (SOL_SOCKET, SO_RCVTIMEO | SO_SNDTIMEO) => {
            if *len < 16 {
                return fail(EINVAL);
            }
            let m = meta(id);
            let ms = if name == SO_RCVTIMEO { m.rcv_timeout_ms } else { m.snd_timeout_ms };
            let words = value as *mut i64;
            words.write_unaligned((ms / 1000) as i64);
            words.add(1).write_unaligned((ms % 1000 * 1000) as i64);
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
    let (id, _) = sock!(fd, fail);
    if addr.is_null() || len.is_null() {
        return fail(EFAULT);
    }
    let (mut ip, mut port) = (0u32, 0u16);
    let got = match Ops::get() {
        Some(ops) => (ops.ops.sock_get_addr)(ops.ops.ctx, id, peer, &mut ip, &mut port),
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
            let Some(ops) = Ops::get() else { return EAI_NONAME };
            let n = (ops.ops.sock_resolve)(ops.ops.ctx, name.as_ptr(), name.len(), resolved.as_mut_ptr(), resolved.len());
            if n <= 0 {
                return EAI_NONAME;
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
        EAI_FAMILY => b"ai_family not supported\0",
        EAI_SERVICE => b"Servname not supported for ai_socktype\0",
        _ => b"Unknown error\0",
    };
    text.as_ptr() as *const c_char
}
