//! An Intel 82574L Gigabit Ethernet controller, as a PCI Express endpoint.
//!
//! Written from the Intel 82574 GbE Controller Family Datasheet. Windows and Linux both ship a
//! driver for it. Frames go through a [`NetBackend`], which for a guest is the policy gate
//! [`crate::virtio_net::NetGate`].
//!
//! A tail register write only wakes the event loop; [`E1000e::poll`] moves the frames, so no
//! vCPU copies packets. A backend that is full stops the transmit ring where it stands, and a
//! receive ring without buffers leaves frames with the backend. Neither loses a frame.
//!
//! Transmit: legacy, data and context descriptors, checksum insertion, TCP segmentation and
//! VLAN tags. Receive: legacy and extended descriptors, address filters, VLAN stripping; one
//! receive queue of the two is fed. Not modelled: packet split, the flash and I/O BARs,
//! manageability, wake-up, interrupt moderation, and interrupts other than MSI-X.

use std::borrow::Cow;
use std::sync::atomic::{fence, Ordering};
use std::sync::Arc;

use crate::guest_mem::GuestMemory;
use crate::irqchip::ApicMessage;
use crate::pci::{Bar, Identity, PciFunction, NIC_BAR};
use crate::snapshot::{save_bytes, state_fields, SaveState, SnapError, StateReader};
use crate::virtio_net::NetBackend;
use makepad_os_core::abi::crc32_ieee;
use makepad_os_core::net_proto::{checksum_add, checksum_finish};

const VECTORS: usize = 5;
const MSIX_PENDING: u64 = 0x2000;
const REGISTER_BAR: u32 = 128 * 1024;
const IDENTITY: Identity = Identity {
    vendor: 0x8086, device: 0x10D3, class: 0x0200_0000, subsystem: 0xA01F,
    bars: &[Bar { index: 0, size: REGISTER_BAR, wide: false, base: NIC_BAR }, Bar { index: 3, size: 0x4000, wide: false, base: NIC_BAR + REGISTER_BAR }],
    msix_table: 3, msix_pending: MSIX_PENDING as u32 | 3,
};

// Register offsets in bytes. Queue 1 of a ring is `QUEUE` above queue 0.
const CTRL: usize = 0x0000;
const STATUS: usize = 0x0008;
const EEC: usize = 0x0010;
const EERD: usize = 0x0014;
const CTRL_EXT: usize = 0x0018;
const MDIC: usize = 0x0020;
const VET: usize = 0x0038;
const ICR: usize = 0x00C0;
const ICS: usize = 0x00C8;
const IMS: usize = 0x00D0;
const IMC: usize = 0x00D8;
const EIAC: usize = 0x00DC;
const IAM: usize = 0x00E0;
const IVAR: usize = 0x00E4;
const RCTL: usize = 0x0100;
const TCTL: usize = 0x0400;
const PBA: usize = 0x1000;
const QUEUE: usize = 0x100;
const RDBAL: usize = 0x2800;
const RDBAH: usize = 0x2804;
const RDLEN: usize = 0x2808;
const RDH: usize = 0x2810;
const RDT: usize = 0x2818;
const TDBAL: usize = 0x3800;
const TDBAH: usize = 0x3804;
const TDLEN: usize = 0x3808;
const TDH: usize = 0x3810;
const TDT: usize = 0x3818;
const STATISTICS: std::ops::Range<usize> = 0x4000..0x4200;
const RFCTL: usize = 0x5008;
const MTA: usize = 0x5200;
const RAL: usize = 0x5400;
const VFTA: usize = 0x5600;
const SWSM: usize = 0x5B50;
const FWSM: usize = 0x5B54;
const REGISTERS: usize = 0x6000 / 4;

// Statistics.
const GOOD_RX: usize = 0x4074;
const BROADCAST_RX: usize = 0x4078;
const MULTICAST_RX: usize = 0x407C;
const GOOD_TX: usize = 0x4080;
const BYTES_RX: usize = 0x4088;
const BYTES_TX: usize = 0x4090;
const OVERSIZE_RX: usize = 0x40AC;
const TOTAL_RX: usize = 0x40D0;
const TOTAL_TX: usize = 0x40D4;

const CTRL_DUPLEX: u32 = 1;
const CTRL_MASTER_DISABLE: u32 = 1 << 2;
const CTRL_LINK_UP: u32 = 1 << 6;
const CTRL_RESET: u32 = 1 << 26;
const CTRL_VLAN: u32 = 1 << 30;
const CTRL_PHY_RESET: u32 = 1 << 31;
const CTRL_EXT_AUTO_MASK_VECTOR: u32 = 1 << 24;
const CTRL_EXT_AUTO_MASK: u32 = 1 << 27;
const RCTL_ENABLE: u32 = 1 << 1;
const RCTL_UNICAST: u32 = 1 << 3;
const RCTL_MULTICAST: u32 = 1 << 4;
const RCTL_LONG: u32 = 1 << 5;
const RCTL_BROADCAST: u32 = 1 << 15;
const RCTL_VLAN_FILTER: u32 = 1 << 18;
const RCTL_STRIP_FCS: u32 = 1 << 26;
const RFCTL_EXTENDED: u32 = 1 << 15;
const TCTL_ENABLE: u32 = 1 << 1;

// Interrupt causes.
const TX_WRITTEN: u32 = 1;
const TX_EMPTY: u32 = 1 << 1;
const LINK_CHANGE: u32 = 1 << 2;
const RX_LOW: u32 = 1 << 4;
const RX_TIMER: u32 = 1 << 7;
const MDIO_DONE: u32 = 1 << 9;
const RX_QUEUE: u32 = 1 << 20;
const TX_QUEUE: u32 = 1 << 22;
const OTHER: u32 = 1 << 24;
const ASSERTED: u32 = 1 << 31;
/// The causes with an MSI-X vector of their own, in `IVAR`'s order.
const VECTOR_CAUSES: std::ops::Range<u32> = 20..25;

// Descriptor bits shared by the legacy and extended formats.
const CMD_END: u8 = 1;
const CMD_INSERT_OR_SEGMENT: u8 = 1 << 2;
const CMD_REPORT: u8 = 1 << 3;
const CMD_EXTENDED: u8 = 1 << 5;
const CMD_VLAN: u8 = 1 << 6;
const DONE: u8 = 1;
const RX_END: u32 = 2;
const RX_NO_CHECKSUM: u32 = 4;
const RX_VLAN: u32 = 8;

/// A frame's most bytes: what a segmentation context can describe and its headers.
const PACKET_MAX: usize = (1 << 20) + 256;
/// Descriptors or frames one poll takes from a ring before it lets other devices run.
const BATCH: usize = 256;
const ETHERNET_HEADER: usize = 14;
const MIN_FRAME: usize = 60;

/// Where a context descriptor puts checksums and how it cuts segments.
#[derive(Clone, Copy, Default)]
struct Offload {
    ip_start: u8,
    ip_at: u8,
    ip_end: u16,
    l4_start: u8,
    l4_at: u8,
    l4_end: u16,
    command: u8,
    header: u8,
    segment: u16,
}

state_fields!(Offload { ip_start, ip_at, ip_end, l4_start, l4_at, l4_end, command, header, segment });

/// The packet a transmit queue is collecting or sending.
#[derive(Default)]
struct Packet {
    data: Vec<u8>,
    /// Its last descriptor is in.
    complete: bool,
    /// A descriptor was unreadable, or the packet too long.
    broken: bool,
    segmented: bool,
    insert_ip: bool,
    insert_l4: bool,
    vlan: Option<u16>,
    /// Payload bytes already sent in segments.
    sent: u32,
}

#[derive(Default)]
struct TxQueue {
    /// The checksum and the segmentation context. `TSE` in a descriptor picks one.
    offload: [Offload; 2],
    packet: Packet,
}

impl SaveState for Packet {
    fn save(&self, out: &mut Vec<u8>) -> Result<(), SnapError> {
        save_bytes(out, &self.data)?;
        for flag in [self.complete, self.broken, self.segmented, self.insert_ip, self.insert_l4] {
            flag.save(out)?;
        }
        self.vlan.save(out)?;
        self.sent.save(out)
    }

    fn load(&mut self, r: &mut StateReader<'_>) -> Result<(), SnapError> {
        self.data = r.bytes(PACKET_MAX)?.to_vec();
        for flag in [&mut self.complete, &mut self.broken, &mut self.segmented, &mut self.insert_ip, &mut self.insert_l4] {
            flag.load(r)?;
        }
        self.vlan.load(r)?;
        self.sent.load(r)
    }
}

state_fields!(TxQueue { offload, packet });

fn put16(frame: &mut [u8], at: usize, value: u16) {
    if let Some(field) = frame.get_mut(at..at + 2) {
        field.copy_from_slice(&value.to_be_bytes());
    }
}

/// Replaces the two bytes at `at` with the checksum of `start..=end`, which covers what they
/// held (a pseudo-header's sum). `end` 0 means the end of the frame.
fn insert_checksum(frame: &mut [u8], start: u8, at: u8, end: u16) {
    let end = if end == 0 { frame.len() } else { (usize::from(end) + 1).min(frame.len()) };
    let (start, at) = (usize::from(start), usize::from(at));
    if start < end && at + 2 <= frame.len() {
        let sum = checksum_finish(checksum_add(0, &frame[start..end]));
        // Zero would mean "no checksum" to UDP; its complement is the same number.
        put16(frame, at, if sum == 0 { 0xFFFF } else { sum });
    }
}

impl Packet {
    /// The next frame to send, or `None` after the last one.
    fn frame(&self, offload: &Offload) -> Option<Cow<'_, [u8]>> {
        if self.broken || self.data.len() < ETHERNET_HEADER {
            return None;
        }
        let mut frame = if self.segmented {
            Cow::Owned(self.segment(offload)?)
        } else if self.sent == 0 {
            Cow::Borrowed(&self.data[..])
        } else {
            return None;
        };
        if self.insert_ip {
            insert_checksum(frame.to_mut(), offload.ip_start, offload.ip_at, offload.ip_end);
        }
        if self.insert_l4 {
            insert_checksum(frame.to_mut(), offload.l4_start, offload.l4_at, offload.l4_end);
        }
        if let Some(tag) = self.vlan {
            let tag = tag.to_be_bytes();
            frame.to_mut().splice(12..12, [0x81, 0x00, tag[0], tag[1]]);
        }
        Some(frame)
    }

    /// One TCP segment: the headers again, with their lengths, sequence number, IP
    /// identification and flags for this piece of the payload.
    fn segment(&self, o: &Offload) -> Option<Vec<u8>> {
        const IPV4: u8 = 1 << 1;
        let (header, ip, l4) = (usize::from(o.header), usize::from(o.ip_start), usize::from(o.l4_start));
        let (sent, size) = (self.sent as usize, usize::from(o.segment));
        let (head, payload) = self.data.split_at_checked(header)?;
        // The whole IP and TCP headers must be inside what is repeated.
        if size == 0 || o.command & 1 == 0 || ip + 20 > l4 || l4 + 20 > header || sent >= payload.len() {
            return None;
        }
        let piece = &payload[sent..(sent + size).min(payload.len())];
        let mut frame = [head, piece].concat();
        let length = frame.len();
        if o.command & IPV4 != 0 {
            let id = u16::from_be_bytes([frame[ip + 4], frame[ip + 5]]).wrapping_add((sent / size) as u16);
            put16(&mut frame, ip + 2, (length - ip) as u16);
            put16(&mut frame, ip + 4, id);
        } else {
            put16(&mut frame, ip + 4, length.checked_sub(ip + 40)? as u16);
        }
        let sequence = u32::from_be_bytes([frame[l4 + 4], frame[l4 + 5], frame[l4 + 6], frame[l4 + 7]]);
        frame[l4 + 4..l4 + 8].copy_from_slice(&sequence.wrapping_add(self.sent).to_be_bytes());
        if sent + size < payload.len() {
            frame[l4 + 13] &= !0x09; // FIN and PSH belong to the last segment
        }
        if sent != 0 {
            frame[l4 + 13] &= !0x80; // CWR to the first
        }
        // The driver leaves the TCP length out of the pseudo-header's sum.
        let at = usize::from(o.l4_at);
        let pseudo = frame.get(at..at + 2)?;
        let sum = checksum_add(checksum_add(0, pseudo), &((length - l4) as u16).to_be_bytes());
        put16(&mut frame, at, !checksum_finish(sum));
        Some(frame)
    }

    /// Steps past the frame just sent.
    fn advance(&mut self, offload: &Offload) {
        self.sent += if self.segmented { u32::from(offload.segment) } else { 1 };
    }
}

type Wake = Arc<dyn Fn() + Send + Sync>;

pub struct E1000e {
    mac: [u8; 6],
    pub(crate) pci: PciFunction<VECTORS>,
    mem: GuestMemory,
    backend: Box<dyn NetBackend>,
    wake: Wake,
    /// The host's side of the cable.
    link: bool,
    regs: Box<[u32; REGISTERS]>,
    phy: [u16; 32],
    tx: [TxQueue; 2],
    /// A frame the receive ring had no room for yet.
    arriving: Option<Vec<u8>>,
}

impl E1000e {
    /// `wake` schedules a [`Self::poll`]. The controller has no guest RAM until
    /// [`Self::connect`].
    pub fn new(mac: [u8; 6], backend: Box<dyn NetBackend>, wake: Wake) -> Self {
        let mut this = Self {
            mac, pci: PciFunction::new(&IDENTITY), mem: GuestMemory::new(), backend, wake, link: true,
            regs: Box::new([0; REGISTERS]), phy: [0; 32], tx: Default::default(), arriving: None,
        };
        this.reset_phy();
        this.reset();
        this
    }

    pub fn connect(&mut self, mem: &mut GuestMemory) {
        self.mem = mem.shared_view();
        (self.wake)();
    }

    /// Plugs or pulls the cable. A guest renews its address after it comes back.
    pub fn set_link(&mut self, up: bool) {
        if std::mem::replace(&mut self.link, up) != up {
            self.raise(LINK_CHANGE);
            (self.wake)();
        }
    }

    fn reg(&self, at: usize) -> u32 {
        self.regs[at / 4]
    }

    fn set(&mut self, at: usize, value: u32) {
        self.regs[at / 4] = value;
    }

    fn count(&mut self, at: usize, n: u32) {
        self.set(at, self.reg(at).saturating_add(n));
    }

    fn count_bytes(&mut self, at: usize, n: usize) {
        let total = (u64::from(self.reg(at)) | u64::from(self.reg(at + 4)) << 32).saturating_add(n as u64);
        self.set(at, total as u32);
        self.set(at + 4, (total >> 32) as u32);
    }

    /// The MAC's registers after power-on, with the address from the NVM in the first filter.
    fn reset(&mut self) {
        self.regs.fill(0);
        self.tx = Default::default();
        self.set(CTRL, CTRL_DUPLEX);
        self.set(VET, 0x8100);
        self.set(PBA, 0x0014_0014); // 20 KiB of packet buffer each way
        let [a, b, c, d, e, f] = self.mac;
        self.set(RAL, u32::from_le_bytes([a, b, c, d]));
        self.set(RAL + 4, u32::from_le_bytes([e, f, 0, 0x80]));
        self.pci.msix.pending = 0;
    }

    fn reset_phy(&mut self) {
        self.phy = [0; 32];
        self.phy[0] = 0x1140; // auto-negotiation, full duplex, 1000 Mb/s
        self.phy[4] = 0x0DE1;
        self.phy[9] = 0x0300;
    }

    fn link_up(&self) -> bool {
        const POWER_DOWN: u16 = 1 << 11;
        self.link && self.phy[0] & POWER_DOWN == 0
    }

    pub fn config_dword(&self, reg: u32) -> u32 {
        self.pci.config_dword(reg)
    }

    pub fn config_write(&mut self, reg: u32, size: u8, value: u32) {
        if self.pci.config_write(reg, size, value) {
            self.reset_phy();
            self.reset();
            self.pci.reset(&IDENTITY);
        } else {
            (self.wake)(); // bus mastering may be on now
        }
    }

    pub fn take_msix(&mut self, out: &mut Vec<ApicMessage>) {
        self.pci.take_msix(out);
    }

    /// `None` when the address is not this controller's.
    pub fn mmio_read(&mut self, gpa: u64, size: u8) -> Option<u64> {
        Some(match self.pci.decode(gpa, size)? {
            (0, off) if size == 4 => self.read(off as usize).into(),
            (0, off) if size == 8 => u64::from(self.read(off as usize)) | u64::from(self.read(off as usize + 4)) << 32,
            (3, off @ MSIX_PENDING..) => self.pci.msix.read_pending(off - MSIX_PENDING, size),
            (3, off) => self.pci.msix.read_table(off, size),
            _ => 0,
        })
    }

    /// `false` when the address is not this controller's.
    pub fn mmio_write(&mut self, gpa: u64, size: u8, value: u64) -> bool {
        match self.pci.decode(gpa, size) {
            Some((0, off)) if size == 4 => self.write(off as usize, value as u32),
            Some((3, off @ ..MSIX_PENDING)) => self.pci.msix.write_table(off, size, value),
            Some(_) => {}
            None => return false,
        }
        true
    }

    fn read(&mut self, at: usize) -> u32 {
        const PRESENT_AND_LOADED: u32 = 1 << 8 | 1 << 9;
        const REQUEST: u32 = 1 << 6;
        if at >= 4 * REGISTERS {
            return 0;
        }
        let value = self.reg(at);
        match at {
            STATUS => {
                let up = if self.link_up() { 1 << 1 } else { 0 };
                let master = if self.reg(CTRL) & CTRL_MASTER_DISABLE == 0 { 1 << 19 } else { 0 };
                1 | up | 2 << 6 | master // full duplex, 1000 Mb/s
            }
            // A request for the NVM pins is granted at once.
            EEC => value | PRESENT_AND_LOADED | (value & REQUEST) << 1,
            ICR => self.read_causes(),
            IMC | FWSM => 0,
            SWSM => {
                // Reading takes the semaphore: its first reader sees it free.
                self.set(SWSM, value | 1);
                value
            }
            _ if STATISTICS.contains(&at) => {
                self.set(at, 0);
                value
            }
            _ => value,
        }
    }

    /// Reading clears the causes when nothing is enabled, or when this read answers an
    /// interrupt.
    fn read_causes(&mut self) -> u32 {
        let (causes, enabled) = (self.reg(ICR), self.reg(IMS));
        let asserted = causes & enabled != 0;
        if asserted || enabled == 0 {
            self.set(ICR, 0);
            self.auto_mask();
        }
        causes | if asserted { ASSERTED } else { 0 }
    }

    fn auto_mask(&mut self) {
        if self.reg(CTRL_EXT) & CTRL_EXT_AUTO_MASK != 0 {
            self.set(IMS, self.reg(IMS) & !self.reg(IAM));
        }
    }

    fn write(&mut self, at: usize, value: u32) {
        if at >= 4 * REGISTERS {
            return;
        }
        match at {
            CTRL => {
                let linked = self.reg(CTRL) & CTRL_LINK_UP != 0;
                if value & CTRL_PHY_RESET != 0 {
                    self.reset_phy();
                }
                if value & CTRL_RESET != 0 {
                    self.reset();
                    return;
                }
                self.set(CTRL, value & !CTRL_PHY_RESET);
                if value & CTRL_PHY_RESET != 0 || (!linked && value & CTRL_LINK_UP != 0) {
                    self.raise(LINK_CHANGE);
                }
            }
            STATUS | FWSM => {}
            EERD => {
                let word = (value >> 2 & 0x3FFF) as usize;
                let done = value & 1 != 0;
                self.set(EERD, value & 0xFFFC | u32::from(done) << 1 | if done { u32::from(self.nvm(word)) << 16 } else { 0 });
            }
            MDIC => self.mdio(value),
            ICR => {
                self.set(ICR, self.reg(ICR) & !value);
                self.auto_mask();
            }
            ICS => self.raise(value & !ASSERTED),
            IMS => {
                let enabled = self.reg(IMS) | value;
                self.set(IMS, enabled);
                self.signal(self.reg(ICR) & value);
            }
            IMC => self.set(IMS, self.reg(IMS) & !value),
            _ if STATISTICS.contains(&at) => {}
            _ => {
                self.set(at, value);
                if matches!(at & !QUEUE, RDT | TDT) || matches!(at, RCTL | TCTL) {
                    (self.wake)();
                }
            }
        }
    }

    /// A 16-bit word of the NVM: the MAC address, the ids and the checksum over the first 64.
    fn nvm(&self, word: usize) -> u16 {
        let contents = |word: usize| match word {
            0..=2 => u16::from_le_bytes([self.mac[2 * word], self.mac[2 * word + 1]]),
            0x0B => IDENTITY.subsystem,
            0x0C => IDENTITY.vendor,
            0x0D => IDENTITY.device,
            _ => 0,
        };
        if word == 0x3F {
            return (0..0x3F).fold(0xBABA, |left: u16, word| left.wrapping_sub(contents(word)));
        }
        contents(word)
    }

    fn mdio(&mut self, value: u32) {
        const READY: u32 = 1 << 28;
        const INTERRUPT: u32 = 1 << 29;
        const ERROR: u32 = 1 << 30;
        let (register, address) = ((value >> 16 & 31) as usize, value >> 21 & 31);
        let result = match (address, value >> 26 & 3) {
            (1, 1) => {
                self.write_phy(register, value as u16);
                value
            }
            (1, 2) => value & 0xFFFF_0000 | u32::from(self.read_phy(register)),
            _ => value | ERROR,
        };
        self.set(MDIC, result | READY);
        if value & INTERRUPT != 0 {
            self.raise(MDIO_DONE);
        }
    }

    /// Registers 22 and 31 select a page. Only page 0 has contents.
    fn read_phy(&self, register: usize) -> u16 {
        let up = self.link_up();
        match register {
            22 | 31 => self.phy[register],
            _ if self.phy[22] != 0 || self.phy[31] != 0 => 0,
            1 => 0x7949 | if up { 0x24 } else { 0 }, // link, negotiation complete
            2 => 0x0141,
            3 => 0x0CB1,
            5 if up => 0xCDE1,
            10 if up => 0x7C00,
            15 => 0x3000,
            17 if up => 0xAC00, // 1000 Mb/s, full duplex, resolved
            _ => self.phy[register],
        }
    }

    fn write_phy(&mut self, register: usize, value: u16) {
        const RESET: u16 = 1 << 15;
        const NEGOTIATE: u16 = 1 << 9;
        if register == 0 && value & RESET != 0 {
            self.reset_phy();
            self.raise(LINK_CHANGE);
        } else if matches!(register, 22 | 31) || (self.phy[22] == 0 && self.phy[31] == 0) {
            let up = self.link_up();
            self.phy[register] = if register == 0 { value & !NEGOTIATE } else { value };
            if up != self.link_up() || (register == 0 && value & NEGOTIATE != 0) {
                self.raise(LINK_CHANGE);
            }
        }
    }

    fn raise(&mut self, causes: u32) {
        let causes = causes | if causes & (LINK_CHANGE | MDIO_DONE) != 0 { OTHER } else { 0 };
        self.set(ICR, self.reg(ICR) | causes);
        self.signal(causes);
    }

    /// Sends the messages of enabled causes.
    fn signal(&mut self, causes: u32) {
        let due = causes & self.reg(IMS);
        for (n, bit) in VECTOR_CAUSES.enumerate() {
            let route = self.reg(IVAR) >> (4 * n) & 15;
            if due & 1 << bit == 0 || route & 8 == 0 || !self.pci.msix.is_enabled() {
                continue;
            }
            self.pci.msix.raise((route & 7) as u16);
            if self.reg(EIAC) & 1 << bit != 0 {
                self.set(ICR, self.reg(ICR) & !(1 << bit));
            }
            if self.reg(CTRL_EXT) & CTRL_EXT_AUTO_MASK_VECTOR != 0 {
                self.set(IMS, self.reg(IMS) & !(self.reg(IAM) & 1 << bit));
            }
        }
    }

    /// Event-loop service of all rings.
    pub fn poll(&mut self) {
        if !self.pci.bus_master() || !self.link_up() {
            return;
        }
        let mut more = false;
        for queue in 0..self.tx.len() {
            more |= self.transmit(queue);
        }
        more |= self.receive();
        if more {
            (self.wake)();
        }
    }

    /// The ring at `registers`: its address, size, head and tail. `None` when it is unusable.
    fn ring(&self, [low, high, length, head, tail]: [usize; 5], queue: usize) -> Option<(u64, u32, u32, u32)> {
        let reg = |at: usize| self.reg(at + queue * QUEUE);
        let entries = (reg(length) & 0xF_FF80) / 16;
        let (head, tail) = (reg(head) & 0xFFFF, reg(tail) & 0xFFFF);
        (head < entries && tail < entries).then_some((u64::from(reg(low) & !15) | u64::from(reg(high)) << 32, entries, head, tail))
    }

    /// Returns `true` if the ring has more than this poll took.
    fn transmit(&mut self, queue: usize) -> bool {
        if self.reg(TCTL) & TCTL_ENABLE == 0 {
            return false;
        }
        let mut causes = 0;
        let mut taken = 0;
        loop {
            if self.tx[queue].packet.complete && !self.send(queue) {
                break;
            }
            let Some((base, entries, head, tail)) = self.ring([TDBAL, TDBAH, TDLEN, TDH, TDT], queue) else { break };
            if head == tail || taken == BATCH {
                break;
            }
            fence(Ordering::Acquire);
            let at = base.wrapping_add(16 * u64::from(head));
            let mut descriptor = [0; 16];
            if self.mem.read_bytes(at, &mut descriptor).is_err() {
                break;
            }
            self.take_descriptor(queue, &descriptor);
            if descriptor[11] & CMD_REPORT != 0 {
                let _ = self.mem.write_u8(at + 12, descriptor[12] | DONE);
                causes |= TX_WRITTEN | TX_QUEUE << queue;
            }
            fence(Ordering::Release);
            let next = (head + 1) % entries;
            self.set(TDH + queue * QUEUE, next);
            if next == tail {
                causes |= TX_EMPTY;
            }
            taken += 1;
        }
        if causes != 0 {
            self.raise(causes);
        }
        taken == BATCH
    }

    fn take_descriptor(&mut self, queue: usize, d: &[u8; 16]) {
        let word = |at: usize| u16::from_le_bytes([d[at], d[at + 1]]);
        let command = d[11];
        let extended = command & CMD_EXTENDED != 0;
        let TxQueue { offload, packet } = &mut self.tx[queue];
        if extended && d[10] >> 4 == 0 {
            let segments = command & CMD_INSERT_OR_SEGMENT != 0;
            offload[usize::from(segments)] = Offload {
                ip_start: d[0], ip_at: d[1], ip_end: word(2), l4_start: d[4], l4_at: d[5], l4_end: word(6),
                command, header: d[13], segment: word(14),
            };
            return;
        }
        let first = packet.data.is_empty();
        let length = usize::from(word(8)) | if extended { usize::from(d[10] & 15) << 16 } else { 0 };
        if extended && first {
            packet.segmented = command & CMD_INSERT_OR_SEGMENT != 0;
            packet.insert_ip = d[13] & 1 != 0;
            packet.insert_l4 = d[13] & 2 != 0;
        }
        let old = packet.data.len();
        if packet.broken || old + length > PACKET_MAX {
            packet.broken = true;
        } else {
            packet.data.resize(old + length, 0);
            let address = u64::from_le_bytes([d[0], d[1], d[2], d[3], d[4], d[5], d[6], d[7]]);
            packet.broken = length != 0 && self.mem.read_bytes(address, &mut packet.data[old..]).is_err();
        }
        if command & CMD_END != 0 {
            packet.vlan = (command & CMD_VLAN != 0 && self.regs[CTRL / 4] & CTRL_VLAN != 0).then(|| word(14));
            if !extended && command & CMD_INSERT_OR_SEGMENT != 0 {
                insert_checksum(&mut packet.data, d[13], d[10], 0);
            }
            packet.complete = true;
        }
    }

    /// Sends what is left of a complete packet. `false` when the backend is full.
    fn send(&mut self, queue: usize) -> bool {
        loop {
            let TxQueue { offload, packet } = &mut self.tx[queue];
            let offload = offload[usize::from(packet.segmented)];
            let Some(frame) = packet.frame(&offload) else { break };
            if !self.backend.transmit(&frame) {
                return false;
            }
            let length = frame.len() + 4;
            packet.advance(&offload);
            self.count(GOOD_TX, 1);
            self.count(TOTAL_TX, 1);
            self.count_bytes(BYTES_TX, length);
        }
        self.tx[queue].packet = Packet::default();
        true
    }

    /// Returns `true` if frames may be left after this poll's share.
    fn receive(&mut self) -> bool {
        if self.reg(RCTL) & RCTL_ENABLE == 0 {
            return false;
        }
        let mut delivered = 0;
        let mut taken = 0;
        while taken < BATCH {
            let Some(mut frame) = self.arriving.take().or_else(|| self.backend.receive()) else { break };
            if frame.len() < MIN_FRAME {
                frame.resize(MIN_FRAME, 0);
            }
            taken += 1;
            if !self.accepts(&frame) {
                continue;
            }
            match self.deliver(&frame) {
                Some(stored) => delivered += usize::from(stored),
                None => {
                    self.arriving = Some(frame);
                    break;
                }
            }
        }
        if delivered != 0 {
            let mut causes = RX_TIMER | RX_QUEUE;
            if let Some((_, entries, head, tail)) = self.ring([RDBAL, RDBAH, RDLEN, RDH, RDT], 0) {
                let free = (tail + entries - head) % entries;
                if free <= entries >> (1 + (self.reg(RCTL) >> 8 & 3)) {
                    causes |= RX_LOW;
                }
            }
            self.raise(causes);
        }
        taken == BATCH
    }

    fn tag(&self, frame: &[u8]) -> Option<u16> {
        (u32::from(u16::from_be_bytes([frame[12], frame[13]])) == self.reg(VET) & 0xFFFF).then(|| u16::from_be_bytes([frame[14], frame[15]]))
    }

    /// The address, size and VLAN filters.
    fn accepts(&mut self, frame: &[u8]) -> bool {
        const STANDARD: usize = 1518;
        let control = self.reg(RCTL);
        let in_table = |table: usize, bit: usize| self.reg(table + bit / 32 * 4) & 1 << (bit % 32) != 0;
        let tag = self.tag(frame);
        if frame.len() > STANDARD && control & RCTL_LONG == 0 {
            self.count(OVERSIZE_RX, 1);
            return false;
        }
        if control & RCTL_VLAN_FILTER != 0 && tag.is_some_and(|tag| !in_table(VFTA, usize::from(tag & 0xFFF))) {
            return false;
        }
        let to = &frame[..6];
        let low = u32::from_le_bytes([to[0], to[1], to[2], to[3]]);
        let high = u32::from_le_bytes([to[4], to[5], 0, 0x80]);
        let exact = (0..16).any(|n| self.reg(RAL + 8 * n) == low && self.reg(RAL + 8 * n + 4) & 0x8000_FFFF == high);
        if to == [0xFF; 6] {
            let accepted = control & (RCTL_BROADCAST | RCTL_MULTICAST) != 0;
            self.count(BROADCAST_RX, accepted.into());
            accepted
        } else if to[0] & 1 != 0 {
            // Twelve bits of the address's last two bytes, from a position RCTL.MO picks.
            let shift = [4, 3, 2, 0][(control >> 12 & 3) as usize];
            let hash = usize::from(u16::from_le_bytes([to[4], to[5]]) >> shift & 0xFFF);
            let accepted = exact || control & RCTL_MULTICAST != 0 || in_table(MTA, hash);
            self.count(MULTICAST_RX, accepted.into());
            accepted
        } else {
            exact || control & RCTL_UNICAST != 0
        }
    }

    /// Writes one frame to the ring. `None` while it has too few free descriptors;
    /// `Some(false)` when the ring could never hold it.
    fn deliver(&mut self, frame: &[u8]) -> Option<bool> {
        let control = self.reg(RCTL);
        let (base, entries, head, tail) = self.ring([RDBAL, RDBAH, RDLEN, RDH, RDT], 0)?;
        let units = (control >> 27 & 15) as usize;
        let size = match (units, control >> 16 & 3, control & 1 << 25 != 0) {
            (1.., _, _) => units * 1024,
            (_, n, false) => 2048 >> n,
            (_, n, true) => (32768 >> n).min(16384),
        };
        let mut data = Cow::Borrowed(frame);
        let tag = self.tag(frame).filter(|_| self.reg(CTRL) & CTRL_VLAN != 0);
        if tag.is_some() {
            data.to_mut().drain(12..16);
        }
        if control & RCTL_STRIP_FCS == 0 {
            let fcs = crc32_ieee(&data);
            data.to_mut().extend_from_slice(&fcs.to_le_bytes());
        }
        let needed = data.len().div_ceil(size) as u32;
        if needed >= entries {
            self.count(OVERSIZE_RX, 1);
            return Some(false);
        }
        if (tail + entries - head) % entries < needed {
            return None;
        }
        let extended = self.reg(RFCTL) & RFCTL_EXTENDED != 0;
        for (n, part) in data.chunks(size).enumerate() {
            let at = base.wrapping_add(16 * u64::from((head + n as u32) % entries));
            let mut status = u32::from(DONE) | RX_NO_CHECKSUM | if tag.is_some() { RX_VLAN } else { 0 };
            if n as u32 + 1 == needed {
                status |= RX_END;
            }
            let buffer = self.mem.read_u64(at);
            let stored = buffer.and_then(|buffer| self.mem.write_bytes(buffer, part));
            let length = part.len() as u32;
            let special = u32::from(tag.unwrap_or(0)) << 16;
            // An unwritable buffer reads as a frame with a data error.
            let written = if extended {
                let status = status | if stored.is_err() { 1 << 31 } else { 0 };
                let body = self.mem.write_u64(at, 0).and_then(|()| self.mem.write_u32(at + 12, length | special));
                fence(Ordering::Release);
                body.and_then(|()| self.mem.write_u32(at + 8, status))
            } else {
                let status = status | if stored.is_err() { 1 << 15 } else { 0 };
                let body = self.mem.write_u32(at + 8, length);
                fence(Ordering::Release);
                body.and_then(|()| self.mem.write_u32(at + 12, status | special))
            };
            if written.is_err() {
                return Some(false);
            }
        }
        self.set(RDH, (head + needed) % entries);
        self.count(GOOD_RX, 1);
        self.count(TOTAL_RX, 1);
        self.count_bytes(BYTES_RX, frame.len() + 4);
        Some(true)
    }
}

impl SaveState for E1000e {
    fn save(&self, out: &mut Vec<u8>) -> Result<(), SnapError> {
        self.mac.save(out)?;
        self.pci.save(out)?;
        self.link.save(out)?;
        self.regs.save(out)?;
        self.phy.save(out)?;
        self.tx.save(out)?;
        self.arriving.is_some().save(out)?;
        self.arriving.as_ref().map_or(Ok(()), |frame| save_bytes(out, frame))
    }

    fn load(&mut self, r: &mut StateReader<'_>) -> Result<(), SnapError> {
        if r.read::<[u8; 6]>()? != self.mac {
            return Err(SnapError::Layout);
        }
        self.pci.load(r)?;
        self.link.load(r)?;
        self.regs.load(r)?;
        self.phy.load(r)?;
        self.tx.load(r)?;
        self.arriving = if r.read::<bool>()? { Some(r.bytes(PACKET_MAX)?.to_vec()) } else { None };
        if self.arriving.as_ref().is_some_and(|frame| frame.len() < MIN_FRAME) {
            return Err(SnapError::Invalid);
        }
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::test_bus::{Dma, GuestBus, Window};
    use crate::vsock_bridge::Notify;
    use intel_nic::{lookup_device, IntelNic, LinkStatus};
    use makepad_os_core::drv::Mmio;
    use makepad_os_core::net_proto::{build_tcp, internet_checksum, parse_frame, tcp_checksum, Endpoint, TcpHeader, TCP_ACK, TCP_FIN, TCP_PSH};
    use std::collections::VecDeque;
    use std::sync::Mutex;

    const DEVICE: u64 = 3;
    pub const MAC: [u8; 6] = [0x52, 0x54, 0, 0x12, 0x34, 0x56];
    const PEER: [u8; 6] = [0x52, 0x54, 0, 0, 0, 2];

    /// The other end of the cable, with room for `room` frames.
    pub struct Wire {
        pub sent: Vec<Vec<u8>>,
        pub incoming: VecDeque<Vec<u8>>,
        pub room: usize,
    }

    impl Default for Wire {
        fn default() -> Self {
            Self { sent: Vec::new(), incoming: VecDeque::new(), room: usize::MAX }
        }
    }

    impl NetBackend for Wire {
        fn transmit(&mut self, frame: &[u8]) -> bool {
            let room = self.sent.len() < self.room;
            if room {
                self.sent.push(frame.to_vec());
            }
            room
        }

        fn receive(&mut self) -> Option<Vec<u8>> {
            self.incoming.pop_front()
        }
    }

    fn attach(bus: &GuestBus, wire: &Arc<Mutex<Wire>>) {
        let mut nic = E1000e::new(MAC, Box::new(wire.clone()), Arc::new(|| {}));
        nic.connect(&mut bus.mem.borrow_mut());
        bus.pci.borrow_mut().nic = Some(Box::new(nic));
    }

    fn rig() -> (GuestBus, Arc<Mutex<Wire>>) {
        let (bus, wire) = (GuestBus::new(Arc::<Notify>::default()), Arc::default());
        attach(&bus, &wire);
        bus.enable(DEVICE);
        (bus, wire)
    }

    /// A frame of `len` bytes to this controller, told apart by `n`.
    pub fn frame(len: usize, n: u8) -> Vec<u8> {
        let mut frame = [&MAC[..], &PEER, &[0x88, 0xB5]].concat();
        frame.extend((14..len).map(|i| (i as u8).wrapping_mul(31) ^ n));
        frame
    }

    /// Rings of 8 descriptors, driven by hand.
    pub struct Raw<'a> {
        bus: &'a GuestBus,
        regs: Window<'a>,
        tx: u64,
        rx: u64,
        tail: u32,
    }

    impl<'a> Raw<'a> {
        pub fn start(bus: &'a GuestBus, rctl: u32) -> Self {
            let this = Self { bus, regs: bus.window(NIC_BAR), tx: bus.alloc(128), rx: bus.alloc(128), tail: 0 };
            let r = &this.regs;
            r.w32(CTRL as u32, CTRL_LINK_UP | CTRL_DUPLEX);
            for (base, ring) in [(TDBAL, this.tx), (RDBAL, this.rx)] {
                r.w64(base as u32, ring);
                r.w32(base as u32 + 8, 128);
            }
            r.w32(TCTL as u32, TCTL_ENABLE);
            r.w32(RCTL as u32, RCTL_ENABLE | RCTL_STRIP_FCS | rctl);
            this
        }

        /// The same driver in a restored guest.
        pub fn on<'b>(&self, bus: &'b GuestBus) -> Raw<'b> {
            Raw { bus, regs: bus.window(NIC_BAR), tx: self.tx, rx: self.rx, tail: self.tail }
        }

        /// Puts a descriptor in the transmit ring without telling the controller.
        fn push(&mut self, descriptor: [u64; 2]) {
            self.bus.write(self.tx + 16 * u64::from(self.tail), &descriptor.map(u64::to_le_bytes).concat());
            self.tail = (self.tail + 1) % 8;
        }

        fn data(&self, bytes: &[u8]) -> u64 {
            let at = self.bus.alloc(bytes.len());
            self.bus.write(at, bytes);
            at
        }

        fn go(&self) {
            self.regs.w32(TDT as u32, self.tail);
        }

        /// Sends a frame through one legacy descriptor.
        pub fn send(&mut self, frame: &[u8]) {
            self.push([self.data(frame), frame.len() as u64 | u64::from(CMD_END | CMD_REPORT) << 24]);
            self.go();
        }

        /// Receive on vector 0, transmit on 1, link and the rest on 2, all of them masked.
        pub fn route_interrupts(&self) {
            self.bus.enable_msix(DEVICE, u64::from(NIC_BAR + REGISTER_BAR), 3);
            self.regs.w32(IVAR as u32, 0x000A_0908);
            self.regs.w32(EIAC as u32, RX_QUEUE | TX_QUEUE);
        }

        pub fn unmask_interrupts(&self) {
            self.regs.w32(IMS as u32, RX_QUEUE | TX_QUEUE | OTHER | LINK_CHANGE);
        }

        /// Fresh receive buffers in descriptors `0..n`; returns them.
        pub fn offer(&self, n: u64, size: usize) -> Vec<u64> {
            let buffers: Vec<u64> = (0..n).map(|_| self.bus.alloc(size)).collect();
            for (at, buffer) in (0..).zip(&buffers) {
                self.bus.write(self.rx + 16 * at, &[buffer.to_le_bytes(), [0; 8]].concat());
            }
            self.regs.w32(RDT as u32, n as u32);
            buffers
        }

        pub fn received(&self, n: u64) -> (u32, u32) {
            let d = self.bus.read(self.rx + 16 * n + 8, 8);
            (u32::from_le_bytes(d[..4].try_into().unwrap()), u32::from_le_bytes(d[4..].try_into().unwrap()))
        }
    }

    /// Length, extended type and commands of a data descriptor, then its checksum options.
    fn extended(len: usize, command: u8, options: u8) -> u64 {
        len as u64 | 1 << 20 | u64::from(command | CMD_EXTENDED) << 24 | u64::from(options) << 40
    }

    #[test]
    fn in_tree_driver_exchanges_frames() {
        let (bus, wire) = rig();
        assert_eq!((bus.config_read(DEVICE, 0), bus.config_read(DEVICE, 8) >> 8), (0x10D3_8086, 0x02_0000));
        let mut nic = IntelNic::start(lookup_device(0x8086, 0x10D3).unwrap(), bus.window(NIC_BAR), &mut Dma(&bus), &bus).unwrap();
        assert_eq!((nic.mac(), nic.link()), (MAC, LinkStatus { up: true, full_duplex: true, speed_mbps: 1000 }));
        // More frames than the ring holds, so it wraps both ways.
        for n in 0..300u32 {
            let out = frame(60 + n as usize * 4, n as u8);
            assert!(nic.send(&out), "frame {n}");
            assert!(wire.lock().unwrap().sent.pop().is_some_and(|sent| sent == out));
            wire.lock().unwrap().incoming.push_back(out.clone());
            bus.turn();
            let mut buffer = [0; 2048];
            let len = nic.recv(&mut buffer).unwrap();
            assert_eq!(&buffer[..len], out);
        }
        let events = nic.take_events();
        assert!(events.rx && events.tx);
        // A short frame arrives padded; one for another station does not arrive.
        wire.lock().unwrap().incoming.extend([frame(20, 1), [&PEER[..], &frame(64, 1)[6..]].concat()]);
        bus.turn();
        let mut buffer = [0; 2048];
        assert_eq!((nic.recv(&mut buffer), nic.recv(&mut buffer), nic.rx_bad()), (Some(60), None, 0));
        // The fallback for the address, as Windows reads it, and the checksum over the NVM.
        let regs = bus.window(NIC_BAR);
        let word = |n: u32| {
            regs.w32(EERD as u32, n << 2 | 1);
            let value = regs.r32(EERD as u32);
            assert_eq!(value & 2, 2);
            (value >> 16) as u16
        };
        assert_eq!([word(0), word(1), word(2)].map(u16::to_le_bytes).concat(), MAC);
        assert_eq!((0..0x40).fold(0u16, |sum, n| sum.wrapping_add(word(n))), 0xBABA);

        bus.pci.borrow_mut().nic.as_mut().unwrap().set_link(false);
        assert!(!nic.link().up && nic.take_events().link_change);
        assert!(nic.send(&frame(60, 9)) && wire.lock().unwrap().sent.is_empty());
        bus.pci.borrow_mut().nic.as_mut().unwrap().set_link(true);
        bus.turn();
        assert_eq!(wire.lock().unwrap().sent, [frame(60, 9)], "sent once the cable is back");
        nic.stop(&bus);
    }

    /// A TCP packet of `payload` bytes as a driver hands it over for segmentation: the IP length
    /// and checksum zero, the pseudo-header's sum without a length in the TCP checksum.
    fn large_packet(payload: &[u8]) -> Vec<u8> {
        let end = |mac, ip, port| Endpoint { mac, ip, port };
        let (src, dst) = (end(MAC, [192, 0, 2, 2], 1000), end(PEER, [192, 0, 2, 1], 80));
        let header = TcpHeader { seq: 0xFFFF_FF00, ack: 7, flags: TCP_ACK | TCP_PSH | TCP_FIN, window: 512, ..TcpHeader::default() };
        let mut packet = vec![0; 64];
        build_tcp(&mut packet, &src, &dst, 0x1000, &header, &[]).unwrap();
        packet.truncate(54);
        packet[16..18].fill(0);
        packet[24..26].fill(0);
        let pseudo = !checksum_finish(checksum_add(0, &[&src.ip[..], &dst.ip, &[0, 6]].concat()));
        packet[50..52].copy_from_slice(&pseudo.to_be_bytes());
        packet.extend(payload);
        packet
    }

    /// Checksums at their IPv4 and TCP places; segments of `size` bytes.
    fn context(size: u16) -> [u64; 2] {
        const SEGMENT_TCP_IPV4: u8 = 1 | 1 << 1 | CMD_INSERT_OR_SEGMENT | CMD_EXTENDED;
        let places = [14, 24, 33, 0, 34, 50, 0, 0];
        [u64::from_le_bytes(places), u64::from(SEGMENT_TCP_IPV4) << 24 | 54 << 40 | u64::from(size) << 48]
    }

    fn check_segments(sent: &[Vec<u8>], payload: &[u8], size: usize) {
        let mut seen: Vec<u8> = Vec::new();
        for (n, segment) in sent.iter().enumerate() {
            assert_eq!(internet_checksum(&segment[14..34]), 0, "IP checksum of {n}");
            assert_eq!(tcp_checksum([192, 0, 2, 2], [192, 0, 2, 1], &segment[34..]), 0, "TCP checksum of {n}");
            assert!(parse_frame(segment).is_ok());
            assert_eq!(u16::from_be_bytes([segment[16], segment[17]]) as usize, segment.len() - 14);
            assert_eq!(u16::from_be_bytes([segment[18], segment[19]]), 0x1000 + n as u16);
            let sequence = u32::from_be_bytes(segment[38..42].try_into().unwrap());
            assert_eq!(sequence, 0xFFFF_FF00u32.wrapping_add((n * size) as u32));
            let last = n + 1 == sent.len();
            assert_eq!(segment[47], if last { TCP_ACK | TCP_PSH | TCP_FIN } else { TCP_ACK });
            seen.extend(&segment[54..]);
        }
        assert!(seen == payload);
    }

    #[test]
    fn transmit_segments_checksums_and_waits_for_room() {
        let (bus, wire) = rig();
        let mut raw = Raw::start(&bus, 0);
        let payload: Vec<u8> = (0..10_000u32).map(|n| (n ^ n >> 8) as u8).collect();
        let packet = large_packet(&payload);
        let segmented = |raw: &mut Raw<'_>| {
            let (head, tail) = (raw.data(&packet[..1054]), raw.data(&packet[1054..]));
            raw.push(context(1460));
            raw.push([head, extended(1054, CMD_INSERT_OR_SEGMENT, 3)]);
            raw.push([tail, extended(packet.len() - 1054, CMD_INSERT_OR_SEGMENT | CMD_END | CMD_REPORT, 0)]);
            raw.go();
        };
        segmented(&mut raw);
        check_segments(&std::mem::take(&mut wire.lock().unwrap().sent), &payload, 1460);
        let done = |bus: &GuestBus, n: u64| bus.read(raw.tx + 16 * n + 12, 1)[0] & DONE;
        assert_eq!((done(&bus, 1), done(&bus, 2)), (0, 1), "only where asked");
        assert_eq!(raw.regs.r32(TDH as u32), 3);
        assert_eq!((raw.regs.r32(GOOD_TX as u32), raw.regs.r32(GOOD_TX as u32)), (7, 0), "reading clears");

        // The other side takes two frames, then one more at a time. Nothing is lost.
        wire.lock().unwrap().room = 2;
        segmented(&mut raw);
        raw.send(&frame(100, 1));
        for room in 2..=8 {
            wire.lock().unwrap().room = room;
            bus.turn();
            assert_eq!(wire.lock().unwrap().sent.len(), room);
        }
        let sent = std::mem::take(&mut wire.lock().unwrap().sent);
        check_segments(&sent[..7], &payload, 1460);
        assert_eq!(sent[7], frame(100, 1));

        // A legacy packet in two pieces with its checksum inserted, and a VLAN tag.
        wire.lock().unwrap().room = usize::MAX;
        raw.regs.w32(CTRL as u32, CTRL_LINK_UP | CTRL_DUPLEX | CTRL_VLAN);
        let mut plain = frame(200, 2);
        plain[20..22].fill(0);
        let (a, b) = (raw.data(&plain[..50]), raw.data(&plain[50..]));
        raw.push([a, 50]);
        raw.push([b, 150 | 20 << 16 | u64::from(CMD_END | CMD_INSERT_OR_SEGMENT | CMD_VLAN) << 24 | 14 << 40 | 0x2064 << 48]);
        raw.go();
        let sent = wire.lock().unwrap().sent.pop().unwrap();
        assert_eq!((&sent[..12], &sent[12..16], sent.len()), (&plain[..12], &[0x81, 0, 0x20, 0x64][..], 204));
        assert_eq!(internet_checksum(&sent[18..]), 0);

        // What cannot be a packet is dropped: no headers, no memory, a segment size of zero.
        raw.push([1 << 40, 60 | u64::from(CMD_END) << 24]);
        raw.push([a, 4 | u64::from(CMD_END) << 24]);
        raw.push(context(0));
        raw.push([a, extended(60, CMD_INSERT_OR_SEGMENT | CMD_END, 3)]);
        raw.push([a, 50 | u64::from(CMD_END) << 24]);
        raw.go();
        assert_eq!(wire.lock().unwrap().sent, [&plain[..50]]);
    }

    #[test]
    fn receive_filters_splits_and_waits_for_buffers() {
        let (bus, wire) = rig();
        let raw = Raw::start(&bus, RCTL_BROADCAST);
        let long = frame(1500, 3);
        wire.lock().unwrap().incoming.extend([long.clone(), frame(64, 4)]);
        bus.turn();
        assert_eq!(wire.lock().unwrap().incoming.len(), 1, "one frame waits in the controller");
        // Buffers of 1 KiB: the long frame takes two.
        raw.regs.w32(RCTL as u32, RCTL_ENABLE | RCTL_STRIP_FCS | RCTL_BROADCAST | 1 << 16);
        let buffers = raw.offer(4, 1024);
        assert_eq!([0, 1, 2].map(|n| raw.received(n)), [(1024, 0x5), (476, 0x7), (64, 0x7)]);
        assert_eq!([bus.read(buffers[0], 1024), bus.read(buffers[1], 476)].concat(), long);
        assert_eq!(raw.regs.r32(RDH as u32), 3);

        // Filters: multicast by hash, VLAN by table, length.
        let to = |address: [u8; 6], len: usize| [&address[..], &frame(len, 5)[6..]].concat();
        let group = [1, 0, 0x5E, 0, 0, 0xFB];
        let tagged = [&MAC[..], &PEER, &[0x81, 0, 0x20, 7], &frame(64, 6)[12..]].concat();
        let hash = u16::from_le_bytes([group[4], group[5]]) >> 4;
        raw.regs.w32((MTA + usize::from(hash / 32) * 4) as u32, 1 << (hash % 32));
        raw.regs.w32(CTRL as u32, CTRL_LINK_UP | CTRL_VLAN);
        raw.regs.w32(RFCTL as u32, RFCTL_EXTENDED);
        raw.regs.w32(RCTL as u32, RCTL_ENABLE | RCTL_BROADCAST | RCTL_VLAN_FILTER);
        wire.lock().unwrap().incoming.extend([to([3, 0, 0, 0, 0, 1], 64), to(PEER, 64), tagged.clone(), to(MAC, 1600)]);
        bus.turn();
        assert_eq!(raw.regs.r32(RDH as u32), 3, "none of them");
        raw.regs.w32(VFTA as u32, 1 << 7);
        wire.lock().unwrap().incoming.extend([to(group, 64), tagged, to([0xFF; 6], 64)]);
        raw.offer(6, 2048);
        // The check sequence is kept now: four bytes more. The tag is taken out.
        assert_eq!(raw.received(3).0 & 0xF, 0x7);
        assert_eq!((raw.received(3).1, raw.received(4).1, raw.received(4).0 & 0xF), (68, 0x2007_0000 | 68, 0xF));
        assert_eq!(raw.regs.r32(RDH as u32), 6);
        assert_eq!((raw.regs.r32(MULTICAST_RX as u32), raw.regs.r32(BROADCAST_RX as u32), raw.regs.r32(OVERSIZE_RX as u32)), (1, 1, 1));
    }

    #[test]
    fn interrupts_follow_causes_masks_and_vectors() {
        let (bus, wire) = rig();
        let raw = Raw::start(&bus, 0);
        raw.route_interrupts();
        raw.offer(6, 2048);
        assert_eq!(raw.regs.r32(ICR as u32), LINK_CHANGE | OTHER, "the link came up");
        wire.lock().unwrap().incoming.push_back(frame(64, 1));
        bus.turn();
        assert_eq!(bus.interrupts(), [], "masked");
        raw.unmask_interrupts();
        assert_eq!(bus.interrupts(), [0x40], "fires when it is unmasked");
        assert_eq!(raw.regs.r32(ICR as u32) & RX_QUEUE, 0, "cleared by its message");
        bus.pci.borrow_mut().nic.as_mut().unwrap().set_link(false);
        assert_eq!(bus.interrupts(), [0x42]);
        assert_eq!(raw.regs.r32(ICR as u32) & (ASSERTED | LINK_CHANGE | OTHER), ASSERTED | LINK_CHANGE | OTHER);
        assert_eq!(raw.regs.r32(ICR as u32), 0);
        raw.regs.w32(IMC as u32, OTHER);
        raw.regs.w32(ICS as u32, OTHER | TX_QUEUE);
        assert_eq!(bus.interrupts(), [0x41]);
        raw.regs.w32(ICR as u32, OTHER);
        assert_eq!(raw.regs.r32(ICR as u32), 0);
        // The PHY: its identity, and link status that follows the cable.
        let phy = |register: u32| {
            raw.regs.w32(MDIC as u32, 2 << 26 | 1 << 21 | register << 16);
            raw.regs.r32(MDIC as u32) as u16
        };
        assert_eq!((phy(2), phy(3), phy(1) & 4), (0x0141, 0x0CB1, 0));
        bus.pci.borrow_mut().nic.as_mut().unwrap().set_link(true);
        assert_eq!((phy(1) & 0x24, raw.regs.r32(STATUS as u32) & 0xC2), (0x24, 0x82));
        raw.regs.w32(CTRL as u32, CTRL_RESET);
        assert_eq!((raw.regs.r32(CTRL as u32), raw.regs.r32(IMS as u32), raw.regs.r32(TDBAL as u32)), (CTRL_DUPLEX, 0, 0));
        assert_eq!(raw.regs.r32(0x1_0000), 0);
        assert_eq!(bus.pci.borrow_mut().mmio_read(u64::from(NIC_BAR) + 1, 1), 0);
    }

    #[test]
    fn snapshot_continues_a_packet_half_sent_and_one_half_received() {
        let (bus, wire) = rig();
        let mut raw = Raw::start(&bus, 0);
        let payload = vec![0x5A; 6000];
        let packet = large_packet(&payload);
        wire.lock().unwrap().room = 2;
        wire.lock().unwrap().incoming.push_back(frame(64, 8));
        raw.push(context(1000));
        raw.push([raw.data(&packet), extended(packet.len(), CMD_INSERT_OR_SEGMENT | CMD_END, 3)]);
        raw.go();
        raw.regs.w32(IMS as u32, RX_QUEUE);
        let mut sent = wire.lock().unwrap().sent.clone();
        assert_eq!(sent.len(), 2);

        let fork = bus.fork();
        let rest = Arc::<Mutex<Wire>>::default();
        attach(&fork, &rest);
        crate::snapshot::round_trip(&*bus.pci.borrow(), &mut fork.pci.borrow_mut());
        // The original loses it all; the copy does not notice.
        raw.regs.w32(CTRL as u32, CTRL_RESET);
        fork.turn();
        sent.append(&mut rest.lock().unwrap().sent);
        check_segments(&sent, &payload, 1000);
        let copy = raw.on(&fork);
        let buffers = copy.offer(2, 2048);
        assert_eq!((copy.received(0), fork.read(buffers[0], 64)), ((64, 0x7), frame(64, 8)));
        assert_eq!(copy.regs.r32(IMS as u32), RX_QUEUE);

        let mut other = E1000e::new(PEER, Box::new(Wire::default()), Arc::new(|| {}));
        let mut saved = Vec::new();
        fork.pci.borrow().nic.as_ref().unwrap().save(&mut saved).unwrap();
        assert_eq!(other.load(&mut StateReader::new(&saved)), Err(SnapError::Layout));
    }
}
