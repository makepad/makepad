//! Bluetooth controllers over any HCI transport ([`transport::HciTransport`]: USB class
//! E0:01:01, UART H4, Apple Silicon Broadcom PCIe in [`bcm_pcie`]): L2CAP, HID keyboards, mice
//! and Apple Magic devices over Classic HIDP and LE HOGP, and an A2DP source.
//!
//! [`BtController`] owns the transport. Commands wait for their answer; events and ACL data come
//! in whole from the transport. ACL packets the host sends wait for controller buffer credits
//! (`Read_Buffer_Size`, `LE_Read_Buffer_Size`, `Number_Of_Completed_Packets`) in a queue, so
//! nothing is dropped when the controller is busy.
//!
//! Finding and pairing: [`BtController::start_inquiry`] (Classic, with Extended Inquiry
//! Response names and Device IDs) and [`BtController::start_le_scan`] surface devices as
//! [`BtUiEvent::Discovered`]; [`BtController::pair_hid`] and [`BtController::pair_le`] pair one.
//! Classic pairing is Secure Simple Pairing, Just Works or with a 6-digit passkey shown to the
//! user ([`PairingMode`], [`BtUiEvent::PasskeyNotify`]); LE pairing is legacy Just Works
//! ([`hogp::SmpClient`]). Keys and identities go to the OS's Vault through
//! [`pairing::PairingStore`]; at boot [`BtController::load_paired`] brings them back and the
//! reconnect queue pages `auto_connect` devices with a bounded backoff, while page scan lets any
//! paired device come back by itself. A device whose Device ID is unknown is asked over SDP
//! ([`sdp`]) before its HID channels open, so Apple Magic devices get their decoders.
//!
//! Security: every Classic link is asked to authenticate and encrypt as soon as it is up, and
//! HID input is taken only from encrypted links (Classic interrupt channel and LE
//! notifications alike), no Classic channel opens before, and a link that fails to
//! authenticate or encrypt is closed, so a device in range cannot type without having been paired. New
//! pairings are refused unless [`BtController::allow_pairing`] opened them or the user picked
//! the device ([`BtController::pair_hid`], [`BtController::pair_le`]); legacy PIN pairing is
//! refused.
//!
//! Cost per [`BtController::poll_at`]: at most [`POLL_TRANSFERS`] packets from each stream (the
//! rest come on the next poll), one pass over each packet, as many ACL packets out as there are
//! credits, and a pass over the open HID devices for trackpad momentum.
#![forbid(unsafe_code)]

pub mod a2dp_sbc;
pub mod bcm_pcie;
pub mod bcm_pcie_regs;
pub mod hci;
pub mod hid;
pub mod hogp;
pub mod l2cap;
pub mod pairing;
pub mod sdp;
pub mod transport;

#[cfg(test)]
mod mock_bcm_pcie;
#[cfg(test)]
mod mock_bt;
#[cfg(test)]
mod mock_bt_magic;

use a2dp_sbc::{A2dpAction, A2dpSource, A2dpState};
use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::vec::Vec;
use hci::*;
use hid::BtHid;
use hogp::{HogpClient, SmpClient, SmpState};
use l2cap::{L2cap, L2capEvent, CID_ATT, PSM_AVDTP, PSM_HID_CONTROL, PSM_HID_INTERRUPT, PSM_SDP};
use makepad_os_core::abi::VirtioInputEvent;
use makepad_os_apple_core::apple_magic::identify_apple_magic;
use makepad_os_core::drv::{UsbDeviceCap, UsbError};
use pairing::{name32, name_str, BondTransport, DeviceIdentity, PairedDevice, PairingStore, ReconnectQueue};
pub use transport::{find_endpoints, BtEndpoints, H4ByteStream, HciTransport, TransportError, UartH4Transport, UsbHciTransport, USB_CLASS_WIRELESS, USB_PROTOCOL_BLUETOOTH, USB_SUBCLASS_RF};

/// Packets taken from each stream per poll.
pub const POLL_TRANSFERS: usize = 64;
const CMD_TIMEOUT_MS: u32 = 200;
/// Empty reads (each `CMD_TIMEOUT_MS`) before a command counts as unanswered: 2 s, as Linux.
const CMD_EMPTY_READS: usize = 10;
/// Other events a command answer may be queued behind before the controller counts as broken.
const CMD_MAX_OTHER_EVENTS: usize = 256;
/// Default event mask plus the Secure Simple Pairing, EIR and LE Meta events.
const EVENT_MASK: u64 = 0x3DBF_F807_FFFB_FFFF;
/// LE Connection Complete, Advertising Report, Connection Update, Remote Features, LTK Request.
const LE_EVENT_MASK: u64 = 0x1F;
/// Computer / laptop, with the audio service bit.
const CLASS_OF_DEVICE: u32 = 0x20_010C;
/// The time one [`BtController::poll`] stands for when the caller has no clock.
const POLL_MS: u32 = 8;
/// An SDP Device ID query is given up after this; the device then keeps the boot protocol.
pub const SDP_TIMEOUT_MS: u32 = 1_000;
/// Discovered devices remembered for their names and identities (the oldest make room).
const MAX_DISCOVERED: usize = 128;
/// Class of Device major class "peripheral" (keyboards, mice, trackpads).
const COD_MAJOR_PERIPHERAL: u32 = 0x05;
const UUID_HID_CLASSIC: u16 = 0x1124;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BtError {
    Usb(UsbError),
    /// A transport failure other than a USB one.
    Transport(TransportError),
    /// No interface E0:01:01, or it lacks its interrupt IN or bulk IN/OUT endpoint.
    NoBluetoothInterface,
    /// A command the controller refused.
    Hci { opcode: u16, status: u8 },
    /// A command the controller did not answer.
    Timeout { opcode: u16 },
    /// A packet or frame that does not parse.
    BadFrame,
    Unsupported,
    BufferTooSmall,
    /// Audio was sent before the A2DP stream started.
    NotStreaming,
    /// The device has no free SBC audio sink.
    NoSink,
    A2dpRejected { signal: u8, error: u8 },
    L2cap(l2cap::L2capError),
}

impl From<UsbError> for BtError {
    fn from(e: UsbError) -> Self {
        BtError::Usb(e)
    }
}

impl From<TransportError> for BtError {
    fn from(e: TransportError) -> Self {
        match e {
            TransportError::Usb(u) => BtError::Usb(u),
            e => BtError::Transport(e),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Link {
    pub handle: u16,
    pub addr: BdAddr,
    pub encrypted: bool,
}

/// How Classic pairing proves the device: Just Works (NoInputNoOutput, general bonding), or a
/// 6-digit passkey this host shows and the user types on the keyboard (DisplayYesNo, MITM).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PairingMode {
    #[default]
    JustWorks,
    DisplayPasskey,
}

/// A device found by an inquiry or an LE scan.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DiscoveredDevice {
    pub addr: BdAddr,
    /// `Some(address type)` for an LE device.
    pub le_addr_type: Option<u8>,
    pub cod: u32,
    pub rssi: i8,
    pub name: [u8; 32],
    pub name_len: u8,
    pub identity: Option<DeviceIdentity>,
    /// A keyboard, mouse or trackpad (peripheral class, or the HID service listed).
    pub hid: bool,
}

impl DiscoveredDevice {
    pub fn name(&self) -> &str {
        name_str(&self.name, self.name_len)
    }
}

/// What the user sees of Bluetooth: devices to pick, a passkey to type, pairings and links.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BtUiEvent {
    Discovered(DiscoveredDevice),
    InquiryComplete,
    /// Type these 6 digits, then Enter, on the keyboard being paired.
    PasskeyNotify { addr: BdAddr, passkey: u32 },
    Paired { addr: BdAddr },
    PairingFailed { addr: BdAddr, status: u8 },
    /// HID channels (Classic) or notifications (LE) are up.
    HidReady { addr: BdAddr, identity: Option<DeviceIdentity> },
    Disconnected { addr: BdAddr },
    /// The Vault refused the paired list; pairings stay in memory until the next save.
    StoreFailed(TransportError),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Purpose {
    A2dp,
    Hid,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HidKind {
    Keyboard,
    Pointer,
}

fn hid_kind(id: DeviceIdentity, cod: u32) -> Option<HidKind> {
    if let Some(model) = identify_apple_magic(id.vendor_id, id.product_id) {
        return Some(if model.is_trackpad() { HidKind::Pointer } else { HidKind::Keyboard });
    }
    if (cod >> 8) & 0x1F != COD_MAJOR_PERIPHERAL {
        return None;
    }
    match cod & 0xC0 {
        0x40 => Some(HidKind::Keyboard),
        0x80 => Some(HidKind::Pointer),
        _ => None, // A combination device or an unknown type may supply a missing function.
    }
}

/// An SDP Device ID query on one link.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SdpQuery {
    handle: u16,
    cid: u16,
    tid: u16,
    since_ms: u32,
}

/// An LE link and its security and GATT clients.
struct LeLink {
    handle: u16,
    addr: BdAddr,
    encrypted: bool,
    smp: SmpClient,
    hogp: HogpClient,
    ready: bool,
}

pub struct BtController<T: HciTransport> {
    transport: T,
    bd_addr: BdAddr,
    acl_mtu: u16,
    acl_slots: u16,
    credits: u16,
    /// LE buffers when the controller keeps them apart (0: LE shares the ACL buffers).
    le_mtu: u16,
    le_slots: u16,
    le_credits: u16,
    /// Events that arrived while a command waited for its answer.
    events: VecDeque<Vec<u8>>,
    /// ACL packets waiting for a controller buffer, with whether they are LE's.
    acl_out: VecDeque<(bool, Vec<u8>)>,
    l2cap: L2cap,
    links: Vec<Link>,
    hid: Vec<(u16, BtHid)>,
    a2dp: A2dpSource,
    a2dp_handle: Option<u16>,
    connecting: Option<(BdAddr, Purpose)>,
    /// HID connections waiting for the one page the controller runs at a time.
    pending_hid: VecDeque<BdAddr>,
    pairing_allowed: bool,
    pairing_mode: PairingMode,
    /// When true (dual-boot mode), existing bonds in `paired` are never rotated or overwritten
    /// unless explicitly targeted via `pair_hid` / `pair_le`.
    preserve_bonds: bool,
    /// The device the user chose to pair.
    pairing_target: Option<BdAddr>,
    link_keys: Vec<(BdAddr, [u8; 16])>,
    paired: Vec<PairedDevice>,
    store: Option<Box<dyn PairingStore>>,
    reconnect: ReconnectQueue,
    le_reconnect: ReconnectQueue,
    le_enabled: bool,
    le_connecting: Option<BdAddr>,
    le_auto_scan: bool,
    discovered: VecDeque<DiscoveredDevice>,
    /// Classic links whose HID channels this host opens (it connected them for HID).
    host_hid: Vec<u16>,
    /// Reserve a reconnecting device's kind until authentication and encryption finish.
    authenticating: Vec<u16>,
    /// Classic links whose HID setup began (once encrypted).
    hid_started: Vec<u16>,
    sdp: Vec<SdpQuery>,
    next_tid: u16,
    le: Vec<LeLink>,
    ui: VecDeque<BtUiEvent>,
    now_ms: u32,
}

impl<U: UsbDeviceCap> BtController<UsbHciTransport<U>> {
    /// Finds the Bluetooth interface of a USB device, then [`BtController::init`].
    pub fn probe_and_init(usb: U) -> Result<Self, BtError> {
        Self::init(UsbHciTransport::probe(usb).ok_or(BtError::NoBluetoothInterface)?)
    }

    pub fn endpoints(&self) -> BtEndpoints {
        self.transport.endpoints()
    }
}

impl<T: HciTransport> BtController<T> {
    /// Resets the controller and reads its address and buffers, turns on extended inquiry
    /// results, Secure Simple Pairing and LE, then page scan so paired devices can reconnect.
    pub fn init(transport: T) -> Result<Self, BtError> {
        Self::init_boxed(transport).map(|c| *c)
    }

    /// Heap-allocated [`Self::init`] so bare-metal callers with tight boot stacks never hold
    /// `BtController` by value on the stack.
    pub fn init_boxed(transport: T) -> Result<Box<Self>, BtError> {
        let mut c = Box::new(Self {
            transport, bd_addr: [0; 6], acl_mtu: 0, acl_slots: 0, credits: 0, le_mtu: 0, le_slots: 0, le_credits: 0,
            events: VecDeque::new(), acl_out: VecDeque::new(), l2cap: L2cap::new(&[PSM_HID_CONTROL, PSM_HID_INTERRUPT, PSM_AVDTP]),
            links: Vec::new(), hid: Vec::new(), a2dp: A2dpSource::new(), a2dp_handle: None, connecting: None, pending_hid: VecDeque::new(),
            pairing_allowed: false, pairing_mode: PairingMode::JustWorks, preserve_bonds: false, pairing_target: None, link_keys: Vec::new(), paired: Vec::new(),
            store: None, reconnect: ReconnectQueue::new(), le_reconnect: ReconnectQueue::new(), le_enabled: false, le_connecting: None, le_auto_scan: false,
            discovered: VecDeque::new(), host_hid: Vec::new(), authenticating: Vec::new(), hid_started: Vec::new(),
            sdp: Vec::new(), next_tid: 1, le: Vec::new(), ui: VecDeque::new(), now_ms: 0,
        });
        c.finish_init()?;
        Ok(c)
    }

    fn finish_init(&mut self) -> Result<(), BtError> {
        if self.transport.needs_hci_reset() {
            self.command(HCI_RESET, &[])?;
        }
        let addr = self.command(HCI_READ_BD_ADDR, &[])?;
        self.bd_addr.copy_from_slice(addr.get(1..7).ok_or(BtError::BadFrame)?);
        if let Some(want) = self.transport.preferred_bd_addr().filter(|a| *a != self.bd_addr) {
            self.command(HCI_BCM_WRITE_BD_ADDR, &want)?;
            let addr = self.command(HCI_READ_BD_ADDR, &[])?;
            self.bd_addr.copy_from_slice(addr.get(1..7).ok_or(BtError::BadFrame)?);
        }
        let bufs = self.command(HCI_READ_BUFFER_SIZE, &[])?;
        if bufs.len() < 8 {
            return Err(BtError::BadFrame);
        }
        // An ACL size or count of 0 would stall every send: take the smallest the spec allows.
        self.acl_mtu = le16(&bufs, 1).max(27);
        self.acl_slots = le16(&bufs, 4).max(1);
        self.credits = self.acl_slots;
        self.le_mtu = self.acl_mtu;
        self.command(HCI_SET_EVENT_MASK, &EVENT_MASK.to_le_bytes())?;
        self.command(HCI_WRITE_INQUIRY_MODE, &[0x02])?; // results with EIR
        self.command(HCI_WRITE_SIMPLE_PAIRING_MODE, &[1])?;
        self.command(HCI_WRITE_CLASS_OF_DEVICE, &CLASS_OF_DEVICE.to_le_bytes()[..3])?;
        if self.transport.supports_le() {
            // A Classic-only controller refuses the LE commands: it stays Classic-only.
            match self.init_le() {
                Ok(()) => self.le_enabled = true,
                Err(BtError::Hci { .. }) => {}
                r => r?,
            }
        }
        self.command(HCI_WRITE_SCAN_ENABLE, &[0x02])?; // page scan: connectable, not discoverable
        Ok(())
    }

    fn init_le(&mut self) -> Result<(), BtError> {
        self.command(HCI_WRITE_LE_HOST_SUPPORT, &[1, 0])?;
        self.command(HCI_LE_SET_EVENT_MASK, &LE_EVENT_MASK.to_le_bytes())?;
        let le = self.command(HCI_LE_READ_BUFFER_SIZE, &[])?;
        if le.len() >= 4 && le[3] > 0 {
            self.le_mtu = le16(&le, 1).max(27);
            self.le_slots = u16::from(le[3]);
            self.le_credits = self.le_slots;
        }
        Ok(())
    }

    pub fn bd_addr(&self) -> [u8; 6] {
        self.bd_addr
    }
    pub fn transport(&self) -> &T {
        &self.transport
    }
    pub fn transport_mut(&mut self) -> &mut T {
        &mut self.transport
    }
    pub fn acl_mtu(&self) -> u16 {
        self.acl_mtu
    }
    pub fn le_enabled(&self) -> bool {
        self.le_enabled
    }
    pub fn links(&self) -> &[Link] {
        &self.links
    }
    /// LE links: handle, address, encrypted.
    pub fn le_links(&self) -> impl Iterator<Item = Link> + '_ {
        self.le.iter().map(|l| Link { handle: l.handle, addr: l.addr, encrypted: l.encrypted })
    }
    /// The GATT client of an LE link.
    pub fn hogp(&self, handle: u16) -> Option<&HogpClient> {
        self.le.iter().find(|l| l.handle == handle).map(|l| &l.hogp)
    }
    pub fn smp_state(&self, handle: u16) -> Option<SmpState> {
        self.le.iter().find(|l| l.handle == handle).map(|l| l.smp.state())
    }
    /// The HID decoder of a Classic link.
    pub fn hid(&self, handle: u16) -> Option<&BtHid> {
        self.hid.iter().find(|(h, _)| *h == handle).map(|(_, h)| h)
    }
    pub fn a2dp_state(&self) -> A2dpState {
        self.a2dp.state()
    }
    pub fn a2dp_config(&self) -> Option<a2dp_sbc::SbcConfig> {
        self.a2dp.config()
    }
    pub fn l2cap_dropped(&self) -> u32 {
        self.l2cap.dropped
    }
    pub fn paired(&self) -> &[PairedDevice] {
        &self.paired
    }
    pub fn discovered(&self) -> impl Iterator<Item = &DiscoveredDevice> {
        self.discovered.iter()
    }

    /// Hands the events for the user (discoveries, passkeys, pairings) to `f`, oldest first.
    pub fn drain_ui_events(&mut self, f: &mut impl FnMut(BtUiEvent)) {
        while let Some(e) = self.ui.pop_front() {
            f(e);
        }
    }

    /// Lets new devices pair (and makes this host discoverable) until called with `false`.
    pub fn allow_pairing(&mut self, allowed: bool) -> Result<(), BtError> {
        self.pairing_allowed = allowed;
        self.command(HCI_WRITE_SCAN_ENABLE, &[if allowed { 0x03 } else { 0x02 }]).map(|_| ())
    }

    pub fn set_pairing_mode(&mut self, mode: PairingMode) {
        self.pairing_mode = mode;
    }

    /// Keep stored bonds intact on dual-boot reconnects. Decline incoming Classic links
    /// without a link key unless pairing is authorized for the peer.
    pub fn set_preserve_bonds(&mut self, preserve: bool) {
        self.preserve_bonds = preserve;
    }

    pub fn preserve_bonds(&self) -> bool {
        self.preserve_bonds
    }

    fn has_paired(&self, addr: BdAddr) -> bool {
        self.paired.iter().any(|p| p.addr == addr)
    }

    fn may_pair(&self, addr: BdAddr) -> bool {
        self.pairing_target == Some(addr)
            || (self.pairing_allowed && (!self.preserve_bonds || !self.has_paired(addr)))
    }

    /// Link keys of paired devices, for the OS to keep across boots.
    pub fn link_keys(&self) -> &[(BdAddr, [u8; 16])] {
        &self.link_keys
    }

    fn link_key(&self, addr: BdAddr) -> Option<&[u8; 16]> {
        self.link_keys.iter().find(|(a, _)| *a == addr).map(|(_, key)| key)
    }

    pub fn add_link_key(&mut self, addr: BdAddr, key: [u8; 16]) {
        self.link_keys.retain(|(a, _)| *a != addr);
        self.link_keys.push((addr, key));
    }

    fn identity_of(&self, addr: BdAddr) -> Option<DeviceIdentity> {
        // A partial import must not mask a complete inquiry result or suppress SDP.
        let complete = |id: &DeviceIdentity| id.vendor_id != 0 && id.product_id != 0;
        self.paired.iter().filter(|p| p.addr == addr).map(|p| p.identity).find(complete)
            .or_else(|| self.discovered.iter().find(|d| d.addr == addr).and_then(|d| d.identity).filter(complete))
    }

    /// Updates (or adds) what is known of a device; `true` when that changed it.
    fn remember(&mut self, addr: BdAddr, f: impl FnOnce(&mut DiscoveredDevice)) -> bool {
        let at = match self.discovered.iter().position(|d| d.addr == addr) {
            Some(at) => at,
            None => {
                if self.discovered.len() == MAX_DISCOVERED {
                    self.discovered.pop_front();
                }
                self.discovered.push_back(DiscoveredDevice { addr, le_addr_type: None, cod: 0, rssi: 0, name: [0; 32], name_len: 0, identity: None, hid: false });
                self.discovered.len() - 1
            }
        };
        let before = self.discovered[at];
        f(&mut self.discovered[at]);
        let d = &mut self.discovered[at];
        let changed = (d.le_addr_type, d.cod, d.name, d.identity, d.hid) != (before.le_addr_type, before.cod, before.name, before.identity, before.hid);
        changed || before.rssi == 0 && d.rssi != 0
    }

    /// A device's name, identity and services from its EIR or advertising data.
    fn discovered_from(&mut self, addr: BdAddr, le: Option<u8>, cod: u32, rssi: i8, data: &[u8]) {
        let (name, identity) = sdp::parse_eir_fields(data);
        let hid = (cod >> 8) & 0x1F == COD_MAJOR_PERIPHERAL || sdp::eir_has_uuid16(data, UUID_HID_CLASSIC) || sdp::eir_has_uuid16(data, hogp::SVC_HID);
        let changed = self.remember(addr, |d| {
            (d.le_addr_type, d.rssi, d.hid) = (le, rssi, d.hid || hid);
            if cod != 0 {
                d.cod = cod;
            }
            if let Some(name) = name {
                (d.name, d.name_len) = name32(name);
            }
            d.identity = identity.or(d.identity);
        });
        if changed {
            let d = *self.discovered.iter().find(|d| d.addr == addr).unwrap();
            self.ui.push_back(BtUiEvent::Discovered(d));
        }
    }

    fn send_command(&mut self, opcode: u16, params: &[u8]) -> Result<(), BtError> {
        Ok(self.transport.send_cmd(&command_packet(opcode, params))?)
    }

    /// Sends a command and waits for its Command Complete (its return parameters) or Command
    /// Status (empty). Other events keep their order and are handled by the next poll.
    pub fn command(&mut self, opcode: u16, params: &[u8]) -> Result<Vec<u8>, BtError> {
        self.send_command(opcode, params)?;
        let (mut empty, mut seen) = (0, self.events.len());
        loop {
            while seen < self.events.len() {
                let answer = match parse_event(&self.events[seen]) {
                    Some(HciEvent::CommandComplete { opcode: op, ret }) if op == opcode => Some(ret.first().map_or(Ok(()), |&s| if s == 0 { Ok(()) } else { Err(s) }).map(|()| ret.to_vec())),
                    Some(HciEvent::CommandStatus { status, opcode: op }) if op == opcode => Some(if status == 0 { Ok(Vec::new()) } else { Err(status) }),
                    _ => None,
                };
                if let Some(answer) = answer {
                    self.events.remove(seen);
                    return answer.map_err(|status| BtError::Hci { opcode, status });
                }
                seen += 1;
                if seen > CMD_MAX_OTHER_EVENTS {
                    return Err(BtError::Timeout { opcode });
                }
            }
            let events = &mut self.events;
            if self.transport.poll_events(CMD_TIMEOUT_MS, 1, &mut |e| events.push_back(e.to_vec()))? == 0 {
                empty += 1;
                if empty >= CMD_EMPTY_READS {
                    return Err(BtError::Timeout { opcode });
                }
            }
        }
    }

    /// Looks for Classic devices for about `length` x 1.28 s; each answer comes as
    /// [`BtUiEvent::Discovered`], the end as [`BtUiEvent::InquiryComplete`].
    pub fn start_inquiry(&mut self, length: u8) -> Result<(), BtError> {
        let p = [GIAC[0], GIAC[1], GIAC[2], length.clamp(1, 0x30), 0];
        self.command(HCI_INQUIRY, &p).map(|_| ())
    }

    pub fn stop_inquiry(&mut self) -> Result<(), BtError> {
        self.command(HCI_INQUIRY_CANCEL, &[]).map(|_| ())
    }

    /// Pairs the Classic HID device the user picked: it may pair even while pairing is closed.
    pub fn pair_hid(&mut self, addr: BdAddr) -> Result<(), BtError> {
        self.connect_hid(addr)?;
        self.pairing_target = Some(addr);
        Ok(())
    }

    /// Connects a Classic HID device; its channels open once the link is encrypted (after an
    /// SDP Device ID query when its identity is unknown).
    pub fn connect_hid(&mut self, addr: BdAddr) -> Result<(), BtError> {
        if let Some(link) = self.links.iter().find(|l| l.addr == addr).copied() {
            if !self.host_hid.contains(&link.handle) {
                self.host_hid.push(link.handle);
            }
            if link.encrypted {
                self.hid_started.retain(|&h| h != link.handle);
                self.start_hid_setup(link.handle);
            }
            return self.flush_acl();
        }
        if self.connecting.is_some() {
            if !self.pending_hid.contains(&addr) {
                self.pending_hid.push_back(addr);
            }
            return Ok(());
        }
        self.create_connection(addr, Purpose::Hid)
    }

    fn create_connection(&mut self, addr: BdAddr, purpose: Purpose) -> Result<(), BtError> {
        self.connecting = Some((addr, purpose));
        let mut p = addr.to_vec();
        p.extend_from_slice(&[0x18, 0xCC, 0x01, 0x00, 0x00, 0x00, 0x01]); // DM1..DH5, R1, no clock offset, role switch allowed
        let sent = self.command(HCI_CREATE_CONNECTION, &p).map(|_| ());
        if sent.is_err() {
            self.connecting = None;
        }
        sent
    }

    /// Connects to an A2DP sink (headphones, a speaker) and sets up the stream; it is ready when
    /// [`Self::a2dp_state`] is `Streaming`.
    pub fn connect_a2dp(&mut self, addr: BdAddr) -> Result<(), BtError> {
        self.a2dp.reset();
        if let Some(link) = self.links.iter().find(|l| l.addr == addr) {
            let (handle, encrypted) = (link.handle, link.encrypted);
            self.a2dp_handle = Some(handle);
            if encrypted {
                self.l2cap.connect(handle, PSM_AVDTP);
            }
            return self.flush_acl();
        }
        self.create_connection(addr, Purpose::A2dp)
    }

    /// Releases every key and button held, before the controller is given up.
    pub fn release_input(&mut self, on_input: &mut impl FnMut(VirtioInputEvent)) {
        for (_, hid) in &mut self.hid {
            hid.release_all(on_input);
        }
        for l in &mut self.le {
            l.hogp.hid_mut().release_all(on_input);
        }
    }

    /// [`Self::poll_at`] for callers without a clock: each poll stands for 8 ms.
    pub fn poll(&mut self, on_input: &mut impl FnMut(VirtioInputEvent)) -> Result<(), BtError> {
        self.poll_at(self.now_ms.wrapping_add(POLL_MS), on_input)
    }

    /// Paging another sleeping device can stall reports from a working keyboard or pointer.
    /// Only filter automatic Classic pages; a user request or a peer's own page still wins.
    fn next_classic_reconnect(&mut self, now_ms: u32) -> Option<BdAddr> {
        let kind = |addr| {
            let p = self.paired.iter().find(|p| p.addr == addr && !p.is_ble())?;
            hid_kind(p.identity, p.cod)
        };
        self.reconnect.next_due_if(now_ms, |addr| {
            let Some(want) = kind(addr) else { return true };
            !self.links.iter().any(|link| {
                (self.authenticating.contains(&link.handle) || (link.encrypted && self.hid_started.contains(&link.handle)))
                    && kind(link.addr) == Some(want)
            })
        })
    }

    /// Takes the controller's events and ACL data, dispatches L2CAP, emits HID input events
    /// (timed at `now_ms`, a monotonic millisecond clock), runs the reconnect and SDP timers,
    /// and sends what the credits allow.
    pub fn poll_at(&mut self, now_ms: u32, on_input: &mut impl FnMut(VirtioInputEvent)) -> Result<(), BtError> {
        let dt = now_ms.wrapping_sub(self.now_ms).min(100);
        self.now_ms = now_ms;
        let events = &mut self.events;
        self.transport.poll_events(0, POLL_TRANSFERS, &mut |e| events.push_back(e.to_vec()))?;
        while let Some(e) = self.events.pop_front() {
            self.on_event(&e, on_input)?;
        }
        let mut acl: Vec<Vec<u8>> = Vec::new();
        self.transport.poll_acl(0, POLL_TRANSFERS, &mut |p| acl.push(p.to_vec()))?;
        let mut l2 = Vec::new();
        for p in &acl {
            match parse_acl(p) {
                Some((h, data)) => self.l2cap.on_acl(h.handle, h.pb, data, &mut l2),
                None => self.l2cap.dropped += 1,
            }
        }
        for ev in l2 {
            self.on_l2cap(ev, on_input)?;
        }
        let mut broken = Vec::new();
        for (handle, hid) in &mut self.hid {
            hid.release_motion_at(now_ms, on_input);
            hid.tick_momentum(dt, on_input);
            // Handle both orders: a peer may open the interrupt channel
            // before or after its SET_PROTOCOL handshake. Never stall input.
            if let Some((cid, enable)) = hid.pending_enable(now_ms) {
                if !self.l2cap.channel(cid).is_some_and(|c| c.open_for(*handle, PSM_HID_CONTROL)) {
                    hid.finish_control(cid);
                } else if self.links.iter().any(|l| l.handle == *handle && l.encrypted)
                    && self.l2cap.channels().iter().any(|c| c.open_for(*handle, PSM_HID_INTERRUPT))
                {
                    hid.finish_control(cid);
                    if self.l2cap.send(cid, enable).is_err() {
                        broken.push(*handle);
                    }
                }
            }
        }
        for handle in broken {
            self.drop_link(handle, ERR_REMOTE_USER_TERMINATED)?;
        }
        for l in &mut self.le {
            l.hogp.hid_mut().tick_momentum(dt, on_input);
        }
        let late: Vec<SdpQuery> = self.sdp.iter().copied().filter(|q| now_ms.wrapping_sub(q.since_ms) >= SDP_TIMEOUT_MS).collect();
        for q in late {
            self.l2cap.disconnect(q.cid);
            self.finish_sdp(q.handle)?;
        }
        if self.connecting.is_none() {
            if let Some(addr) = self.pending_hid.pop_front() {
                self.connect_hid(addr)?;
            } else if let Some(addr) = self.next_classic_reconnect(now_ms) {
                match self.connect_hid(addr) {
                    // The controller refused the page (busy, already connected): a failed attempt.
                    Err(BtError::Hci { .. }) => self.reconnect.on_result(addr, false, now_ms),
                    r => r?,
                }
            }
        }
        if self.le_enabled && self.le_connecting.is_none() {
            if let Some(addr) = self.le_reconnect.next_due(now_ms) {
                let addr_type = self.paired.iter().find_map(|p| match (p.addr == addr, p.bond) {
                    (true, BondTransport::Ble { addr_type, .. }) => Some(addr_type),
                    _ => None,
                });
                if let Some(addr_type) = addr_type {
                    if self.le_auto_scan {
                        self.le_auto_scan = false;
                        let _ = self.send_command(HCI_LE_SET_SCAN_ENABLE, &[0x00, 0x00]);
                    }
                    match self.connect_le(addr, addr_type) {
                        Ok(()) => self.le_connecting = Some(addr),
                        Err(BtError::Hci { .. }) => self.le_reconnect.on_result(addr, false, now_ms),
                        Err(e) => return Err(e),
                    }
                } else {
                    self.le_reconnect.connected(addr);
                }
            }
        }
        self.flush_acl()
    }

    /// Encodes 128-frame (or multiples of 128) 48 kHz stereo `i16` PCM via SBC and transmits over A2DP RTP/L2CAP.
    ///
    /// Returns the stereo frames consumed; a tail shorter than 128 frames is left for the next
    /// call. The rate is the negotiated one ([`Self::a2dp_config`]): 48 kHz unless the sink only
    /// takes 44.1 kHz.
    pub fn send_a2dp_pcm(&mut self, pcm_interleaved_s16: &[i16]) -> Result<usize, BtError> {
        let cid = self.a2dp.media_cid.ok_or(BtError::NotStreaming)?;
        let mut packets = Vec::new();
        let consumed = self.a2dp.encode(pcm_interleaved_s16, &mut packets)?;
        for p in packets {
            self.l2cap.send(cid, &p).map_err(BtError::L2cap)?;
        }
        self.flush_acl()?;
        Ok(consumed)
    }

    /// Closes one link: what its peer does wrong ends no other one. The rest follows its
    /// Disconnection Complete.
    fn drop_link(&mut self, handle: u16, reason: u8) -> Result<(), BtError> {
        self.send_command(HCI_DISCONNECT, &[handle as u8, (handle >> 8) as u8, reason])
    }

    fn is_le(&self, handle: u16) -> bool {
        self.le.iter().any(|l| l.handle == handle)
    }

    fn credits_of(&mut self, le: bool) -> &mut u16 {
        if le && self.le_slots > 0 {
            &mut self.le_credits
        } else {
            &mut self.credits
        }
    }

    /// Fragments queued L2CAP PDUs into ACL packets and sends as many as there are credits.
    fn flush_acl(&mut self) -> Result<(), BtError> {
        while let Some((handle, pdu)) = self.l2cap.tx.pop_front() {
            let le = self.is_le(handle);
            let mtu = usize::from(if le { self.le_mtu } else { self.acl_mtu });
            // LE links carry no automatically-flushable data.
            let first = if le { PB_FIRST_NON_FLUSHABLE } else { PB_FIRST_FLUSHABLE };
            for (i, part) in pdu.chunks(mtu).enumerate() {
                self.acl_out.push_back((le, acl_packet(handle, if i == 0 { first } else { PB_CONTINUING }, part)));
            }
        }
        while let Some(&(le, _)) = self.acl_out.front() {
            if *self.credits_of(le) == 0 || !self.transport.send_acl(&self.acl_out[0].1)? {
                break; // retried on the next poll
            }
            self.acl_out.pop_front();
            *self.credits_of(le) -= 1;
        }
        Ok(())
    }

    fn on_event(&mut self, e: &[u8], on_input: &mut impl FnMut(VirtioInputEvent)) -> Result<(), BtError> {
        let Some(ev) = parse_event(e) else { return Ok(()) };
        match ev {
            HciEvent::ConnectionRequest { addr, class, link_type: LINK_ACL } => {
                let mut p = addr.to_vec();
                // A peer may still hold the other OS's key. Decline before authentication
                // would tell it that this host has no matching key.
                if self.preserve_bonds && self.link_key(addr).is_none() && !self.may_pair(addr) {
                    p.push(ERR_REJECTED_SECURITY);
                    return self.send_command(HCI_REJECT_CONNECTION_REQUEST, &p);
                }
                self.remember(addr, |d| d.cod = class);
                p.push(0x00); // become central: the host leads the piconet
                self.send_command(HCI_ACCEPT_CONNECTION_REQUEST, &p)?;
            }
            HciEvent::ConnectionComplete { status, handle, addr, link_type: LINK_ACL } => {
                let ours = self.connecting.filter(|(a, _)| *a == addr).map(|(_, p)| p);
                if ours.is_some() {
                    self.connecting = None;
                }
                if status != 0 {
                    if self.pairing_target == Some(addr) {
                        self.pairing_target = None;
                        self.ui.push_back(BtUiEvent::PairingFailed { addr, status });
                    }
                    return match ours {
                        Some(Purpose::A2dp) => Err(BtError::Hci { opcode: HCI_CREATE_CONNECTION, status }),
                        Some(Purpose::Hid) => {
                            self.reconnect.on_result(addr, false, self.now_ms);
                            Ok(())
                        }
                        None => Ok(()),
                    };
                }
                if ours != Some(Purpose::A2dp) && self.link_key(addr).is_some() {
                    self.authenticating.push(handle);
                }
                self.reconnect.connected(addr);
                self.links.retain(|l| l.handle != handle);
                self.links.push(Link { handle, addr, encrypted: false });
                self.l2cap.set_secure(handle, false);
                self.send_command(HCI_AUTHENTICATION_REQUESTED, &handle.to_le_bytes())?;
                match ours {
                    Some(Purpose::A2dp) => self.a2dp_handle = Some(handle),
                    Some(Purpose::Hid) => self.host_hid.push(handle),
                    None => {}
                }
            }
            HciEvent::DisconnectionComplete { status: 0, handle, .. } => {
                if self.pairing_target.is_some_and(|addr| {
                    self.links.iter().any(|l| l.handle == handle && l.addr == addr)
                        || self.le.iter().any(|l| l.handle == handle && l.addr == addr)
                }) {
                    self.pairing_target = None;
                }
                let mut l2 = Vec::new();
                self.l2cap.on_link_down(handle, &mut l2);
                for ev in l2 {
                    self.on_l2cap(ev, on_input)?;
                }
                if let Some(at) = self.hid.iter().position(|(h, _)| *h == handle) {
                    self.hid[at].1.release_all(on_input);
                    self.hid.remove(at);
                }
                if let Some(at) = self.le.iter().position(|l| l.handle == handle) {
                    let mut l = self.le.remove(at);
                    l.hogp.hid_mut().release_all(on_input);
                    self.ui.push_back(BtUiEvent::Disconnected { addr: l.addr });
                }
                if let Some(l) = self.links.iter().find(|l| l.handle == handle) {
                    self.ui.push_back(BtUiEvent::Disconnected { addr: l.addr });
                }
                self.links.retain(|l| l.handle != handle);
                self.host_hid.retain(|&h| h != handle);
                self.authenticating.retain(|&h| h != handle);
                self.hid_started.retain(|&h| h != handle);
                self.sdp.retain(|q| q.handle != handle);
                self.acl_out.retain(|(_, p)| le16(p, 0) & 0x0FFF != handle);
            }
            HciEvent::AuthenticationComplete { status: 0, handle } => {
                self.send_command(HCI_SET_CONNECTION_ENCRYPTION, &[handle as u8, (handle >> 8) as u8, 1])?;
            }
            HciEvent::AuthenticationComplete { status, handle } => {
                self.authenticating.retain(|&h| h != handle);
                if let Some(addr) = self.pairing_target.filter(|&addr| self.links.iter().any(|l| l.handle == handle && l.addr == addr)) {
                    self.pairing_target = None;
                    self.ui.push_back(BtUiEvent::PairingFailed { addr, status });
                }
                if self.links.iter().any(|l| l.handle == handle) {
                    self.drop_link(handle, ERR_AUTHENTICATION_FAILURE)?;
                }
            }
            HciEvent::EncryptionChange { status, handle, enabled } => {
                self.on_encryption(handle, status == 0 && enabled);
                if status != 0 && self.links.iter().any(|l| l.handle == handle) {
                    self.drop_link(handle, ERR_AUTHENTICATION_FAILURE)?;
                }
            }
            HciEvent::EncryptionKeyRefresh { status: 0, handle } => self.on_encryption(handle, true),
            HciEvent::NumCompletedPackets { pairs } => {
                for (handle, n) in completed_pairs(pairs) {
                    let le = self.is_le(handle);
                    let slots = if le && self.le_slots > 0 { self.le_slots } else { self.acl_slots };
                    let c = self.credits_of(le);
                    *c = c.saturating_add(n).min(slots);
                }
            }
            HciEvent::LinkKeyRequest { addr } => match self.link_key(addr) {
                Some(key) => {
                    let p = [&addr[..], &key[..]].concat();
                    self.send_command(HCI_LINK_KEY_REQUEST_REPLY, &p)?;
                }
                None => self.send_command(HCI_LINK_KEY_REQUEST_NEGATIVE_REPLY, &addr)?,
            },
            HciEvent::LinkKeyNotification { addr, key, key_type } => {
                let unchanged = self.paired.iter().any(|p| {
                    p.addr == addr && matches!(p.bond, BondTransport::BrEdr { link_key, .. } if link_key == key)
                });
                if self.preserve_bonds && !self.may_pair(addr) { return Ok(()); }
                if !unchanged {
                    self.add_link_key(addr, key);
                    self.upsert_paired(addr, BondTransport::BrEdr { link_key: key, key_type });
                }
                if self.pairing_target == Some(addr) {
                    self.pairing_target = None;
                }
                self.ui.push_back(BtUiEvent::Paired { addr });
            }
            HciEvent::PinCodeRequest { addr } => self.send_command(HCI_PIN_CODE_REQUEST_NEGATIVE_REPLY, &addr)?,
            HciEvent::IoCapabilityRequest { addr } => {
                let mut p = addr.to_vec();
                if self.may_pair(addr) {
                    p.extend_from_slice(match self.pairing_mode {
                        PairingMode::JustWorks => &[0x03, 0x00, 0x04], // NoInputNoOutput, no OOB data, general bonding
                        PairingMode::DisplayPasskey => &[0x01, 0x00, 0x05], // DisplayYesNo, MITM + general bonding
                    });
                    self.send_command(HCI_IO_CAPABILITY_REQUEST_REPLY, &p)?;
                } else {
                    p.push(ERR_PAIRING_NOT_ALLOWED);
                    self.send_command(HCI_IO_CAPABILITY_REQUEST_NEGATIVE_REPLY, &p)?;
                }
            }
            HciEvent::UserConfirmationRequest { addr, .. } => {
                let op = if self.may_pair(addr) { HCI_USER_CONFIRMATION_REQUEST_REPLY } else { HCI_USER_CONFIRMATION_REQUEST_NEGATIVE_REPLY };
                self.send_command(op, &addr)?;
            }
            // This host shows passkeys; it has none to type.
            HciEvent::UserPasskeyRequest { addr } => self.send_command(HCI_USER_PASSKEY_REQUEST_NEGATIVE_REPLY, &addr)?,
            HciEvent::UserPasskeyNotification { addr, passkey } if self.may_pair(addr) => self.ui.push_back(BtUiEvent::PasskeyNotify { addr, passkey }),
            HciEvent::SimplePairingComplete { status, addr } if status != 0 => {
                if self.pairing_target == Some(addr) {
                    self.pairing_target = None;
                }
                self.ui.push_back(BtUiEvent::PairingFailed { addr, status });
            }
            HciEvent::ExtendedInquiryResult { addr, class, rssi, eir } => self.discovered_from(addr, None, class, rssi, eir),
            HciEvent::InquiryComplete { .. } => self.ui.push_back(BtUiEvent::InquiryComplete),
            HciEvent::LeAdvertisingReport { count, reports } => {
                for r in adv_reports(count, reports) {
                    self.discovered_from(r.addr, Some(r.addr_type), 0, r.rssi, r.data);
                    if self.le_auto_scan && self.le_connecting.is_none() && !self.le.iter().any(|l| l.addr == r.addr) {
                        let bonded_le = self.paired.iter().find_map(|p| match (p.addr == r.addr && p.auto_connect, p.bond) {
                            (true, BondTransport::Ble { addr_type, .. }) => Some(addr_type),
                            _ => None,
                        });
                        if let Some(addr_type) = bonded_le {
                            self.le_auto_scan = false;
                            let _ = self.send_command(HCI_LE_SET_SCAN_ENABLE, &[0x00, 0x00]);
                            let _ = self.le_start_connect_async(r.addr, addr_type);
                        }
                    }
                }
            }
            HciEvent::LeConnectionComplete { status, handle, addr, addr_type, .. } => self.on_le_connected(status, handle, addr, addr_type)?,
            _ => {}
        }
        Ok(())
    }

    fn on_encryption(&mut self, handle: u16, on: bool) {
        if let Some(l) = self.le.iter_mut().find(|l| l.handle == handle) {
            l.encrypted = on;
            if on {
                l.smp.on_encrypted();
                let mut tx = Vec::new();
                l.hogp.start(&mut tx);
                for pdu in tx {
                    self.l2cap.send_fixed(handle, CID_ATT, &pdu);
                }
            }
            return;
        }
        if let Some(l) = self.links.iter_mut().find(|l| l.handle == handle) {
            self.authenticating.retain(|&h| h != handle);
            l.encrypted = on;
            self.l2cap.set_secure(handle, on);
            if on {
                self.start_hid_setup(handle);
                let audio_known = self.l2cap.channels().iter().any(|c| c.handle == handle && c.psm == PSM_AVDTP);
                if self.a2dp_handle == Some(handle) && !audio_known {
                    self.l2cap.connect(handle, PSM_AVDTP);
                }
            }
        }
    }

    /// An encrypted Classic link of a HID device: ask its Device ID when unknown, then (when
    /// this host connected it for HID) open its control channel.
    fn start_hid_setup(&mut self, handle: u16) {
        let Some(addr) = self.links.iter().find(|l| l.handle == handle).map(|l| l.addr) else { return };
        let host = self.host_hid.contains(&handle);
        let peripheral = self.discovered.iter().any(|d| d.addr == addr && (d.hid || (d.cod >> 8) & 0x1F == COD_MAJOR_PERIPHERAL))
            || self.paired.iter().any(|p| {
                p.addr == addr
                    && !p.is_ble()
                    && ((p.cod >> 8) & 0x1F == COD_MAJOR_PERIPHERAL
                        || identify_apple_magic(p.identity.vendor_id, p.identity.product_id).is_some())
            });
        if self.hid_started.contains(&handle) || !(host || peripheral) {
            return;
        }
        self.hid_started.push(handle);
        if self.identity_of(addr).is_none() {
            let cid = self.l2cap.connect(handle, PSM_SDP);
            let tid = self.next_tid;
            self.next_tid = self.next_tid.wrapping_add(1).max(1);
            self.sdp.push(SdpQuery { handle, cid, tid, since_ms: self.now_ms });
        } else if host {
            self.l2cap.connect(handle, PSM_HID_CONTROL);
        }
    }

    /// The SDP query of `handle` is over (answered, refused or timed out): open HID, and give
    /// a device already open the decoder its identity calls for.
    fn finish_sdp(&mut self, handle: u16) -> Result<(), BtError> {
        let Some(at) = self.sdp.iter().position(|q| q.handle == handle) else { return Ok(()) };
        self.sdp.remove(at);
        let Some(addr) = self.links.iter().find(|l| l.handle == handle).map(|l| l.addr) else { return Ok(()) };
        let model = self.identity_of(addr).and_then(|id| identify_apple_magic(id.vendor_id, id.product_id));
        let control = self.l2cap.channels().iter().find(|c| c.open_for(handle, PSM_HID_CONTROL)).map(|c| c.local_cid);
        if let Some((_, hid)) = self.hid.iter_mut().find(|(h, _)| *h == handle).filter(|(_, h)| h.model() != model) {
            *hid = BtHid::new_for_device(model);
            if let Some(cid) = control {
                self.start_hid_control(handle, cid)?;
            }
        }
        let control_known = self.l2cap.channels().iter().any(|c| c.handle == handle && c.psm == PSM_HID_CONTROL);
        if self.host_hid.contains(&handle) && !control_known {
            self.l2cap.connect(handle, PSM_HID_CONTROL);
        }
        Ok(())
    }

    fn start_hid_control(&mut self, handle: u16, cid: u16) -> Result<(), BtError> {
        // All fragments in this poll have already reached L2CAP. The peer
        // can close the channel in the very batch in which it opened it.
        if !self.l2cap.channel(cid).is_some_and(|c| c.open_for(handle, PSM_HID_CONTROL)) {
            return Ok(());
        }
        let now = self.now_ms;
        if let Some(protocol) = self.hid_for(handle).begin_control(cid, now) {
            if self.l2cap.send(cid, &protocol).is_err() {
                return self.drop_link(handle, ERR_REMOTE_USER_TERMINATED);
            }
        }
        Ok(())
    }

    fn hid_for(&mut self, handle: u16) -> &mut BtHid {
        let at = match self.hid.iter().position(|(h, _)| *h == handle) {
            Some(at) => at,
            None => {
                let addr = self.links.iter().find(|l| l.handle == handle).map(|l| l.addr);
                let model = addr.and_then(|a| self.identity_of(a)).and_then(|id| identify_apple_magic(id.vendor_id, id.product_id));
                self.hid.push((handle, BtHid::new_for_device(model)));
                self.hid.len() - 1
            }
        };
        &mut self.hid[at].1
    }

    fn a2dp_act(&mut self, action: Option<A2dpAction>) {
        let (Some(handle), Some(cid)) = (self.a2dp_handle, self.a2dp.signaling_cid) else { return };
        match action {
            Some(A2dpAction::Send(msg)) => {
                // The signaling channel is open: a send can only fail on a message longer than
                // the peer's MTU, which these short commands never are.
                let _ = self.l2cap.send(cid, &msg);
            }
            Some(A2dpAction::OpenMediaChannel) => {
                self.l2cap.connect(handle, PSM_AVDTP);
            }
            None => {}
        }
    }

    fn on_l2cap(&mut self, ev: L2capEvent, on_input: &mut impl FnMut(VirtioInputEvent)) -> Result<(), BtError> {
        match ev {
            L2capEvent::FixedData { handle, cid, payload } => self.on_fixed(handle, cid, &payload, on_input)?,
            L2capEvent::Opened { handle, psm: PSM_SDP, local_cid } => {
                if let Some(q) = self.sdp.iter().find(|q| q.cid == local_cid) {
                    let req = sdp::did_request(q.tid);
                    if self.l2cap.send(local_cid, &req).is_err() {
                        return self.drop_link(handle, ERR_REMOTE_USER_TERMINATED);
                    }
                } else {
                    self.l2cap.disconnect(local_cid);
                }
            }
            L2capEvent::Data { handle, psm: PSM_SDP, local_cid, payload } => {
                let Some(q) = self.sdp.iter().find(|q| q.cid == local_cid).copied() else { return Ok(()) };
                if let (Ok(id), Some(addr)) = (sdp::parse_did_response(&payload, q.tid), self.links.iter().find(|l| l.handle == handle).map(|l| l.addr)) {
                    self.remember(addr, |d| d.identity = Some(id));
                    if let Some(at) = self.paired.iter().position(|p| p.addr == addr) {
                        if self.paired[at].identity != id {
                            self.paired[at].identity = id;
                            self.save_paired();
                        }
                    }
                }
                self.l2cap.disconnect(local_cid);
                self.finish_sdp(handle)?;
            }
            L2capEvent::Refused { handle, psm: PSM_SDP, .. } | L2capEvent::Closed { handle, psm: PSM_SDP, .. } => self.finish_sdp(handle)?,
            L2capEvent::Opened { handle, psm: PSM_HID_CONTROL, local_cid } => {
                self.start_hid_control(handle, local_cid)?;
                let interrupt_known = self.l2cap.channels().iter().any(|c| c.handle == handle && c.psm == PSM_HID_INTERRUPT);
                if self.host_hid.contains(&handle) && !interrupt_known {
                    self.l2cap.connect(handle, PSM_HID_INTERRUPT);
                }
            }
            L2capEvent::Opened { handle, psm: PSM_HID_INTERRUPT, .. } => {
                self.hid_for(handle);
                if let Some(addr) = self.links.iter().find(|l| l.handle == handle).map(|l| l.addr) {
                    let identity = self.identity_of(addr);
                    self.ui.push_back(BtUiEvent::HidReady { addr, identity });
                }
            }
            L2capEvent::Opened { handle, psm: PSM_AVDTP, local_cid } => {
                if self.a2dp_handle.is_none() {
                    self.a2dp_handle = Some(handle); // the sink connected first
                }
                if self.a2dp_handle != Some(handle) {
                    return Ok(());
                }
                if self.a2dp.signaling_cid.is_none() {
                    let msg = self.a2dp.on_signaling_open(local_cid);
                    self.a2dp_act(Some(A2dpAction::Send(msg)));
                } else if self.a2dp.media_cid.is_none() && self.a2dp.state() == A2dpState::OpeningMedia {
                    let mtu = self.l2cap.channel(local_cid).map_or(l2cap::LOCAL_MTU, |c| c.remote_mtu);
                    let msg = self.a2dp.on_media_open(local_cid, mtu);
                    self.a2dp_act(Some(A2dpAction::Send(msg)));
                }
            }
            L2capEvent::Data { handle, psm: PSM_HID_CONTROL, local_cid, payload } => {
                if self.links.iter().any(|l| l.handle == handle && l.encrypted) {
                    if let Some((_, hid)) = self.hid.iter_mut().find(|(h, _)| *h == handle) {
                        hid.control_reply(local_cid, &payload);
                    }
                }
            }
            L2capEvent::Data { handle, psm: PSM_HID_INTERRUPT, payload, .. } => {
                if self.links.iter().any(|l| l.handle == handle && l.encrypted) {
                    let now = self.now_ms;
                    self.hid_for(handle).on_classic_interrupt(&payload, now, on_input);
                }
            }
            L2capEvent::Data { psm: PSM_AVDTP, local_cid, payload, .. } if Some(local_cid) == self.a2dp.signaling_cid => {
                // A failed stream (no sink, refused) shows in `a2dp_state`; the link stays.
                if let Ok(action) = self.a2dp.on_signal(&payload) {
                    self.a2dp_act(action);
                }
            }
            L2capEvent::Closed { handle, psm: PSM_HID_CONTROL, local_cid } => {
                if let Some((_, hid)) = self.hid.iter_mut().find(|(h, _)| *h == handle) {
                    hid.finish_control(local_cid);
                }
            }
            L2capEvent::Closed { handle, psm: PSM_HID_INTERRUPT, .. } => {
                if let Some((_, hid)) = self.hid.iter_mut().find(|(h, _)| *h == handle) {
                    hid.release_all(on_input);
                }
            }
            L2capEvent::Closed { psm: PSM_AVDTP, local_cid, .. } if Some(local_cid) == self.a2dp.signaling_cid || Some(local_cid) == self.a2dp.media_cid => {
                self.a2dp.reset();
                self.a2dp_handle = None;
            }
            _ => {}
        }
        Ok(())
    }
}
