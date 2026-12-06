//! makepad-net as a MakepadOS domain: the store's `/apps/makepad_net/src/main.rs`.
//!
//! The image compiles this file with `tcp.rs`, `crypto.rs` and `tls13.rs` beside it (the same
//! sources the workspace crate `makepad-os-net` tests on the host) and runs `main` in a domain
//! of its own. `main` makes the one `NetStack`, hands the image the table of socket functions
//! below (each takes the stack as `ctx`: no static is touched on a socket call, whichever
//! domain's thread makes it), starts the banner service and then drives the stack: frames from
//! the network device in, timers on time, frames out.
//!
//! Frames out leave in the order the stack made them: whoever takes frames from the stack holds
//! `NetDomain::tx` until they are on the device.
//!
//! Cost: a socket call is the stack's own work plus one device write per frame it made; the
//! driver sleeps in the device's receive call when nothing comes, at most until the next timer
//! (100 ms when none is due sooner).

pub mod crypto;
pub mod tcp;
pub mod tls13;

use std::io::Write;
use std::sync::Mutex;
use tcp::{NetConfig, NetStack, EAGAIN};

extern "C" {
    fn mkp_net_rx_frame(out: *mut u8, cap: usize, timeout_ns: i64) -> i64;
    fn mkp_net_tx_frame(frame: *const u8, len: usize) -> i32;
    fn mkp_net_mac(out: *mut u8) -> i32;
    fn mkp_net_register_ops(ops: *const NetSocketOps) -> i32;
    fn mkp_monotonic_ns() -> u64;
    fn mkp_getrandom(out: *mut u8, len: usize) -> usize;
    fn mkp_domain_should_stop() -> u32;
}

/// The image's table of socket functions (std_shim's `NetSocketOps`, field for field).
#[repr(C)]
pub struct NetSocketOps {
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
}

/// The guest's place on the monitor's link (makepad-kvm's user network).
const LOCAL_IP: [u8; 4] = [10, 0, 2, 15];
const GATEWAY_IP: [u8; 4] = [10, 0, 2, 2];
const GATEWAY_MAC: [u8; 6] = [0x52, 0x54, 0x00, 0x12, 0x34, 0x02];
/// Where the banner service listens: what a connection reads is `tcp::banner()`.
const BANNER_PORT: u16 = 7070;
/// The largest frame the device hands over (an Ethernet frame without its checksum).
const FRAME_CAP: usize = 1514;

/// Everything the domain keeps: the stack, and the lock frames leave under.
pub struct NetDomain {
    stack: NetStack,
    tx: Mutex<Vec<Vec<u8>>>,
}

impl NetDomain {
    /// Puts the frames the stack made on the device, in order.
    fn flush(&self) {
        let mut out = self.tx.lock().unwrap_or_else(|e| e.into_inner());
        self.stack.take_tx(&mut out);
        send_frames(&mut out);
    }
}

/// Writes `frames` to the device and empties the list. A full device queue (`-EAGAIN`) is waited
/// out for a moment; a frame it still refuses then, or refuses for any other reason, is left to
/// TCP's retransmission (and logged).
fn send_frames(frames: &mut Vec<Vec<u8>>) {
    for frame in frames.drain(..) {
        let mut tries = 0u32;
        loop {
            let sent = unsafe { mkp_net_tx_frame(frame.as_ptr(), frame.len()) };
            if sent >= 0 {
                break;
            }
            if sent != -EAGAIN {
                eprintln!("makepad-net: the device refused a frame of {} bytes ({sent}): it waits for retransmission", frame.len());
                break;
            }
            tries += 1;
            if tries > 20 {
                eprintln!("makepad-net: the device's send queue stayed full: a frame of {} bytes waits for retransmission", frame.len());
                break;
            }
            std::thread::sleep(std::time::Duration::from_micros(100));
        }
    }
}

fn now_ms() -> u64 {
    let ns = unsafe { mkp_monotonic_ns() };
    ns / 1_000_000
}

fn domain<'a>(ctx: *mut u8) -> &'a NetDomain {
    unsafe { &*(ctx as *const NetDomain) }
}

extern "C" fn sock_open(ctx: *mut u8, family: i32, kind: i32, proto: i32) -> i32 {
    domain(ctx).stack.open(family, kind, proto)
}

extern "C" fn sock_bind(ctx: *mut u8, id: u32, ip_be: u32, port: u16) -> i32 {
    domain(ctx).stack.bind(id, ip_be, port)
}

extern "C" fn sock_listen(ctx: *mut u8, id: u32, backlog: i32) -> i32 {
    domain(ctx).stack.listen(id, backlog)
}

extern "C" fn sock_accept(ctx: *mut u8, id: u32, out_ip_be: *mut u32, out_port: *mut u16, _nonblock: u32) -> i32 {
    let mut peer = (0, 0);
    let result = domain(ctx).stack.accept(id, &mut peer);
    if result >= 0 {
        unsafe {
            if !out_ip_be.is_null() {
                out_ip_be.write(peer.0);
            }
            if !out_port.is_null() {
                out_port.write(peer.1);
            }
        }
    }
    result
}

extern "C" fn sock_connect(ctx: *mut u8, id: u32, ip_be: u32, port: u16, _nonblock: u32) -> i32 {
    let d = domain(ctx);
    let result = d.stack.connect(id, ip_be, port);
    d.flush();
    result
}

extern "C" fn sock_send(ctx: *mut u8, id: u32, data: *const u8, len: usize, _flags: i32, dst_ip_be: u32, dst_port: u16) -> isize {
    let d = domain(ctx);
    let data = if len == 0 { &[][..] } else { unsafe { std::slice::from_raw_parts(data, len) } };
    let result = d.stack.send(id, data, (dst_port != 0).then_some((dst_ip_be, dst_port)));
    d.flush();
    result
}

extern "C" fn sock_recv(ctx: *mut u8, id: u32, out: *mut u8, len: usize, flags: i32, out_ip_be: *mut u32, out_port: *mut u16) -> isize {
    let d = domain(ctx);
    let out = if len == 0 { &mut [][..] } else { unsafe { std::slice::from_raw_parts_mut(out, len) } };
    let mut from = (0, 0);
    let result = d.stack.recv(id, out, flags, &mut from);
    if result >= 0 {
        unsafe {
            if !out_ip_be.is_null() {
                out_ip_be.write(from.0);
            }
            if !out_port.is_null() {
                out_port.write(from.1);
            }
        }
    }
    d.flush(); // a window update
    result
}

extern "C" fn sock_shutdown(ctx: *mut u8, id: u32, how: i32) -> i32 {
    let d = domain(ctx);
    let result = d.stack.shutdown(id, how);
    d.flush();
    result
}

extern "C" fn sock_close(ctx: *mut u8, id: u32) -> i32 {
    let d = domain(ctx);
    let result = d.stack.close(id);
    d.flush();
    result
}

extern "C" fn sock_poll_events(ctx: *mut u8, id: u32, want: i16) -> i16 {
    domain(ctx).stack.poll_events(id, want)
}

extern "C" fn sock_wait(ctx: *mut u8, id: u32, want: i16, timeout_ms: i32) -> i16 {
    domain(ctx).stack.wait(id, want, timeout_ms)
}

extern "C" fn sock_set_opt(ctx: *mut u8, id: u32, opt: u32, val: i64) -> i32 {
    domain(ctx).stack.set_opt(id, opt, val)
}

extern "C" fn sock_get_addr(ctx: *mut u8, id: u32, peer: u32, out_ip_be: *mut u32, out_port: *mut u16) -> i32 {
    let mut addr = (0, 0);
    let result = domain(ctx).stack.get_addr(id, peer, &mut addr);
    if result >= 0 {
        unsafe {
            if !out_ip_be.is_null() {
                out_ip_be.write(addr.0);
            }
            if !out_port.is_null() {
                out_port.write(addr.1);
            }
        }
    }
    result
}

/// Every connection to the banner port reads `tcp::banner()` and a newline. A live patch of
/// `tcp.rs` changes what the next connection reads.
fn banner_service() {
    let listener = match std::net::TcpListener::bind(("0.0.0.0", BANNER_PORT)) {
        Ok(listener) => listener,
        Err(e) => {
            eprintln!("makepad-net: the banner service cannot listen on {BANNER_PORT}: {e}");
            return;
        }
    };
    for conn in listener.incoming() {
        match conn {
            Ok(mut conn) => {
                let _ = conn.write_all(format!("{}\n", tcp::banner()).as_bytes());
            }
            Err(e) => eprintln!("makepad-net: the banner service's accept failed: {e}"),
        }
    }
}

pub fn main() {
    let mut mac = [0u8; 6];
    if unsafe { mkp_net_mac(mac.as_mut_ptr()) } != 0 {
        eprintln!("makepad-net: the machine has no network device");
        return;
    }
    let mut seed = [0u8; 32];
    if unsafe { mkp_getrandom(seed.as_mut_ptr(), seed.len()) } != seed.len() {
        eprintln!("makepad-net: no random bytes for the stack's sequence numbers");
        return;
    }
    let cfg = NetConfig { local_mac: mac, local_ip: LOCAL_IP, gateway_mac: GATEWAY_MAC, gateway_ip: GATEWAY_IP };
    // The stack lives as long as the image: socket calls may come from any thread at any time.
    let net: &'static NetDomain = Box::leak(Box::new(NetDomain { stack: NetStack::new(cfg, seed), tx: Mutex::new(Vec::new()) }));
    let ops: &'static NetSocketOps = Box::leak(Box::new(NetSocketOps {
        ctx: net as *const NetDomain as *mut u8,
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
    }));
    let registered = unsafe { mkp_net_register_ops(ops) };
    if registered != 0 {
        eprintln!("makepad-net: the image refused the socket table: {registered}");
        return;
    }
    println!("makepad-net: up on {}.{}.{}.{}, mac {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}", LOCAL_IP[0], LOCAL_IP[1], LOCAL_IP[2], LOCAL_IP[3], mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]);
    let _ = std::thread::Builder::new().name("makepad-net-banner".to_string()).spawn(banner_service);

    let mut frame = vec![0u8; FRAME_CAP];
    let mut out = Vec::new();
    while unsafe { mkp_domain_should_stop() } == 0 {
        let wait_ms = {
            let mut tx = net.tx.lock().unwrap_or_else(|e| e.into_inner());
            let wait_ms = net.stack.poll_timers(now_ms(), &mut tx);
            send_frames(&mut tx);
            wait_ms.clamp(1, 100)
        };
        let n = unsafe { mkp_net_rx_frame(frame.as_mut_ptr(), frame.len(), (wait_ms * 1_000_000) as i64) };
        // An error first: a negative count is no length (`as usize` would make it a huge one).
        if n < 0 {
            if n != -4 {
                // Not an interrupted sleep: the device's error. The timers still run.
                std::thread::sleep(std::time::Duration::from_millis(wait_ms));
            }
            continue;
        }
        let n = n as usize;
        if n > frame.len() {
            frame.resize(n.min(65536), 0); // the frame stays queued: once more
            continue;
        }
        if n > 0 {
            let mut tx = net.tx.lock().unwrap_or_else(|e| e.into_inner());
            net.stack.on_rx_frame(&frame[..n], now_ms(), &mut out);
            tx.append(&mut out);
            send_frames(&mut tx);
        }
    }
}
