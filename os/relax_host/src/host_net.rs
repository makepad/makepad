//! In-process MakepadOS TCP/IPv4 + DHCPv4 + DNS + mDNS network service over the kernel's raw
//! Ethernet PAL (`net_rx_frame` / `net_tx_frame` / `net_mac`), and beside it over the Wi-Fi radio
//! of `wifi_host`: one stack with two interfaces (`host_net_uplink`).
//!
//! Registers `makepad_os_std_shim::NetSocketOps` directly so `std::net` TCP/UDP sockets, DNS
//! resolution (`apps/browser`), and DeskLink (`apps/wm`) are live immediately on boot without
//! waiting for a separate JIT network domain.

#[path = "host_net_uplink.rs"]
mod uplink;
#[path = "host_net_wait.rs"]
mod wait;

use crate::wifi_host::port::{port, Port};
use uplink::{supervise, Attachment, CardLink, Change, Uplink};
use wait::{dhcp_due_ms, next_timer_ns, NetWait, SntpTimer, NS_PER_MS};
use makepad_os_core::abi::{KernelPalTable, CORE_PREF_PREFER_BIG, SCHED_CLASS_INTERACTIVE};
use makepad_os_core::net_proto::ETH_MAX_FRAME;
use makepad_os_core::wall_clock::WALL_ADJ_FLAG_SOURCE_SNTP;
use makepad_os_net::dhcp::DHCP_SERVER_PORT;
use makepad_os_net::dns::DnsResolver;
use makepad_os_net::sntp::{SntpClient, SntpDecision, SNTP_PORT};
use makepad_os_net::tcp::{IfId, NetConfig, NetStack, RawTx, EINVAL, OPT_POLL_GEN, OPT_POLL_SIGNAL, POLLERR, POLLHUP, POLL_SET};
use makepad_os_std_shim::{self as shim, NetSocketOps};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock, TryLockError};
use std::time::Duration;

/// What a retired app's calls get: its connection ended on this side.
const ECONNABORTED: i32 = 103;
const ENETUNREACH: i32 = 101;
const EAGAIN: i32 = 11;

const DEFAULT_DNS: [[u8; 4]; 2] = [[1, 1, 1, 1], [9, 9, 9, 9]];
const DEFAULT_NTP: [[u8; 4]; 3] = [[162, 159, 200, 1], [162, 159, 200, 123], [216, 239, 35, 0]];
// At most one ARM raw Ethernet ring of retries in userspace.
const TX_RETRY_BYTES: usize = 1 << 20;
/// The shortest time between two reports of incidents.
const REPORT_MS: u64 = 1000;

static STARTED: OnceLock<Result<bool, String>> = OnceLock::new();

/// What an interface has. An Ethernet card without a link carries nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum LinkState {
    /// No card, or no Wi-Fi network.
    Absent,
    Down,
    Up,
}

/// Each interface's state above its IPv4 address, by `IfId`.
static LINKS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// This stack's address on each link that is up, zero while it waits for one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Uplinks {
    pub ethernet: Option<[u8; 4]>,
    pub wifi: Option<[u8; 4]>,
}

/// The links as the worker last saw them. The kernel does not tell when one goes away: asking has
/// the worker look again, for the next answer.
pub fn uplinks() -> Uplinks {
    if let Some(net) = NET.get() {
        if net.now_ms().saturating_sub(net.looked_ms.load(Ordering::Relaxed)) >= LINK_LOOK_MS { net.wake(); }
    }
    let [ethernet, wifi] = IfId::ALL.map(|iface| {
        let (state, ip) = link(iface);
        (state == LinkState::Up).then_some(ip)
    });
    Uplinks { ethernet, wifi }
}

/// Whoever starts the stack's USB watch calls this once then, and after every change of the USB
/// devices: a network card may be among them. Until the first call the stack looks for one itself.
pub fn usb_changed() {
    USB_WATCHED.store(true, Ordering::Release);
    USB_CHANGED.store(true, Ordering::Release);
    if let Some(net) = NET.get() { net.wake(); }
}

static USB_WATCHED: AtomicBool = AtomicBool::new(false);
static USB_CHANGED: AtomicBool = AtomicBool::new(false);
/// The shortest time between two looks at the links.
const LINK_LOOK_MS: u64 = 1000;

fn link(iface: IfId) -> (LinkState, [u8; 4]) {
    let word = LINKS[iface as usize].load(Ordering::Acquire);
    let state = match word >> 32 {
        1 => LinkState::Down,
        2 => LinkState::Up,
        _ => LinkState::Absent,
    };
    (state, (word as u32).to_be_bytes())
}

/// Whether no packet can leave the machine.
fn is_cut_off() -> bool {
    IfId::ALL.into_iter().all(|iface| link(iface).0 == LinkState::Absent)
}

fn name(iface: IfId) -> &'static str {
    match iface {
        IfId::Ethernet => "Ethernet",
        IfId::Wifi => "Wi-Fi",
    }
}

struct HostNet {
    pal: &'static KernelPalTable,
    stack: NetStack,
    /// By `IfId`: a link that takes no frames holds up only its own.
    tx: [Mutex<RawTx>; 2],
    wait: NetWait,
    resolver: DnsResolver,
    /// Whether the kernel has an Ethernet card. Its receive call is then where the worker waits.
    card: AtomicBool,
    wifi: &'static Port,
    worker: OnceLock<std::thread::Thread>,
    /// When the worker last looked at the links.
    looked_ms: AtomicU64,
}

fn card_mac(pal: &KernelPalTable) -> Option<[u8; 6]> {
    let mut mac = [0u8; 6];
    ((pal.net_mac)(mac.as_mut_ptr()) == 0).then_some(mac)
}

fn can_kick(pal: &KernelPalTable, card: bool) -> bool {
    // Older ARM PALs reject the kick. The next empty RX check consumes a successful probe.
    !card || (cfg!(target_arch = "aarch64") && (pal.net_tx_frame)(std::ptr::null(), 0) == 0)
}

impl HostNet {
    fn now_ms(&self) -> u64 {
        (self.pal.monotonic_ns)() / NS_PER_MS
    }

    /// Whether `(ethernet, wifi)` took all of their frames. The radio wakes the worker when it has room again.
    fn flush(&self) -> (bool, bool) {
        let wifi = self.flush_on(IfId::Wifi);
        let eth = self.flush_on(IfId::Ethernet);
        (eth, wifi)
    }

    fn flush_on(&self, iface: IfId) -> bool {
        // One producer preserves wire order. Contenders leave their frames
        // queued for that producer or the next network service pass.
        let mut tx = match self.tx[iface as usize].try_lock() {
            Ok(tx) => tx,
            Err(TryLockError::Poisoned(e)) => e.into_inner(),
            Err(TryLockError::WouldBlock) => return false,
        };
        let state = link(iface).0;
        self.stack.flush_tx_on(iface, &mut tx, TX_RETRY_BYTES, |frame| match (iface, state) {
            (_, LinkState::Absent) => 0,
            (IfId::Wifi, _) => self.wifi.send(frame),
            (IfId::Ethernet, state) => {
                let rc = (self.pal.net_tx_frame)(frame.as_ptr(), frame.len());
                // Nothing makes room in the ring of a card without a link.
                if rc == -EAGAIN && state == LinkState::Down { 0 } else { rc }
            }
        })
    }

    /// Ends the worker's wait, wherever that is.
    fn wake(&self) {
        self.wait.notify(|| {
            if self.card.load(Ordering::Acquire) {
                (self.pal.net_tx_frame)(std::ptr::null(), 0);
            } else if let Some(worker) = self.worker.get() {
                worker.unpark();
            }
        });
    }

    /// Whether a packet to `ip` has no way out.
    fn unreachable(&self, ip_be: u32) -> bool {
        is_cut_off() && !matches!(ip_be.to_ne_bytes()[0], 0 | 127)
    }

    fn publish(&self, iface: IfId, state: LinkState) {
        let ip = u32::from_be_bytes(self.stack.config_on(iface).local_ip);
        LINKS[iface as usize].store((state as u64) << 32 | u64::from(ip), Ordering::Release);
    }

    fn random_u32(&self) -> u32 {
        let mut b = [0; 4];
        (self.pal.getrandom)(b.as_mut_ptr(), b.len());
        u32::from_ne_bytes(b)
    }

    /// App calls can arm earlier timers even without sending a frame. A
    /// contended or refused flush also needs the worker to try again.
    fn flush_app(&self) {
        self.flush();
        self.wake();
    }

    /// Paces TCP to the link's speed, when that changed from `known`.
    fn follow_speed(&self, iface: IfId, known: &mut u32, mbps: u32) {
        if mbps == *known {
            return;
        }
        *known = mbps;
        self.stack.set_link_speed_on(iface, mbps);
        if mbps == 0 {
            println!("[host-net] {}: link speed unknown, TCP paced as on 1 GbE", name(iface));
        } else {
            println!("[host-net] {}: link {mbps} Mb/s paces TCP", name(iface));
        }
    }

    fn report_incidents(&self, now: u64) {
        let tcp = self.stack.take_tcp_incidents();
        if tcp != Default::default() {
            println!(
                "[host-net] incident t_ms={} rto={} fast={} retry_wait_ms={} outstanding_bytes={} zero={} reopened={} zero_ms={} probes={} probe_retries={}",
                now, tcp.timeouts, tcp.fast_retransmits, tcp.max_retry_wait_ms, tcp.max_outstanding,
                tcp.zero_windows, tcp.reopened, tcp.max_zero_ms, tcp.probes, tcp.probe_retries,
            );
        }
        for iface in IfId::ALL {
            let raw = self.tx[iface as usize].lock().unwrap_or_else(|e| e.into_inner()).take_incidents();
            if raw == Default::default() { continue; }
            println!(
                "[host-net] {} incident t_ms={} raw_refused={} raw_wait_ms={} raw_errors={} raw_overflow={}",
                name(iface), now, raw.refused, raw.max_wait_ms, raw.errors, raw.overflow,
            );
        }
    }
}

/// The stack, once it started.
static NET: OnceLock<&'static HostNet> = OnceLock::new();
/// The sockets each app's run opened, by its static block: a retired run's are closed for it.
static OPENED: Mutex<Vec<(u64, u32)>> = Mutex::new(Vec::new());

fn opened() -> std::sync::MutexGuard<'static, Vec<(u64, u32)>> {
    OPENED.lock().unwrap_or_else(|e| e.into_inner())
}

/// Notes `id`, a new socket of the calling thread's app, or an error.
fn note_opened(net: &HostNet, id: i32) -> i32 {
    if id < 0 { return id; }
    if let Some(base) = crate::retired_apps::app_base() { opened().push((base, id as u32)); }
    // Retired while the socket opened: `close_app_sockets` may have missed it.
    if replaced() {
        opened().retain(|&(_, open)| open != id as u32);
        net.stack.advance_clock((net.pal.monotonic_ns)());
        net.stack.close(id as u32);
        net.flush_app();
        return -ECONNABORTED;
    }
    id
}

/// Closes every socket of the retired run whose static block is `base`, so its ports are free
/// for the next run. The run's own calls on them fail from then on.
pub fn close_app_sockets(base: u64) {
    let _kept = relax_compiler::zone_alloc::kept();
    let Some(net) = NET.get() else { return };
    let mut open = opened();
    // Under the lock: a socket this closes cannot come back under its number in between.
    net.stack.advance_clock((net.pal.monotonic_ns)());
    open.retain(|&(owner, id)| {
        if owner == base { net.stack.close(id); }
        owner != base
    });
    drop(open);
    net.flush_app();
}

/// Whether the calling thread's app was replaced: its sockets are closed, and their numbers may be
/// the next run's by now.
fn replaced() -> bool { crate::retired_apps::is_retired() }

fn ctx_net<'a>(ctx: *mut u8) -> &'a HostNet {
    // SAFETY: `ctx` is a `&'static HostNet` leaked once in `start()`.
    unsafe { &*(ctx as *const HostNet) }
}

// Each entry changes the shared stack's tables, which outlive the calling domain.
extern "C" fn sock_open(ctx: *mut u8, family: i32, kind: i32, proto: i32) -> i32 {
    let _kept = relax_compiler::zone_alloc::kept();
    if replaced() { return -ECONNABORTED; }
    let net = ctx_net(ctx);
    note_opened(net, net.stack.open(family, kind, proto))
}

extern "C" fn sock_bind(ctx: *mut u8, id: u32, ip_be: u32, port: u16) -> i32 {
    let _kept = relax_compiler::zone_alloc::kept();
    if replaced() { return -ECONNABORTED; }
    ctx_net(ctx).stack.bind(id, ip_be, port)
}

extern "C" fn sock_listen(ctx: *mut u8, id: u32, backlog: i32) -> i32 {
    let _kept = relax_compiler::zone_alloc::kept();
    if replaced() { return -ECONNABORTED; }
    ctx_net(ctx).stack.listen(id, backlog)
}

extern "C" fn sock_accept(ctx: *mut u8, id: u32, out_ip_be: *mut u32, out_port: *mut u16, _nonblock: u32) -> i32 {
    let _kept = relax_compiler::zone_alloc::kept();
    if replaced() { return -ECONNABORTED; }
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
    note_opened(ctx_net(ctx), result)
}

extern "C" fn sock_connect(ctx: *mut u8, id: u32, ip_be: u32, port: u16, _nonblock: u32) -> i32 {
    let _kept = relax_compiler::zone_alloc::kept();
    if replaced() { return -ECONNABORTED; }
    let net = ctx_net(ctx);
    if net.unreachable(ip_be) { return -ENETUNREACH; }
    net.stack.advance_clock((net.pal.monotonic_ns)());
    let result = net.stack.connect(id, ip_be, port);
    net.flush_app();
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
    if replaced() { return -ECONNABORTED as isize; }
    let net = ctx_net(ctx);
    if dst_port != 0 && net.unreachable(dst_ip_be) { return -ENETUNREACH as isize; }
    // SAFETY: caller's send buffer of `len` bytes.
    let bytes = if len == 0 { &[][..] } else { unsafe { std::slice::from_raw_parts(data, len) } };
    net.stack.advance_clock((net.pal.monotonic_ns)());
    let result = net.stack.send(id, bytes, (dst_port != 0).then_some((dst_ip_be, dst_port)));
    if result >= 0 { net.flush_app(); } // A zero-length UDP datagram still sends a frame.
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
    if replaced() { return -ECONNABORTED as isize; }
    let net = ctx_net(ctx);
    // SAFETY: caller's receive buffer of `len` bytes.
    let dst = if len == 0 { &mut [][..] } else { unsafe { std::slice::from_raw_parts_mut(out, len) } };
    let mut from = (0, 0);
    net.stack.advance_clock((net.pal.monotonic_ns)());
    let result = net.stack.recv_with_window_update(id, dst, flags, &mut from, || net.flush_app());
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
    result
}

extern "C" fn sock_shutdown(ctx: *mut u8, id: u32, how: i32) -> i32 {
    let _kept = relax_compiler::zone_alloc::kept();
    if replaced() { return -ECONNABORTED; }
    let net = ctx_net(ctx);
    net.stack.advance_clock((net.pal.monotonic_ns)());
    let result = net.stack.shutdown(id, how);
    net.flush_app();
    result
}

extern "C" fn sock_close(ctx: *mut u8, id: u32) -> i32 {
    let _kept = relax_compiler::zone_alloc::kept();
    let net = ctx_net(ctx);
    net.stack.advance_clock((net.pal.monotonic_ns)());
    // Closed for a retired run already: the number may be another socket's by now.
    {
        let mut open = opened();
        if replaced() { return 0; }
        if let Some(at) = open.iter().position(|&(_, open)| open == id) { open.swap_remove(at); }
    }
    let result = net.stack.close(id);
    net.flush_app();
    result
}

extern "C" fn sock_poll_events(ctx: *mut u8, id: u32, want: i16) -> i16 {
    if replaced() { return POLLERR | POLLHUP; }
    ctx_net(ctx).stack.poll_events(id, want)
}

extern "C" fn sock_wait(ctx: *mut u8, id: u32, want: i16, timeout_ms: i32) -> i16 {
    // A wait for any change names no socket.
    if id & POLL_SET == 0 && replaced() { return POLLERR | POLLHUP; }
    ctx_net(ctx).stack.wait(id, want, timeout_ms)
}

extern "C" fn sock_set_opt(ctx: *mut u8, id: u32, opt: u32, val: i64) -> i32 {
    let _kept = relax_compiler::zone_alloc::kept();
    if !matches!(opt, OPT_POLL_GEN | OPT_POLL_SIGNAL) && replaced() { return -ECONNABORTED; }
    ctx_net(ctx).stack.set_opt(id, opt, val)
}

extern "C" fn sock_get_addr(ctx: *mut u8, id: u32, peer: u32, out_ip_be: *mut u32, out_port: *mut u16) -> i32 {
    if replaced() { return -ECONNABORTED; }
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
    // Nobody to ask, now: the shim answered addresses and `localhost` before this.
    if is_cut_off() { return -EAGAIN; }
    let rand_u16 = net.random_u32() as u16;
    let now = (net.pal.monotonic_ns)();
    net.stack.advance_clock(now);
    let mut queried = false;
    let result = net.resolver.resolve_a_with_flush(&net.stack, host, now / NS_PER_MS, rand_u16, || {
        queried = true;
        net.flush_app();
    });
    // TCP fallback closes its socket after the last send callback.
    if queried { net.flush_app(); }
    match result {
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

/// The name this machine answers to on its link: its host name, or one made of the card's address.
fn mdns_name(mac: [u8; 6]) -> String {
    let name = std::fs::read_to_string("/etc/hostname").unwrap_or_default();
    makepad_os_net::dns::local_hostname(&name).unwrap_or_else(|| makepad_os_net::dns::device_local_hostname("makepad", mac))
}

/// The turn of one interface's DHCP client.
fn drive_dhcp(net: &HostNet, attachment: &mut Attachment, now: u64) {
    let iface = attachment.iface();
    let mut buf = [0u8; 1500];
    let mut from = (0u32, 0u16);
    if let Some((sock, dhcp)) = &mut attachment.dhcp {
        let sock = *sock;
        if let Some((dst_ip, pkt)) = dhcp.poll(now) {
            let _ = net.stack.send(sock, &pkt, Some((u32::from_ne_bytes(dst_ip), DHCP_SERVER_PORT)));
        }
        loop {
            let n = net.stack.recv(sock, &mut buf, 0, &mut from);
            if n <= 0 {
                break;
            }
            if let Some(lease) = dhcp.on_packet(&buf[..n as usize], now) {
                let mut cfg = net.stack.config_on(iface);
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
                net.stack.reconfigure_on(iface, cfg);
                println!(
                    "[host-net] {}: dhcp bound {}.{}.{}.{} gw {}.{}.{}.{} lease {}s",
                    name(iface),
                    lease.ip[0], lease.ip[1], lease.ip[2], lease.ip[3],
                    cfg.gateway_ip[0], cfg.gateway_ip[1], cfg.gateway_ip[2], cfg.gateway_ip[3],
                    lease.lease_secs,
                );
            }
        }
    }
    if attachment.drop_ended_lease(&net.stack) {
        println!("[host-net] {}: the lease ended, no address until a server gives one", name(iface));
    }
}

/// Whether SNTP requests went out, and whether their exchange gave an answer.
fn drive_sntp(net: &HostNet, sntp: &mut Option<SntpClient>, sntp_synced: &mut bool, sntp_sock: Option<u32>) -> (bool, bool) {
    let (mut sent, mut decided) = (false, false);
    let mut buf = [0u8; 1500];
    let mut from = (0u32, 0u16);
    if let (Some(sock), Some(client)) = (sntp_sock, sntp.as_mut()) {
        let mono_ns = (net.pal.monotonic_ns)();
        let utc_ns = (net.pal.wall_clock_ns)();
        for (dst_ip, pkt) in client.poll(mono_ns, utc_ns, || {
            let mut nonce = [0u8; 8];
            (net.pal.getrandom)(nonce.as_mut_ptr(), nonce.len());
            nonce
        }) {
            sent = true;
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
            decided = true;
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
    (sent, decided)
}

/// Answers for this machine's name on one interface, with the address it has there.
fn answer_mdns(net: &HostNet, attachment: &Attachment) {
    let mut buf = [0u8; 1500];
    let mut from = (0u32, 0u16);
    if let Some(sock) = attachment.mdns {
        let config = net.stack.config_on(attachment.iface());
        let (local_ip, mac) = (config.local_ip, config.local_mac);
        loop {
            let n = net.stack.recv(sock, &mut buf, 0, &mut from);
            if n <= 0 {
                break;
            }
            if local_ip != [0; 4] {
                let query = &buf[..n as usize];
                if let Some(resp) = makepad_os_net::dns::answer_mdns_host_query(&mdns_name(mac), local_ip, 120, query) {
                    let (ip, port) = makepad_os_net::dns::mdns_reply_to(query, (from.0.to_ne_bytes(), from.1));
                    let _ = net.stack.send(sock, &resp, Some((u32::from_ne_bytes(ip), port)));
                }
            }
        }
    }
}

/// The DNS servers and the time servers to ask, in this order: those of the link unbound packets
/// leave by, then the other's. A translated card has the kernel's clock and no servers of its own.
fn servers(net: &HostNet, attachments: &[Attachment; 2]) -> (Vec<[u8; 4]>, Vec<[u8; 4]>) {
    let first = net.stack.default_iface();
    let (mut dns, mut ntp) = (Vec::new(), Vec::new());
    let mut ordered: [_; 2] = std::array::from_fn(|i| &attachments[i]);
    ordered.sort_by_key(|a| a.iface() != first);
    for a in ordered.into_iter().filter(|a| net.stack.is_configured(a.iface())) {
        let lease = a.lease();
        match lease {
            Some(lease) if lease.dns_count > 0 => dns.extend(&lease.dns[..lease.dns_count]),
            _ => dns.extend(DEFAULT_DNS),
        }
        ntp.extend(lease.iter().flat_map(|lease| lease.ntp).filter(|&ip| ip != [0; 4]));
    }
    if dns.is_empty() { dns.extend(DEFAULT_DNS); }
    if attachments[first as usize].lease().is_some() { ntp.extend(DEFAULT_NTP); } else { ntp.clear(); }
    for list in [&mut dns, &mut ntp] {
        let mut seen = Vec::new();
        list.retain(|&ip| !seen.contains(&ip) && { seen.push(ip); true });
    }
    (dns, ntp)
}

/// Starts the in-process `makepad-os-net` stack over the kernel's Ethernet card and Wi-Fi.
/// Without either the stack runs too: a network may come later.
/// Later calls answer the first call's outcome.
pub fn start(pal: &'static KernelPalTable) -> Result<bool, String> {
    STARTED.get_or_init(|| start_stack(pal)).clone()
}

fn start_stack(pal: &'static KernelPalTable) -> Result<bool, String> {
    let card = card_mac(pal);
    let mut seed = [0u8; 32];
    if (pal.getrandom)(seed.as_mut_ptr(), seed.len()) != seed.len() {
        return Err("host-net: getrandom failed".into());
    }
    let net: &'static HostNet = Box::leak(Box::new(HostNet {
        pal,
        stack: NetStack::new(NetConfig::static_ipv4([0; 6], [0; 4], [0; 6], [0; 4]), seed),
        tx: Default::default(),
        wait: NetWait::new(can_kick(pal, card.is_some())),
        resolver: DnsResolver::new(&DEFAULT_DNS),
        card: AtomicBool::new(card.is_some()),
        wifi: port(),
        worker: OnceLock::new(),
        looked_ms: AtomicU64::new(0),
    }));
    let mut worker = Worker {
        net,
        attachments: Attachment::both(),
        card_link: CardLink::new(net.now_ms()),
        card,
        wifi_rx: net.wifi.stack_end().ok_or("host-net: the Wi-Fi port has another user")?,
        link_mbps: [0; 2],
        ethernet_ending: false,
        ntp_servers: Vec::new(),
        sntp: None,
        sntp_timer: SntpTimer::default(),
        sntp_sock: None,
        sntp_synced: false,
        services_ms: 0,
    };
    // Before the first socket call: a connection of the first app finds its uplink.
    worker.follow_links();
    let _ = NET.set(net);
    net.wifi.on_stack_work(|| if let Some(net) = NET.get() { net.wake(); });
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
    net.stack.set_ready_hook(|id, events| NetSocketOps::notify_ready(id, events));
    // SAFETY: `ops` is leaked `'static` and lives for the lifetime of the resident image.
    if !unsafe { shim::register_net_ops(ops) } {
        return Err("host-net: socket ops already registered".into());
    }
    match card {
        Some(mac) => println!(
            "[host-net] registered std::net stack on mac {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x} ({})",
            mac[0], mac[1], mac[2], mac[3], mac[4], mac[5],
            if worker.attachments[0].is_translated() { "kernel IPv4" } else { "starting DHCPv4 + mDNS" }
        ),
        None => println!("[host-net] registered std::net stack without an Ethernet card"),
    }
    std::thread::Builder::new()
        .name("makepad-net".into())
        .spawn(move || worker.run())
        .map_err(|e| format!("host-net: spawn failed: {e}"))?;
    Ok(true)
}

/// The one thread that receives, runs the timers and follows the links.
struct Worker {
    net: &'static HostNet,
    /// By `IfId`.
    attachments: [Attachment; 2],
    card_link: CardLink,
    card: Option<[u8; 6]>,
    wifi_rx: std::sync::mpsc::Receiver<Vec<u8>>,
    link_mbps: [u32; 2],
    /// The card lost its link, and may get it back before that counts.
    ethernet_ending: bool,
    /// What `sntp` asks, empty without a client.
    ntp_servers: Vec<[u8; 4]>,
    sntp: Option<SntpClient>,
    sntp_timer: SntpTimer,
    sntp_sock: Option<u32>,
    sntp_synced: bool,
    /// When the DHCP and SNTP clients want their next turn, `u64::MAX` for never.
    services_ms: u64,
}

impl Worker {
    /// Looks at both links, and has each interface follow its own.
    fn follow_links(&mut self) {
        let (net, pal) = (self.net, self.net.pal);
        if self.card.is_none() {
            // A USB card may come late.
            self.card = card_mac(pal);
            if self.card.is_some() {
                net.wait.set_can_kick(can_kick(pal, true));
                net.card.store(true, Ordering::Release);
            }
        }
        let now = net.now_ms();
        let mbps = if self.card.is_some() { (pal.net_link_mbps)() } else { 0 };
        let up = self.card.is_some() && self.card_link.is_up(now, mbps);
        let ethernet = self.card.map(|mac| Uplink { mac, generation: self.card_link.generation() });
        let state = match ethernet {
            None => LinkState::Absent,
            Some(_) if up => LinkState::Up,
            Some(_) => LinkState::Down,
        };
        self.ethernet_ending = up && mbps == 0 && (self.link_mbps[0] > 0 || self.ethernet_ending);
        self.follow(IfId::Ethernet, ethernet, state, mbps, now);
        let wifi = net.wifi.link().map(|(mac, association)| Uplink { mac, generation: u64::from(association) });
        let (state, mbps) = wifi.map_or((LinkState::Absent, 0), |_| (LinkState::Up, net.wifi.mbps()));
        self.follow(IfId::Wifi, wifi, state, mbps, now);
        net.looked_ms.store(now, Ordering::Relaxed);
        self.follow_servers();
    }

    /// Puts one interface on `uplink` and paces TCP to its speed. The other notices nothing.
    fn follow(&mut self, iface: IfId, uplink: Option<Uplink>, state: LinkState, mbps: u32, now: u64) {
        let net = self.net;
        let attachment = &mut self.attachments[iface as usize];
        let mut moved = None;
        if attachment.has_moved(uplink) {
            // What still waits carries the old link's addresses. Under the lock no app call
            // flushes in between.
            let mut tx = net.tx[iface as usize].lock().unwrap_or_else(|e| e.into_inner());
            net.stack.flush_tx_on(iface, &mut tx, TX_RETRY_BYTES, |_| 0);
            self.services_ms = 0;
            match attachment.follow(&net.stack, uplink, net.random_u32(), now) {
                Change::None => {}
                Change::Relinked => println!("[host-net] {} has a link again", name(iface)),
                Change::Moved => {
                    self.link_mbps[iface as usize] = 0;
                    println!("[host-net] {}: {}", name(iface), if uplink.is_some() { "attached" } else { "gone" });
                }
            }
            moved = Some(tx);
        }
        net.stack.set_link_up(iface, state == LinkState::Up);
        if link(iface).0 != state && state == LinkState::Down { println!("[host-net] {}: no link", name(iface)); }
        net.publish(iface, state);
        drop(moved);
        net.follow_speed(iface, &mut self.link_mbps[iface as usize], mbps);
    }

    /// Asks the servers of the links there are now, when those changed.
    fn follow_servers(&mut self) {
        let (dns, ntp) = servers(self.net, &self.attachments);
        self.net.resolver.set_servers(&dns);
        if ntp == self.ntp_servers { return; }
        self.sntp = (!ntp.is_empty()).then(|| SntpClient::new(&ntp));
        self.ntp_servers = ntp;
        self.services_ms = 0;
    }

    /// When the links need another look though nothing happens: while Wi-Fi could take
    /// over from Ethernet, a cable could lead to another network (nothing but a look tells
    /// that it was out), or no word of a new card would come. Else any wake-up looks.
    fn links_ms(&self) -> u64 {
        let leases = self.attachments[0].dhcp.is_some() && self.card_link.reports_link();
        let undecided = match self.card {
            Some(_) => leases || self.ethernet_ending || self.net.wifi.link().is_some(),
            None => !USB_WATCHED.load(Ordering::Acquire),
        };
        if undecided { self.net.looked_ms.load(Ordering::Relaxed) + LINK_LOOK_MS } else { u64::MAX }
    }

    /// The DHCP, mDNS and SNTP clients' turn.
    fn serve(&mut self, now: u64) {
        for attachment in &mut self.attachments {
            drive_dhcp(self.net, attachment, now);
            answer_mdns(self.net, attachment);
        }
        for iface in IfId::ALL { self.net.publish(iface, link(iface).0); }
        self.follow_servers();
        let sntp_sock = self.sntp_sock;
        let (sent, decided) = drive_sntp(self.net, &mut self.sntp, &mut self.sntp_synced, sntp_sock);
        let dhcp = self.attachments.iter().filter_map(|a| a.dhcp.as_ref()).map(|(_, dhcp)| dhcp_due_ms(dhcp, now)).min().unwrap_or(u64::MAX);
        let sntp = match (&self.sntp, sntp_sock) {
            (Some(_), Some(_)) => self.sntp_timer.after((self.net.pal.monotonic_ns)(), sent, decided).div_ceil(NS_PER_MS),
            _ => u64::MAX,
        };
        self.services_ms = dhcp.min(sntp);
    }

    /// Waits up to `wait_ns` and takes in one burst of Ethernet frames. Returns whether there was
    /// a UDP packet for a service. The card is drained without a link too: a frame shows that one
    /// is back, and the kernel's own service needs the room.
    fn receive_ethernet(&mut self, frame: &mut [u8; ETH_MAX_FRAME], wait_ns: i64, reported_oversize: &mut bool) -> bool {
        let (net, pal) = (self.net, self.net.pal);
        if self.card.is_none() {
            if wait_ns > 0 { std::thread::park_timeout(Duration::from_nanos(wait_ns as u64)); }
            net.wait.begin_pass();
            return false;
        }
        let (mut udp, mut heard) = (false, false);
        for i in 0..64 {
            let timeout = if i == 0 { wait_ns } else { 0 };
            let n = (pal.net_rx_frame)(frame.as_mut_ptr(), frame.len(), timeout);
            if i == 0 { net.wait.begin_pass(); }
            if n <= 0 {
                if n < 0 && n != -4 && n != -11 {
                    std::thread::sleep(Duration::from_millis(1));
                }
                break;
            }
            let n = n as usize;
            if n > frame.len() {
                // A larger request cannot bypass the PAL's copy limit.
                if !*reported_oversize {
                    println!("[host-net] PAL returned RX length {n} above {ETH_MAX_FRAME}");
                    *reported_oversize = true;
                }
                std::thread::sleep(Duration::from_millis(1));
                break;
            }
            heard = true;
            udp |= is_udp(&frame[..n]);
            net.stack.receive_frame_on(IfId::Ethernet, &frame[..n], (pal.monotonic_ns)());
        }
        if heard { self.card_link.heard(net.now_ms()); }
        udp
    }

    /// Takes in one burst from the radio: whether there was a UDP packet, and whether more waits.
    fn receive_wifi(&mut self) -> (bool, bool) {
        let mut udp = false;
        let linked = link(IfId::Wifi).0 == LinkState::Up;
        for _ in 0..64 {
            let Ok(frame) = self.wifi_rx.try_recv() else { return (udp, false) };
            // Late frames of an association that ended go no further.
            if linked {
                udp |= is_udp(&frame);
                self.net.stack.receive_frame_on(IfId::Wifi, &frame, (self.net.pal.monotonic_ns)());
            }
            self.net.wifi.recycle(frame);
        }
        (udp, true)
    }

    /// The thread's whole life: a panic costs the connections, not the network.
    fn run(mut self) {
        let net = self.net;
        (net.pal.thread_set_sched)(SCHED_CLASS_INTERACTIVE, CORE_PREF_PREFER_BIG);
        let _ = net.worker.set(std::thread::current());
        supervise(|| net.now_ms(), |ms| std::thread::sleep(Duration::from_millis(ms)), |restart| {
            if restart { self.start_over(); }
            self.work()
        });
    }

    /// Puts the stack and the services in order after a panic.
    fn start_over(&mut self) {
        let net = self.net;
        net.stack.recover();
        let services = self.attachments.iter_mut().flat_map(|a| [a.dhcp.take().map(|(id, _)| id), a.mdns.take()]);
        for id in services.chain([self.sntp_sock.take()]).flatten() { net.stack.close(id); }
        self.attachments = Attachment::both();
        self.follow_links();
        println!("[host-net] the network worker runs again");
    }

    fn work(&mut self) -> ! {
        let (net, pal) = (self.net, self.net.pal);
        self.sntp_sock = {
            let fd = net.stack.open(2, 2, 17);
            if fd >= 0 && net.stack.bind(fd as u32, 0, 0) == 0 {
                Some(fd as u32)
            } else {
                None
            }
        };
        let mut frame = [0u8; ETH_MAX_FRAME];
        let mut reported_oversize = false;
        let mut last_report = net.now_ms();
        // Whether TCP retried or a send was refused since: there may be something to report.
        let mut unreported = false;
        let mut wifi_link = net.wifi.link();
        let mut wait_ns = 0;
        loop {
            let mut udp = self.receive_ethernet(&mut frame, wait_ns, &mut reported_oversize);
            let link = net.wifi.link();
            if link != wifi_link || USB_CHANGED.swap(false, Ordering::AcqRel) {
                wifi_link = link;
                self.follow_links();
            }
            let (wifi_udp, more) = self.receive_wifi();
            udp |= wifi_udp;
            net.stack.finish_rx_batch();
            let now = net.now_ms();
            if now.saturating_sub(net.looked_ms.load(Ordering::Relaxed)) >= LINK_LOOK_MS {
                self.follow_links();
            }
            if udp || now >= self.services_ms {
                self.serve(now);
            }
            if unreported && now.saturating_sub(last_report) >= REPORT_MS {
                last_report = now;
                unreported = false;
                net.report_incidents(now);
            }
            let start = (pal.monotonic_ns)();
            let next = next_timer_ns(start, |at| net.stack.poll_timers_ns(at));
            let (eth_flushed, wifi_flushed) = net.flush();
            unreported |= !(eth_flushed && wifi_flushed) || next < REPORT_MS * NS_PER_MS;
            let report_ms = if unreported { last_report + REPORT_MS } else { u64::MAX };
            let service_ms = self.services_ms.min(self.links_ms()).min(report_ms);
            wait_ns = if more { 0 } else { net.wait.wait_ns(start, (pal.monotonic_ns)(), next, service_ms, eth_flushed) };
        }
    }
}

fn is_udp(frame: &[u8]) -> bool {
    frame.len() >= 34 && frame[12..14] == [8, 0] && frame[23] == 17
}
