//! The seam between the C library's sockets and the network domain.
//!
//! `makepad-net` is a program the JIT compiles and runs in a domain of its own. It reaches the
//! network device through the `mkp_net_*` functions registered here (the kernel table's own
//! entries, called as they are), and at its start it hands the image its table of socket
//! functions through `mkp_net_register_ops`. It says which sockets became ready through
//! `mkp_net_notify_ready` (`NetStack::set_ready_hook`): without that no `epoll` wakes for them.
//!
//! The C library calls that table from whatever thread makes a socket call: a thread of
//! another domain, or one of the network domain's own. Code of a domain must run in that
//! domain (its statics, its heap), so the table the C library gets is this file's: each entry
//! enters the network domain (`foreign_enter` of the scope taken when the table came, on the
//! network domain's own thread), calls the program's entry, and leaves again. The program's
//! table is copied, so nothing here reads memory the program may change.
//!
//! Cost per socket call: two thread-local stores and, when the calling thread is in another
//! domain, a switch of heap arenas each way (`foreign_enter`'s brief chunk locks); no
//! allocation.

use makepad_os_core::abi::KernelPalTable;
use makepad_os_std_shim::{self as shim, NetSocketOps};
use relax_compiler::domain;
use std::sync::atomic::{AtomicPtr, AtomicU32, Ordering};

const EINVAL: i32 = 22;
const EBUSY: i32 = 16;

/// The network domain's table and the domain to run it in.
struct Bridge {
    scope: u64,
    ops: NetSocketOps,
}

static BRIDGE: AtomicPtr<Bridge> = AtomicPtr::new(std::ptr::null_mut());
/// Counts registrations; `wait_registered` sleeps on it.
static REGISTERED_SEQ: AtomicU32 = AtomicU32::new(0);
static PAL: AtomicPtr<KernelPalTable> = AtomicPtr::new(std::ptr::null_mut());

fn pal() -> &'static KernelPalTable {
    unsafe { &*PAL.load(Ordering::Acquire) }
}

/// Registers the functions the network domain (and any program) finds by name. Before the
/// programs are compiled.
pub fn init(table: &'static KernelPalTable) -> Result<(), String> {
    PAL.store(table as *const KernelPalTable as *mut KernelPalTable, Ordering::Release);
    let symbols: [(&'static str, usize); 10] = [
        ("mkp_net_rx_frame", table.net_rx_frame as *const () as usize),
        ("mkp_net_tx_frame", table.net_tx_frame as *const () as usize),
        ("mkp_net_mac", table.net_mac as *const () as usize),
        ("mkp_monotonic_ns", table.monotonic_ns as *const () as usize),
        ("mkp_getrandom", table.getrandom as *const () as usize),
        ("mkp_wall_clock_secs", table.wall_clock_secs as *const () as usize),
        ("mkp_wall_clock_ns", table.wall_clock_ns as *const () as usize),
        ("mkp_wall_clock_adjust", table.wall_clock_adjust as *const () as usize),
        ("mkp_net_notify_ready", NetSocketOps::notify_ready as *const () as usize),
        ("mkp_net_register_ops", mkp_net_register_ops as *const () as usize),
    ];
    for (name, addr) in symbols {
        if !shim::register_host_symbol(name, addr) {
            return Err(format!("no place left to register the host function {name}"));
        }
    }
    Ok(())
}

/// Whether the network domain has handed over its table; waits up to `timeout_ms` for it.
#[cfg(all(feature = "selftest", target_arch = "x86_64"))]
pub fn wait_registered(timeout_ms: u64) -> bool {
    let pal = pal();
    let deadline = (pal.monotonic_ns)().saturating_add(timeout_ms * 1_000_000);
    loop {
        let seq = REGISTERED_SEQ.load(Ordering::SeqCst);
        if !BRIDGE.load(Ordering::Acquire).is_null() {
            return true;
        }
        let now = (pal.monotonic_ns)();
        if now >= deadline {
            return false;
        }
        (pal.futex_wait)(REGISTERED_SEQ.as_ptr(), seq, (deadline - now) as i64);
    }
}

/// The network domain's start: `ops` is its table, the calling thread is in its domain. 0, or
/// a negative errno (`-EBUSY`: a table is registered already).
extern "C" fn mkp_net_register_ops(ops: *const NetSocketOps) -> i32 {
    // The leaked tables are registered process-wide.
    let _kept = relax_compiler::zone_alloc::kept();
    if ops.is_null() {
        return -EINVAL;
    }
    let scope = domain::foreign_scope();
    if scope == 0 {
        return -EINVAL; // not called from a program's thread
    }
    // The table is copied field by field: the program's memory is read once, here.
    let ops = unsafe { &*ops };
    let copy = NetSocketOps {
        ctx: ops.ctx,
        sock_open: ops.sock_open,
        sock_bind: ops.sock_bind,
        sock_listen: ops.sock_listen,
        sock_accept: ops.sock_accept,
        sock_connect: ops.sock_connect,
        sock_send: ops.sock_send,
        sock_recv: ops.sock_recv,
        sock_shutdown: ops.sock_shutdown,
        sock_close: ops.sock_close,
        sock_poll_events: ops.sock_poll_events,
        sock_wait: ops.sock_wait,
        sock_set_opt: ops.sock_set_opt,
        sock_get_addr: ops.sock_get_addr,
        sock_resolve: ops.sock_resolve,
    };
    let bridge: &'static Bridge = Box::leak(Box::new(Bridge { scope, ops: copy }));
    if BRIDGE.compare_exchange(std::ptr::null_mut(), bridge as *const Bridge as *mut Bridge, Ordering::SeqCst, Ordering::SeqCst).is_err() {
        return -EBUSY;
    }
    let native: &'static NetSocketOps = Box::leak(Box::new(NetSocketOps {
        ctx: bridge as *const Bridge as *mut u8,
        sock_open,
        sock_bind,
        sock_listen,
        sock_accept,
        sock_connect,
        sock_send,
        sock_recv,
        sock_shutdown,
        sock_close,
        sock_poll_events,
        sock_wait,
        sock_set_opt,
        sock_get_addr,
        sock_resolve,
    }));
    if !unsafe { shim::register_net_ops(native) } {
        return -EBUSY;
    }
    REGISTERED_SEQ.fetch_add(1, Ordering::SeqCst);
    (pal().futex_wake)(REGISTERED_SEQ.as_ptr(), u32::MAX);
    0
}

/// Leaves the network domain when dropped: also when the call unwinds.
struct Leave(Option<domain::ForeignSaved>);

impl Drop for Leave {
    fn drop(&mut self) {
        if let Some(saved) = self.0.take() {
            domain::foreign_leave(saved);
        }
    }
}

/// Runs `call` with the network domain's table, inside the network domain.
#[inline(always)]
fn in_net<R>(ctx: *mut u8, call: impl FnOnce(&NetSocketOps) -> R) -> R {
    let bridge = unsafe { &*(ctx as *const Bridge) };
    let _leave = Leave(Some(domain::foreign_enter(bridge.scope)));
    call(&bridge.ops)
}

extern "C" fn sock_open(ctx: *mut u8, family: i32, kind: i32, proto: i32) -> i32 {
    in_net(ctx, |o| (o.sock_open)(o.ctx, family, kind, proto))
}

extern "C" fn sock_bind(ctx: *mut u8, id: u32, ip_be: u32, port: u16) -> i32 {
    in_net(ctx, |o| (o.sock_bind)(o.ctx, id, ip_be, port))
}

extern "C" fn sock_listen(ctx: *mut u8, id: u32, backlog: i32) -> i32 {
    in_net(ctx, |o| (o.sock_listen)(o.ctx, id, backlog))
}

extern "C" fn sock_accept(ctx: *mut u8, id: u32, out_ip_be: *mut u32, out_port: *mut u16, nonblock: u32) -> i32 {
    in_net(ctx, |o| (o.sock_accept)(o.ctx, id, out_ip_be, out_port, nonblock))
}

extern "C" fn sock_connect(ctx: *mut u8, id: u32, ip_be: u32, port: u16, nonblock: u32) -> i32 {
    in_net(ctx, |o| (o.sock_connect)(o.ctx, id, ip_be, port, nonblock))
}

extern "C" fn sock_send(ctx: *mut u8, id: u32, data: *const u8, len: usize, flags: i32, dst_ip_be: u32, dst_port: u16) -> isize {
    in_net(ctx, |o| (o.sock_send)(o.ctx, id, data, len, flags, dst_ip_be, dst_port))
}

extern "C" fn sock_recv(ctx: *mut u8, id: u32, out: *mut u8, len: usize, flags: i32, out_ip_be: *mut u32, out_port: *mut u16) -> isize {
    in_net(ctx, |o| (o.sock_recv)(o.ctx, id, out, len, flags, out_ip_be, out_port))
}

extern "C" fn sock_shutdown(ctx: *mut u8, id: u32, how: i32) -> i32 {
    in_net(ctx, |o| (o.sock_shutdown)(o.ctx, id, how))
}

extern "C" fn sock_close(ctx: *mut u8, id: u32) -> i32 {
    in_net(ctx, |o| (o.sock_close)(o.ctx, id))
}

extern "C" fn sock_poll_events(ctx: *mut u8, id: u32, want: i16) -> i16 {
    in_net(ctx, |o| (o.sock_poll_events)(o.ctx, id, want))
}

extern "C" fn sock_wait(ctx: *mut u8, id: u32, want: i16, timeout_ms: i32) -> i16 {
    in_net(ctx, |o| (o.sock_wait)(o.ctx, id, want, timeout_ms))
}

extern "C" fn sock_set_opt(ctx: *mut u8, id: u32, opt: u32, val: i64) -> i32 {
    in_net(ctx, |o| (o.sock_set_opt)(o.ctx, id, opt, val))
}

extern "C" fn sock_get_addr(ctx: *mut u8, id: u32, peer: u32, out_ip_be: *mut u32, out_port: *mut u16) -> i32 {
    in_net(ctx, |o| (o.sock_get_addr)(o.ctx, id, peer, out_ip_be, out_port))
}

extern "C" fn sock_resolve(ctx: *mut u8, name: *const u8, name_len: usize, out_ips: *mut [u8; 4], max_ips: usize) -> i32 {
    in_net(ctx, |o| (o.sock_resolve)(o.ctx, name, name_len, out_ips, max_ips))
}
