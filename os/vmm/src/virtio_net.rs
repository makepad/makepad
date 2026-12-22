//! A VirtIO network device (device ID 1). **Off by default** (`LinuxVmConfig::enable_net`):
//! the guest's only channel is vsock. When a configuration turns it on, every frame the guest
//! sends passes a policy gate before it may leave:
//!
//! * the guest may only send from its own address (no spoofing);
//! * ARP and ping to the gateway are answered here (`net_proto::auto_reply`);
//! * DNS to the gateway is let out (if the policy allows it), nothing else to the gateway is;
//! * a destination that is private, loopback, link-local (cloud metadata `169.254.169.254`
//!   included), CGNAT, multicast, broadcast or reserved is dropped ([`blocked_destination`]);
//! * IPv6, fragments and other protocols are dropped.
//!
//! What passes waits in an egress queue for the host's user-mode NAT over `makepad_os_net`
//! ([`VirtioNetDevice::take_egress`]); frames for the guest come in with
//! [`VirtioNetDevice::push_frame`]. The gate itself is [`NetGate`], a [`NetBackend`] that any
//! emulated network controller can stand in front of. Addressing is a
//! `makepad_os_net::NetConfig` seen from the guest's side: `local` is the guest, `gateway` is
//! the host.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use crate::guest_mem::GuestMemory;
use crate::virtio_mmio::{config_bytes, ChainReader, ChainWriter, QueueError, VirtioDevice, Virtqueue, VIRTIO_ID_NET};
use makepad_os_core::abi::{NET_GUEST_IP, NET_GUEST_MAC, NET_HOST_IP, NET_HOST_MAC};
use makepad_os_core::net_proto::{auto_reply, parse_frame, Endpoint, Packet, ETH_MAX_FRAME};
use makepad_os_net::NetConfig;

/// `virtio_net_hdr_v1` (with `num_buffers`, as `VERSION_1` requires).
pub const VIRTIO_NET_HDR_LEN: usize = 12;
const NET_F_MAC: u64 = 1 << 5;
const NET_F_STATUS: u64 = 1 << 16;
const NET_S_LINK_UP: u16 = 1;
/// Frames waiting in either direction before the device applies backpressure (guest: its
/// transmit queue waits; host: `push_frame` says no and the host retries).
const QUEUE_FRAMES: usize = 1024;
const DNS_PORT: u16 = 53;

/// What the gate lets through beyond plain public destinations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NetPolicy {
    /// DNS (UDP/TCP 53) to the gateway, for the host's resolver.
    pub allow_gateway_dns: bool,
}

impl Default for NetPolicy {
    fn default() -> Self {
        Self { allow_gateway_dns: true }
    }
}

/// The guest-side addressing of the user-mode network.
pub fn default_net_config() -> NetConfig {
    NetConfig::static_ipv4(NET_GUEST_MAC, NET_GUEST_IP, NET_HOST_MAC, NET_HOST_IP)
}

/// Whether an IPv4 destination is one the guest may never reach: anything that is not a
/// routable public unicast address (SSRF into the host, its LAN or a cloud metadata service).
pub fn blocked_destination(ip: [u8; 4]) -> bool {
    let [a, b, c, _] = ip;
    a == 0 // "this" network
        || a == 10 // private
        || a == 127 // loopback
        || (a == 100 && (64..128).contains(&b)) // CGNAT
        || (a == 169 && b == 254) // link-local, cloud metadata
        || (a == 172 && (16..32).contains(&b)) // private
        || (a == 192 && b == 168) // private
        || (a == 192 && b == 0 && c == 0) // IETF protocol assignments
        || (a == 198 && (18..20).contains(&b)) // benchmarking
        || a >= 224 // multicast, reserved, broadcast
}

/// Counters of the gate's decisions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NetStats {
    pub egress: u64,
    pub gateway_replies: u64,
    pub blocked: u64,
    pub spoofed: u64,
    pub dropped_other: u64,
}

enum Verdict {
    Egress,
    Reply(Vec<u8>),
    Blocked,
    Spoofed,
    Drop,
}

/// What a network controller is wired to. Frames carry no FCS.
pub trait NetBackend: Send {
    /// Takes a frame from the guest; `false` when full: the controller keeps it and tries again.
    fn transmit(&mut self, frame: &[u8]) -> bool;
    /// The next frame for the guest.
    fn receive(&mut self) -> Option<Vec<u8>>;
}

/// The policy gate between a guest and the host's NAT, with a queue each way.
pub struct NetGate {
    addr: NetConfig,
    policy: NetPolicy,
    to_guest: VecDeque<Vec<u8>>,
    egress: VecDeque<Vec<u8>>,
    ident: u16,
    pub stats: NetStats,
}

impl NetGate {
    pub fn new(addr: NetConfig, policy: NetPolicy) -> Self {
        Self { addr, policy, to_guest: VecDeque::new(), egress: VecDeque::new(), ident: 1, stats: NetStats::default() }
    }

    /// Queues a frame for the guest; `false` when the queue is full (try again later).
    pub fn push_frame(&mut self, frame: &[u8]) -> bool {
        if self.to_guest.len() >= QUEUE_FRAMES || frame.len() > ETH_MAX_FRAME {
            return false;
        }
        self.to_guest.push_back(frame.to_vec());
        true
    }

    /// Frames the gate let out since the last call, for the host's NAT.
    pub fn take_egress(&mut self) -> Vec<Vec<u8>> {
        self.egress.drain(..).collect()
    }

    fn gateway(&self) -> Endpoint {
        Endpoint::new(self.addr.gateway_mac, self.addr.gateway_ip, 0)
    }

    fn classify(&mut self, frame: &[u8]) -> Verdict {
        let Ok(packet) = parse_frame(frame) else { return Verdict::Drop };
        let (src_ip, dst_ip, dst_port) = match packet {
            Packet::Arp { sender_ip, target_ip, .. } => {
                if sender_ip != self.addr.local_ip {
                    return Verdict::Spoofed;
                }
                if target_ip != self.addr.gateway_ip {
                    return Verdict::Drop;
                }
                (sender_ip, target_ip, 0)
            }
            Packet::Icmp { src, dst, .. } => (src.ip, dst.ip, 0),
            Packet::Udp { src, dst, .. } | Packet::Tcp { src, dst, .. } => (src.ip, dst.ip, dst.port),
            Packet::Other => return Verdict::Drop,
        };
        if src_ip != self.addr.local_ip {
            return Verdict::Spoofed;
        }
        if dst_ip == self.addr.gateway_ip {
            let mut out = vec![0u8; ETH_MAX_FRAME];
            if let Some(len) = auto_reply(&self.gateway(), &packet, self.ident, &mut out) {
                self.ident = self.ident.wrapping_add(1);
                out.truncate(len);
                return Verdict::Reply(out);
            }
            let dns = dst_port == DNS_PORT && matches!(packet, Packet::Udp { .. } | Packet::Tcp { .. });
            return if dns && self.policy.allow_gateway_dns { Verdict::Egress } else { Verdict::Blocked };
        }
        if blocked_destination(dst_ip) || matches!(packet, Packet::Arp { .. }) {
            return Verdict::Blocked;
        }
        Verdict::Egress
    }

    fn has_room(&self) -> bool {
        self.egress.len() < QUEUE_FRAMES && self.to_guest.len() < QUEUE_FRAMES
    }
}

impl NetBackend for NetGate {
    fn transmit(&mut self, frame: &[u8]) -> bool {
        if !self.has_room() {
            return false;
        }
        match self.classify(frame) {
            Verdict::Egress => {
                self.stats.egress += 1;
                self.egress.push_back(frame.to_vec());
            }
            Verdict::Reply(frame) => {
                self.stats.gateway_replies += 1;
                self.to_guest.push_back(frame);
            }
            Verdict::Blocked => self.stats.blocked += 1,
            Verdict::Spoofed => self.stats.spoofed += 1,
            Verdict::Drop => self.stats.dropped_other += 1,
        }
        true
    }

    fn receive(&mut self) -> Option<Vec<u8>> {
        self.to_guest.pop_front()
    }
}

/// The host's NAT keeps the other handle, and notifies the machine after it pushes a frame.
impl<T: NetBackend> NetBackend for Arc<Mutex<T>> {
    fn transmit(&mut self, frame: &[u8]) -> bool {
        self.lock().unwrap_or_else(|e| e.into_inner()).transmit(frame)
    }

    fn receive(&mut self) -> Option<Vec<u8>> {
        self.lock().unwrap_or_else(|e| e.into_inner()).receive()
    }
}

pub struct VirtioNetDevice {
    gate: NetGate,
}

impl VirtioNetDevice {
    pub fn new(addr: NetConfig, policy: NetPolicy) -> Self {
        Self { gate: NetGate::new(addr, policy) }
    }

    /// Queues a frame for the guest; `false` when the queue is full (try again later).
    pub fn push_frame(&mut self, frame: &[u8]) -> bool {
        self.gate.push_frame(frame)
    }

    /// Frames the gate let out since the last call, for the host's NAT.
    pub fn take_egress(&mut self) -> Vec<Vec<u8>> {
        self.gate.take_egress()
    }

    pub fn stats(&self) -> &NetStats {
        &self.gate.stats
    }
}

impl VirtioDevice for VirtioNetDevice {
    fn device_id(&self) -> u32 {
        VIRTIO_ID_NET
    }

    fn features(&self) -> u64 {
        NET_F_MAC | NET_F_STATUS
    }

    fn queue_count(&self) -> usize {
        2
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        // mac[6], status u16.
        let mut config = [0u8; 8];
        config[..6].copy_from_slice(&self.gate.addr.local_mac);
        config[6..8].copy_from_slice(&NET_S_LINK_UP.to_le_bytes());
        config_bytes(&config, offset, data);
    }

    fn process(&mut self, queues: &mut [Virtqueue], mem: &mut GuestMemory) -> Result<bool, QueueError> {
        let mut used = false;
        let (rx, tx) = queues.split_at_mut(1);
        let (rx, tx) = (&mut rx[0], &mut tx[0]);
        // Guest to host, through the gate, while the egress queue has room.
        while self.gate.has_room() {
            let Some(chain) = tx.pop(mem)? else { break };
            let mut reader = ChainReader::new(&chain.readable);
            let len = reader.remaining();
            if len > VIRTIO_NET_HDR_LEN as u64 && len <= (VIRTIO_NET_HDR_LEN + ETH_MAX_FRAME) as u64 {
                let mut buf = vec![0u8; len as usize];
                reader.read(mem, &mut buf)?;
                self.gate.transmit(&buf[VIRTIO_NET_HDR_LEN..]);
            } else {
                self.gate.stats.dropped_other += 1;
            }
            tx.push_used(mem, chain.head, 0)?;
            used = true;
        }
        // Host to guest: one frame per receive chain, behind a header with num_buffers = 1.
        while !self.gate.to_guest.is_empty() {
            let Some(chain) = rx.pop(mem)? else { break };
            let mut writer = ChainWriter::new(&chain.writable);
            let frame = self.gate.receive().unwrap_or_default();
            if writer.remaining() >= (VIRTIO_NET_HDR_LEN + frame.len()) as u64 {
                let mut hdr = [0u8; VIRTIO_NET_HDR_LEN];
                hdr[10..12].copy_from_slice(&1u16.to_le_bytes());
                writer.write(mem, &hdr)?;
                writer.write(mem, &frame)?;
            } else {
                self.gate.stats.dropped_other += 1; // a receive buffer smaller than a frame
            }
            rx.push_used(mem, chain.head, writer.written())?;
            used = true;
        }
        Ok(used)
    }

    fn reset(&mut self) {
        self.gate.to_guest.clear();
        self.gate.egress.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::machine::{LinuxDevices, LinuxVmConfig};
    use crate::virtio_mmio::test_driver::{bring_up, notify};
    use crate::virtio_mmio::{DeviceSlot, MmioDevice, VirtioMmio};
    use makepad_os_core::net_proto::{build_arp, build_tcp, ARP_OP_REPLY, ARP_OP_REQUEST, TCP_SYN};
    use makepad_os_core::net_proto::TcpHeader;

    #[test]
    fn virtio_net_default_disabled_and_ssrf_blocked() {
        let cfg = LinuxVmConfig::default();
        assert!(!cfg.enable_net, "networking is off unless a configuration turns it on");
        assert!(!cfg.device_slots(&LinuxDevices::default()).contains(&DeviceSlot::Net), "no net device by default");
        let on = LinuxVmConfig { enable_net: true, ..LinuxVmConfig::default() };
        assert!(on.device_slots(&LinuxDevices::default()).contains(&DeviceSlot::Net));

        let mut mem = GuestMemory::new();
        mem.add_slot(0, Box::new(vec![0u8; 1 << 20])).unwrap();
        let addr = default_net_config();
        let mut dev = VirtioMmio::new(VirtioNetDevice::new(addr, NetPolicy::default()));
        let mut queues = bring_up(&mut dev, &mut mem, 2, 0x10000);
        assert_eq!(dev.mmio_read(0x100, 4) as u32, u32::from_le_bytes([addr.local_mac[0], addr.local_mac[1], addr.local_mac[2], addr.local_mac[3]]), "MAC in config");

        let guest = Endpoint::new(addr.local_mac, addr.local_ip, 40000);
        let send = |dev: &mut VirtioMmio<VirtioNetDevice>, mem: &mut GuestMemory, q: &mut crate::virtio_mmio::test_driver::TestQueue, frame: &[u8]| {
            mem.fill(0x40000, VIRTIO_NET_HDR_LEN as u64, 0).unwrap();
            mem.write_bytes(0x40000 + VIRTIO_NET_HDR_LEN as u64, frame).unwrap();
            q.push(mem, &[(0x40000, (VIRTIO_NET_HDR_LEN + frame.len()) as u32, false)]);
            notify(dev, mem, 1);
        };
        let syn = |src: Endpoint, ip: [u8; 4], port: u16| {
            let mut out = vec![0u8; ETH_MAX_FRAME];
            let header = TcpHeader { seq: 1, ack: 0, flags: TCP_SYN, window: 65535, mss: Some(1460) };
            let len = build_tcp(&mut out, &src, &Endpoint::new(addr.gateway_mac, ip, port), 7, &header, &[]).unwrap();
            out.truncate(len);
            out
        };

        // SYNs to loopback, cloud metadata and a private address never leave.
        for ip in [[127, 0, 0, 1], [169, 254, 169, 254], [10, 77, 0, 1]] {
            send(&mut dev, &mut mem, &mut queues[1], &syn(guest, ip, 80));
        }
        assert_eq!(dev.device().stats().blocked, 3, "three SSRF targets blocked");
        assert!(dev.device_mut().take_egress().is_empty(), "nothing egressed");
        // The gateway itself: only DNS passes.
        send(&mut dev, &mut mem, &mut queues[1], &syn(guest, addr.gateway_ip, 22));
        assert_eq!(dev.device().stats().blocked, 4, "gateway port 22 blocked");
        // A spoofed source is dropped even toward a public address.
        send(&mut dev, &mut mem, &mut queues[1], &syn(Endpoint::new(addr.local_mac, [10, 0, 2, 99], 1), [203, 0, 113, 10], 443));
        assert_eq!(dev.device().stats().spoofed, 1);
        // A public destination and gateway DNS pass the gate.
        send(&mut dev, &mut mem, &mut queues[1], &syn(guest, [203, 0, 113, 10], 443));
        send(&mut dev, &mut mem, &mut queues[1], &syn(guest, addr.gateway_ip, 53));
        let out = dev.device_mut().take_egress();
        assert_eq!(out.len(), 2, "public SYN and gateway DNS egress");
        assert_eq!(out[0], syn(guest, [203, 0, 113, 10], 443), "egress frame unchanged");
        assert!((0..7).all(|_| queues[1].pop_used(&mem).is_some()), "every TX chain returned");

        // ARP for the gateway is answered locally into a receive buffer.
        let mut arp = vec![0u8; ETH_MAX_FRAME];
        let len = build_arp(&mut arp, ARP_OP_REQUEST, &guest, &Endpoint::new([0xFF; 6], addr.gateway_ip, 0)).unwrap();
        arp.truncate(len);
        queues[0].push(&mut mem, &[(0x60000, 2048, true)]);
        send(&mut dev, &mut mem, &mut queues[1], &arp);
        let (_, written) = queues[0].pop_used(&mem).expect("ARP reply delivered");
        let reply = mem.slice(0x60000 + VIRTIO_NET_HDR_LEN as u64, u64::from(written) - VIRTIO_NET_HDR_LEN as u64).unwrap();
        assert!(matches!(parse_frame(reply), Ok(Packet::Arp { op: ARP_OP_REPLY, sender_ip, .. }) if sender_ip == addr.gateway_ip));
        assert_eq!(dev.device().stats().gateway_replies, 1);

        assert!(blocked_destination([192, 168, 77, 1]) && blocked_destination([172, 16, 77, 1]) && blocked_destination([100, 64, 0, 1]) && blocked_destination([255, 255, 255, 255]));
        assert!(!blocked_destination([203, 0, 113, 10]) && !blocked_destination([172, 32, 0, 1]));
    }
}
