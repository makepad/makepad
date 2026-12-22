//! In-process MakepadOS TCP/IPv4 + DHCPv4 + DNS + mDNS network service over the kernel's raw
//! Ethernet PAL (`net_rx_frame` / `net_tx_frame` / `net_mac`).
//!
//! Registers `makepad_os_std_shim::NetSocketOps` directly so `std::net` TCP/UDP sockets, DNS
//! resolution (`apps/browser`), and DeskLink (`apps/wm`) are live immediately on boot without
//! waiting for a separate JIT network domain.

use makepad_os_core::abi::{KernelPalTable, CORE_PREF_PREFER_BIG, SCHED_CLASS_INTERACTIVE};
use makepad_os_core::net_proto::ETH_MAX_FRAME;
use makepad_os_core::wall_clock::WALL_ADJ_FLAG_SOURCE_SNTP;
use makepad_os_net::dhcp::{DhcpClient, DHCP_CLIENT_PORT, DHCP_SERVER_PORT};
use makepad_os_net::dns::{DnsResolver, MDNS_ADDR, MDNS_PORT, QTYPE_A};
use makepad_os_net::sntp::{SntpClient, SntpDecision, SNTP_PORT};
use makepad_os_net::tcp::{NetConfig, NetStack, RawTx, EINVAL, OPT_ADD_MEMBERSHIP, OPT_BROADCAST};
use makepad_os_std_shim::{self as shim, NetSocketOps};
use std::sync::{Mutex, OnceLock};

const DEFAULT_DNS: [[u8; 4]; 2] = [[1, 1, 1, 1], [9, 9, 9, 9]];
const DEFAULT_NTP: [[u8; 4]; 3] = [[162, 159, 200, 1], [162, 159, 200, 123], [216, 239, 35, 0]];
const MDNS_HOSTNAME: &str = "makepad.local";
// At most one ARM raw Ethernet ring of retries in userspace.
const TX_RETRY_BYTES: usize = 1 << 20;

static STARTED: OnceLock<Result<bool, String>> = OnceLock::new();

struct HostNet {
    pal: &'static KernelPalTable,
    stack: NetStack,
    tx: Mutex<RawTx>,
    resolver: DnsResolver,
}

impl HostNet {
    fn now_ms(&self) -> u64 {
        (self.pal.monotonic_ns)() / 1_000_000
    }

    fn flush(&self) -> bool {
        // One producer preserves wire order. Contenders leave their frames
        // queued for that producer or the next network service pass.
        let Ok(mut tx) = self.tx.try_lock() else { return false };
        self.stack.flush_tx(&mut tx, TX_RETRY_BYTES, |frame| {
            (self.pal.net_tx_frame)(frame.as_ptr(), frame.len())
        })
    }

    /// Paces TCP to the link the kernel reports, when that changed from `known`.
    fn follow_link(&self, known: &mut u32) {
        let mbps = (self.pal.net_link_mbps)();
        if mbps == *known {
            return;
        }
        *known = mbps;
        self.stack.set_link_speed(mbps);
        if mbps == 0 {
            println!("[host-net] link speed unknown: TCP paced as on 1 GbE");
        } else {
            println!("[host-net] link {mbps} Mb/s paces TCP");
        }
    }

    fn report_incidents(&self, now: u64) {
        let tcp = self.stack.take_tcp_incidents();
        let raw = self.tx.lock().unwrap_or_else(|e| e.into_inner()).take_incidents();
        if tcp != Default::default() || raw != Default::default() {
            println!(
                "[host-net] incident t_ms={} rto={} fast={} retry_wait_ms={} outstanding_bytes={} zero={} reopened={} zero_ms={} probes={} probe_retries={} raw_refused={} raw_wait_ms={} raw_errors={} raw_overflow={}",
                now, tcp.timeouts, tcp.fast_retransmits, tcp.max_retry_wait_ms, tcp.max_outstanding,
                tcp.zero_windows, tcp.reopened, tcp.max_zero_ms, tcp.probes, tcp.probe_retries,
                raw.refused, raw.max_wait_ms, raw.errors, raw.overflow,
            );
        }
    }
}

fn ctx_net<'a>(ctx: *mut u8) -> &'a HostNet {
    // SAFETY: `ctx` is a `&'static HostNet` leaked once in `start()`.
    unsafe { &*(ctx as *const HostNet) }
}

// Each entry changes the shared stack's tables, which outlive the calling domain.
extern "C" fn sock_open(ctx: *mut u8, family: i32, kind: i32, proto: i32) -> i32 {
    let _kept = relax_compiler::zone_alloc::kept();
    ctx_net(ctx).stack.open(family, kind, proto)
}

extern "C" fn sock_bind(ctx: *mut u8, id: u32, ip_be: u32, port: u16) -> i32 {
    let _kept = relax_compiler::zone_alloc::kept();
    ctx_net(ctx).stack.bind(id, ip_be, port)
}

extern "C" fn sock_listen(ctx: *mut u8, id: u32, backlog: i32) -> i32 {
    let _kept = relax_compiler::zone_alloc::kept();
    ctx_net(ctx).stack.listen(id, backlog)
}

extern "C" fn sock_accept(ctx: *mut u8, id: u32, out_ip_be: *mut u32, out_port: *mut u16, _nonblock: u32) -> i32 {
    let _kept = relax_compiler::zone_alloc::kept();
    let mut peer = (0, 0);
    let result = ctx_net(ctx).stack.accept(id, &mut peer);
    if result >= 0 {
        // SAFETY: caller-provided optional output pointers.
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
    let _kept = relax_compiler::zone_alloc::kept();
    let net = ctx_net(ctx);
    net.stack.advance_clock((net.pal.monotonic_ns)());
    let result = net.stack.connect(id, ip_be, port);
    net.flush();
    result
}

extern "C" fn sock_send(
    ctx: *mut u8,
    id: u32,
    data: *const u8,
    len: usize,
    _flags: i32,
    dst_ip_be: u32,
    dst_port: u16,
) -> isize {
    let _kept = relax_compiler::zone_alloc::kept();
    let net = ctx_net(ctx);
    // SAFETY: caller's send buffer of `len` bytes.
    let bytes = if len == 0 { &[][..] } else { unsafe { std::slice::from_raw_parts(data, len) } };
    net.stack.advance_clock((net.pal.monotonic_ns)());
    let result = net.stack.send(id, bytes, (dst_port != 0).then_some((dst_ip_be, dst_port)));
    net.flush();
    // The ARM raw PAL latches this kick even if the worker has yet to
    // sleep. A paced send can arm a deadline without producing any frame.
    #[cfg(target_arch = "aarch64")]
    if result > 0 && dst_port == 0 {
        (net.pal.net_tx_frame)(std::ptr::null(), 0);
    }
    result
}

extern "C" fn sock_recv(
    ctx: *mut u8,
    id: u32,
    out: *mut u8,
    len: usize,
    flags: i32,
    out_ip_be: *mut u32,
    out_port: *mut u16,
) -> isize {
    let _kept = relax_compiler::zone_alloc::kept();
    let net = ctx_net(ctx);
    // SAFETY: caller's receive buffer of `len` bytes.
    let dst = if len == 0 { &mut [][..] } else { unsafe { std::slice::from_raw_parts_mut(out, len) } };
    let mut from = (0, 0);
    net.stack.advance_clock((net.pal.monotonic_ns)());
    let result = net.stack.recv(id, dst, flags, &mut from);
    if result >= 0 {
        // SAFETY: caller-provided optional output pointers.
        unsafe {
            if !out_ip_be.is_null() {
                out_ip_be.write(from.0);
            }
            if !out_port.is_null() {
                out_port.write(from.1);
            }
        }
    }
    net.flush();
    result
}

extern "C" fn sock_shutdown(ctx: *mut u8, id: u32, how: i32) -> i32 {
    let _kept = relax_compiler::zone_alloc::kept();
    let net = ctx_net(ctx);
    net.stack.advance_clock((net.pal.monotonic_ns)());
    let result = net.stack.shutdown(id, how);
    net.flush();
    result
}

extern "C" fn sock_close(ctx: *mut u8, id: u32) -> i32 {
    let _kept = relax_compiler::zone_alloc::kept();
    let net = ctx_net(ctx);
    net.stack.advance_clock((net.pal.monotonic_ns)());
    let result = net.stack.close(id);
    net.flush();
    result
}

extern "C" fn sock_poll_events(ctx: *mut u8, id: u32, want: i16) -> i16 {
    ctx_net(ctx).stack.poll_events(id, want)
}

extern "C" fn sock_wait(ctx: *mut u8, id: u32, want: i16, timeout_ms: i32) -> i16 {
    ctx_net(ctx).stack.wait(id, want, timeout_ms)
}

extern "C" fn sock_set_opt(ctx: *mut u8, id: u32, opt: u32, val: i64) -> i32 {
    let _kept = relax_compiler::zone_alloc::kept();
    ctx_net(ctx).stack.set_opt(id, opt, val)
}

extern "C" fn sock_get_addr(ctx: *mut u8, id: u32, peer: u32, out_ip_be: *mut u32, out_port: *mut u16) -> i32 {
    let mut addr = (0, 0);
    let result = ctx_net(ctx).stack.get_addr(id, peer, &mut addr);
    if result >= 0 {
        // SAFETY: caller-provided optional output pointers.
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
    let _kept = relax_compiler::zone_alloc::kept();
    if name.is_null() || name_len == 0 || out_ips.is_null() || max_ips == 0 {
        return -EINVAL;
    }
    // SAFETY: caller's hostname slice.
    let bytes = unsafe { std::slice::from_raw_parts(name, name_len) };
    let Ok(host) = std::str::from_utf8(bytes) else {
        return -EINVAL;
    };
    let net = ctx_net(ctx);
    let mut rnd = [0u8; 2];
    (net.pal.getrandom)(rnd.as_mut_ptr(), rnd.len());
    let rand_u16 = u16::from_le_bytes(rnd);
    match net.resolver.resolve_a_with_flush(&net.stack, host, net.now_ms(), rand_u16, || { net.flush(); }) {
        Ok(ips) => {
            let count = ips.len().min(max_ips);
            // SAFETY: caller's output slice of `max_ips` IPv4 addresses.
            unsafe {
                std::slice::from_raw_parts_mut(out_ips, count).copy_from_slice(&ips[..count]);
            }
            count as i32
        }
        Err(error) => error.resolve_code(),
    }
}

fn drive_dhcp_mdns_sntp(
    net: &HostNet,
    dhcp: &mut DhcpClient,
    sntp: &mut Option<SntpClient>,
    sntp_synced: &mut bool,
    dhcp_sock: Option<u32>,
    mdns_sock: Option<u32>,
    sntp_sock: Option<u32>,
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
                let mut ntp_ips: Vec<[u8; 4]> = lease.ntp.iter().copied().filter(|&ip| ip != [0; 4]).collect();
                ntp_ips.extend_from_slice(&DEFAULT_NTP);
                *sntp = Some(SntpClient::new(&ntp_ips));
                println!(
                    "[host-net] dhcp bound {}.{}.{}.{} gw {}.{}.{}.{} lease {}s",
                    lease.ip[0], lease.ip[1], lease.ip[2], lease.ip[3],
                    cfg.gateway_ip[0], cfg.gateway_ip[1], cfg.gateway_ip[2], cfg.gateway_ip[3],
                    lease.lease_secs,
                );
            }
        }
    }
    if let (Some(sock), Some(client)) = (sntp_sock, sntp.as_mut()) {
        let mono_ns = (net.pal.monotonic_ns)();
        let utc_ns = (net.pal.wall_clock_ns)();
        for (dst_ip, pkt) in client.poll(mono_ns, utc_ns, || {
            let mut nonce = [0u8; 8];
            (net.pal.getrandom)(nonce.as_mut_ptr(), nonce.len());
            nonce
        }) {
            let _ = net.stack.send(sock, &pkt, Some((u32::from_ne_bytes(dst_ip), SNTP_PORT)));
        }
        loop {
            let n = net.stack.recv(sock, &mut buf, 0, &mut from);
            if n <= 0 {
                break;
            }
            let src_ip = from.0.to_ne_bytes();
            let _ = client.receive(src_ip, from.1, &buf[..n as usize], (net.pal.monotonic_ns)(), (net.pal.wall_clock_ns)());
        }
        if let Some(SntpDecision::Adjust { offset_ns, step_threshold_ns, .. }) = client.decision((net.pal.monotonic_ns)(), *sntp_synced) {
            if (net.pal.wall_clock_adjust)(offset_ns, step_threshold_ns, WALL_ADJ_FLAG_SOURCE_SNTP) == 0 {
                *sntp_synced = true;
                println!(
                    "[host-net] sntp synced wall clock (utc={} offset_ms={})",
                    (net.pal.wall_clock_secs)(),
                    offset_ns / 1_000_000,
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
                if let Some((qname, qtype)) = makepad_os_net::dns::decode_mdns_query(&buf[..n as usize]) {
                    if qname == MDNS_HOSTNAME && qtype == QTYPE_A {
                        if let Ok(resp) = makepad_os_net::dns::encode_mdns_a_response(MDNS_HOSTNAME, local_ip, 120) {
                            let _ = net.stack.send(sock, &resp, Some((u32::from_ne_bytes(MDNS_ADDR), MDNS_PORT)));
                        }
                    }
                }
            }
        }
    }
}

/// Starts the in-process `makepad-os-net` stack if the kernel exposes a live Ethernet NIC.
/// Later calls answer the first call's outcome.
pub fn start(pal: &'static KernelPalTable) -> Result<bool, String> {
    STARTED.get_or_init(|| start_stack(pal)).clone()
}

fn start_stack(pal: &'static KernelPalTable) -> Result<bool, String> {
    let mut mac = [0u8; 6];
    if (pal.net_mac)(mac.as_mut_ptr()) != 0 {
        println!("[host-net] no kernel Ethernet NIC reported; skipping network stack");
        return Ok(false);
    }
    let mut seed = [0u8; 32];
    if (pal.getrandom)(seed.as_mut_ptr(), seed.len()) != seed.len() {
        return Err("host-net: getrandom failed".into());
    }
    // The x86 kernel owns the external address, answering maintenance
    // traffic and translating forwarded frames to this internal address.
    // A second DHCP client would replace it and break incoming TCP. An ARM
    // kernel answers only ARP, ping and UDP 9000 on its maintenance address
    // and passes every other frame here, so this stack leases one itself.
    let translated = cfg!(target_arch = "x86_64");
    let cfg = if translated {
        use makepad_os_core::abi::{NET_GUEST_IP, NET_HOST_IP, NET_HOST_MAC};
        NetConfig::static_ipv4(mac, NET_GUEST_IP, NET_HOST_MAC, NET_HOST_IP)
    } else {
        NetConfig::static_ipv4(mac, [0, 0, 0, 0], [0; 6], [0, 0, 0, 0])
    };
    let net: &'static HostNet = Box::leak(Box::new(HostNet {
        pal,
        stack: NetStack::new(cfg, seed),
        tx: Mutex::new(RawTx::default()),
        resolver: DnsResolver::new(&DEFAULT_DNS),
    }));
    let ops: &'static NetSocketOps = Box::leak(Box::new(NetSocketOps {
        ctx: net as *const HostNet as *mut u8,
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
    // SAFETY: `ops` is leaked `'static` and lives for the lifetime of the resident image.
    if !unsafe { shim::register_net_ops(ops) } {
        return Err("host-net: socket ops already registered".into());
    }
    println!(
        "[host-net] registered std::net stack on mac {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x} ({})",
        mac[0], mac[1], mac[2], mac[3], mac[4], mac[5], if translated { "kernel IPv4" } else { "starting DHCPv4 + mDNS" }
    );

    let xid = u32::from_le_bytes([seed[0], seed[1], seed[2], seed[3]]);
    std::thread::Builder::new()
        .name("makepad-net".into())
        .spawn(move || {
            (pal.thread_set_sched)(SCHED_CLASS_INTERACTIVE, CORE_PREF_PREFER_BIG);
            let mut dhcp = DhcpClient::new(mac, xid);
            let dhcp_sock = if translated { None } else {
                let fd = net.stack.open(2, 2, 17);
                if fd >= 0 && net.stack.bind(fd as u32, 0, DHCP_CLIENT_PORT) == 0 {
                    let _ = net.stack.set_opt(fd as u32, OPT_BROADCAST, 1);
                    Some(fd as u32)
                } else {
                    None
                }
            };
            // Advertising the internal address on the LAN would be incorrect.
            let mdns_sock = if translated { None } else {
                let fd = net.stack.open(2, 2, 17);
                if fd >= 0 && net.stack.bind(fd as u32, 0, MDNS_PORT) == 0 {
                    let _ = net.stack.set_opt(fd as u32, OPT_ADD_MEMBERSHIP, i64::from(u32::from_ne_bytes(MDNS_ADDR)));
                    Some(fd as u32)
                } else {
                    None
                }
            };
            let sntp_sock = {
                let fd = net.stack.open(2, 2, 17);
                if fd >= 0 && net.stack.bind(fd as u32, 0, 0) == 0 {
                    Some(fd as u32)
                } else {
                    None
                }
            };
            let mut sntp: Option<SntpClient> = None;
            let mut sntp_synced = false;
            let mut frame = [0u8; ETH_MAX_FRAME];
            let mut reported_oversize = false;
            let mut last_report = net.now_ms();
            let mut link_mbps = 0;
            net.follow_link(&mut link_mbps);
            let mut next_services = 0;
            let mut wait_ns = 0;
            loop {
                let mut udp = false;
                for i in 0..64 {
                    let timeout = if i == 0 { wait_ns } else { 0 };
                    let n = (pal.net_rx_frame)(frame.as_mut_ptr(), frame.len(), timeout);
                    if n <= 0 {
                        if n < 0 && n != -4 && n != -11 {
                            std::thread::sleep(std::time::Duration::from_millis(1));
                        }
                        break;
                    }
                    let n = n as usize;
                    if n > frame.len() {
                        // A larger request cannot bypass the PAL's copy limit.
                        if !reported_oversize {
                            println!("[host-net] PAL returned RX length {n} above {ETH_MAX_FRAME}");
                            reported_oversize = true;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(1));
                        break;
                    }
                    udp |= n >= 34 && frame[12..14] == [8, 0] && frame[23] == 17;
                    net.stack.receive_frame(&frame[..n], (pal.monotonic_ns)());
                }
                net.stack.finish_rx_batch();
                let now = net.now_ms();
                if udp || now >= next_services {
                    drive_dhcp_mdns_sntp(net, &mut dhcp, &mut sntp, &mut sntp_synced, dhcp_sock, mdns_sock, sntp_sock, now);
                    next_services = now + 50;
                }
                if now.saturating_sub(last_report) >= 1000 {
                    last_report = now;
                    net.report_incidents(now);
                    net.follow_link(&mut link_mbps);
                }
                let start = (pal.monotonic_ns)();
                let next = net.stack.poll_timers_ns(start);
                // Preserve sub-millisecond deadlines, including time spent
                // flushing. Older PALs without TX kicks still need a bound.
                let limit = if net.flush() { 1_000_000 } else { 100_000 };
                wait_ns = next.min(limit).saturating_sub((pal.monotonic_ns)().saturating_sub(start)) as i64;
            }
        })
        .map_err(|e| format!("host-net: spawn failed: {e}"))?;
    Ok(true)
}
