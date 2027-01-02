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

extern crate alloc;

pub mod aead_ext;
pub mod crypto;
pub mod dhcp;
pub mod dns;
pub mod hash_ext;
pub mod ml_dsa;
pub mod ml_kem768;
pub mod p384;
pub mod roots;
pub mod roots_bin;
pub mod rsa;
pub mod tcp;
pub mod tls13;
pub mod tls13_verify;
pub mod wireguard;
pub mod x509;

use dhcp::{DhcpClient, DHCP_CLIENT_PORT, DHCP_SERVER_PORT};
use dns::{DnsResolver, MDNS_ADDR, MDNS_PORT};
use std::io::Write;
use std::sync::Mutex;
use tcp::{NetConfig, NetStack, EAGAIN, EINVAL, OPT_ADD_MEMBERSHIP, OPT_BROADCAST};

extern "C" {
    fn mkp_net_rx_frame(out: *mut u8, cap: usize, timeout_ns: i64) -> i64;
    fn mkp_net_tx_frame(frame: *const u8, len: usize) -> i32;
    fn mkp_net_mac(out: *mut u8) -> i32;
    /// The image's epolls hear of the sockets here; it calls nothing back.
    fn mkp_net_notify_ready(id: u32, events: i16);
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
    pub sock_resolve: extern "C" fn(ctx: *mut u8, name: *const u8, name_len: usize, out_ips: *mut [u8; 4], max_ips: usize) -> i32,
}

/// The guest's fallback place on the monitor's link (makepad-kvm's user network).
const LOCAL_IP: [u8; 4] = [10, 0, 2, 15];
const GATEWAY_IP: [u8; 4] = [10, 0, 2, 2];
const GATEWAY_MAC: [u8; 6] = [0x52, 0x54, 0x00, 0x12, 0x34, 0x02];
const DEFAULT_DNS: [[u8; 4]; 2] = [[1, 1, 1, 1], [9, 9, 9, 9]];
const MDNS_HOSTNAME: &str = "makepad.local";
/// Where the banner service listens: what a connection reads is `tcp::banner()`.
const BANNER_PORT: u16 = 7070;
/// The largest frame the device hands over (an Ethernet frame without its checksum).
const FRAME_CAP: usize = 1514;

/// Everything the domain keeps: the stack, the lock frames leave under, DNS resolver, and
/// DHCP-learned NTP servers (hook for Slice 1 SNTP integration).
pub struct NetDomain {
    stack: NetStack,
    tx: Mutex<Vec<Vec<u8>>>,
    resolver: DnsResolver,
    ntp_servers: Mutex<Vec<[u8; 4]>>,
}

impl NetDomain {
    /// Puts the frames the stack made on the device, in order.
    fn flush(&self) {
        let mut out = self.tx.lock().unwrap_or_else(|e| e.into_inner());
        self.stack.take_tx(&mut out);
        send_frames(&mut out);
    }

    /// Returns NTP servers discovered via DHCP option 42 (clean hook for Slice 1 SNTP).
    pub fn dhcp_ntp_servers(&self) -> Vec<[u8; 4]> {
        self.ntp_servers.lock().unwrap_or_else(|e| e.into_inner()).clone()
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

extern "C" fn sock_resolve(
    ctx: *mut u8,
    name: *const u8,
    name_len: usize,
    out_ips: *mut [u8; 4],
    max_ips: usize,
) -> i32 {
    if name.is_null() || name_len == 0 || out_ips.is_null() || max_ips == 0 {
        return -EINVAL;
    }
    let bytes = unsafe { std::slice::from_raw_parts(name, name_len) };
    let Ok(host) = std::str::from_utf8(bytes) else {
        return -EINVAL;
    };
    let d = domain(ctx);
    let mut rnd = [0u8; 2];
    unsafe { mkp_getrandom(rnd.as_mut_ptr(), rnd.len()) };
    let rand_u16 = u16::from_le_bytes(rnd);
    match d.resolver.resolve_a_with_flush(&d.stack, host, now_ms(), rand_u16, || d.flush()) {
        Ok(ips) => {
            let count = ips.len().min(max_ips);
            unsafe {
                std::slice::from_raw_parts_mut(out_ips, count).copy_from_slice(&ips[..count]);
            }
            count as i32
        }
        Err(error) => error.resolve_code(),
    }
}

/// Polls DHCPv4 client timers/responses and answers mDNS queries for `makepad.local`.
fn drive_dhcp_and_mdns(
    net: &NetDomain,
    dhcp: &mut DhcpClient,
    dhcp_sock: Option<u32>,
    mdns_sock: Option<u32>,
    now: u64,
) {
    let mut buf = [0u8; 1500];
    let mut from = (0u32, 0u16);
    if let Some(sock) = dhcp_sock {
        if let Some((dst_ip, pkt)) = dhcp.poll(now) {
            let _ = net.stack.send(sock, &pkt, Some((u32::from_ne_bytes(dst_ip), DHCP_SERVER_PORT)));
        }
        loop {
            let n = net.stack.recv(sock, &mut buf, 0, &mut from);
            if n <= 0 {
                break;
            }
            if let Some(lease) = dhcp.on_packet(&buf[..n as usize], now) {
                let mut cfg = net.stack.config();
                cfg.local_ip = lease.ip;
                if lease.subnet_mask != [0; 4] {
                    cfg.subnet_mask = lease.subnet_mask;
                }
                if lease.router != [0; 4] {
                    if lease.router != cfg.gateway_ip {
                        cfg.gateway_mac = [0; 6];
                    }
                    cfg.gateway_ip = lease.router;
                }
                let dns_list = if lease.dns_count > 0 {
                    &lease.dns[..lease.dns_count]
                } else {
                    &DEFAULT_DNS[..]
                };
                cfg.dns_servers = [dns_list[0], *dns_list.get(1).unwrap_or(&DEFAULT_DNS[1])];
                cfg.ntp_servers = lease.ntp;
                net.stack.reconfigure(cfg);
                net.resolver.set_servers(dns_list);
                if lease.ntp_count > 0 {
                    let ntp_slice = &lease.ntp[..lease.ntp_count];
                    *net.ntp_servers.lock().unwrap_or_else(|e| e.into_inner()) = ntp_slice.to_vec();
                    println!("makepad-net: dhcp option 42 ntp servers={ntp_slice:?}");
                }
                println!(
                    "makepad-net: dhcp bound {}.{}.{}.{} gw {}.{}.{}.{} lease {}s",
                    lease.ip[0], lease.ip[1], lease.ip[2], lease.ip[3],
                    cfg.gateway_ip[0], cfg.gateway_ip[1], cfg.gateway_ip[2], cfg.gateway_ip[3],
                    lease.lease_secs,
                );
            }
        }
    }
    if let Some(sock) = mdns_sock {
        let local_ip = net.stack.config().local_ip;
        loop {
            let n = net.stack.recv(sock, &mut buf, 0, &mut from);
            if n <= 0 {
                break;
            }
            if local_ip != [0; 4] {
                let query = &buf[..n as usize];
                if let Some(resp) = dns::answer_mdns_host_query(MDNS_HOSTNAME, local_ip, 120, query) {
                    let (ip, port) = dns::mdns_reply_to(query, (from.0.to_ne_bytes(), from.1));
                    let _ = net.stack.send(sock, &resp, Some((u32::from_ne_bytes(ip), port)));
                }
            }
        }
    }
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
    let cfg = NetConfig::static_ipv4(mac, LOCAL_IP, GATEWAY_MAC, GATEWAY_IP);
    // The stack lives as long as the image: socket calls may come from any thread at any time.
    let net: &'static NetDomain = Box::leak(Box::new(NetDomain {
        stack: NetStack::new(cfg, seed),
        tx: Mutex::new(Vec::new()),
        resolver: DnsResolver::new(&DEFAULT_DNS),
        ntp_servers: Mutex::new(Vec::new()),
    }));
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
        sock_resolve,
    }));
    // SAFETY: the image's function takes any id and events, and may be called under the stack's locks.
    net.stack.set_ready_hook(|id, events| unsafe { mkp_net_notify_ready(id, events) });
    let registered = unsafe { mkp_net_register_ops(ops) };
    if registered != 0 {
        eprintln!("makepad-net: the image refused the socket table: {registered}");
        return;
    }
    println!("makepad-net: up on {}.{}.{}.{}, mac {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}", LOCAL_IP[0], LOCAL_IP[1], LOCAL_IP[2], LOCAL_IP[3], mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]);
    let _ = std::thread::Builder::new().name("makepad-net-banner".to_string()).spawn(banner_service);

    let xid = u32::from_le_bytes([seed[0], seed[1], seed[2], seed[3]]);
    let mut dhcp = DhcpClient::new(mac, xid);
    let dhcp_sock = {
        let fd = net.stack.open(2, 2, 17);
        if fd >= 0 && net.stack.bind(fd as u32, 0, DHCP_CLIENT_PORT) == 0 {
            let _ = net.stack.set_opt(fd as u32, OPT_BROADCAST, 1);
            Some(fd as u32)
        } else {
            None
        }
    };
    let mdns_sock = {
        let fd = net.stack.open(2, 2, 17);
        if fd >= 0 && net.stack.bind(fd as u32, 0, MDNS_PORT) == 0 {
            let _ = net.stack.set_opt(fd as u32, OPT_ADD_MEMBERSHIP, i64::from(u32::from_ne_bytes(MDNS_ADDR)));
            Some(fd as u32)
        } else {
            None
        }
    };

    let mut frame = vec![0u8; FRAME_CAP];
    let mut out = Vec::new();
    while unsafe { mkp_domain_should_stop() } == 0 {
        let now = now_ms();
        drive_dhcp_and_mdns(net, &mut dhcp, dhcp_sock, mdns_sock, now);
        let wait_ms = {
            let mut tx = net.tx.lock().unwrap_or_else(|e| e.into_inner());
            net.stack.take_tx(&mut tx);
            let wait_ms = net.stack.poll_timers(now, &mut tx);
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
