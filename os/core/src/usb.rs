//! USB as the xHCI driver needs it: the standard, hub and HID class requests, the descriptors
//! they return, and boot-protocol keyboard and mouse reports as input events (lane 5B).
//!
//! Everything here is a function of bytes a device sent: nothing allocates, waits or reaches
//! hardware, and no length a device names is trusted further than the bytes that came with it.
//!
//! Events are evdev-coded like the VirtIO input device's: a key or button is `EV_KEY` with
//! value 1 (down) or 0 (up), pointer motion is `EV_REL`, and one `EV_SYN` ends the events of
//! one report. Key repeat is not made here: it stays above the kernel.
//!
//! Cost: a keyboard report is at most 21 events (8 modifiers, 6 keys up, 6 keys down, the
//! `EV_SYN`) from two passes over 6 bytes; a mouse report is at most 8.
#![deny(unsafe_code)]

use crate::virtio::{VirtioInputEvent, EV_KEY, EV_REL, EV_SYN};

// --- requests ------------------------------------------------------------------------------------

pub const DESC_DEVICE: u8 = 1;
pub const DESC_CONFIG: u8 = 2;
pub const DESC_STRING: u8 = 0x03;
pub const DESC_INTERFACE: u8 = 4;
pub const DESC_ENDPOINT: u8 = 5;
pub const DESC_IAD: u8 = 0x0B;
pub const DESC_HID: u8 = 0x21;
pub const DESC_HID_REPORT: u8 = 0x22;
pub const DESC_CS_INTERFACE: u8 = 0x24;
pub const DESC_CS_ENDPOINT: u8 = 0x25;
/// The hub descriptor of a USB 2 hub, and of a USB 3 hub.
pub const DESC_HUB: u8 = 0x29;
pub const DESC_SS_HUB: u8 = 0x2A;
pub const DESC_SS_EP_COMPANION: u8 = 0x30;

// Standard USB class codes
pub const CLASS_AUDIO: u8 = 0x01;
pub const CLASS_CDC: u8 = 0x02;
pub const CLASS_HID: u8 = 3;
pub const CLASS_MSC: u8 = 0x08;
pub const CLASS_HUB: u8 = 9;
pub const CLASS_CDC_DATA: u8 = 0x0A;
pub const CLASS_VIDEO: u8 = 0x0E;
pub const CLASS_WIRELESS: u8 = 0xE0;
pub const CLASS_MISC: u8 = 0xEF;

pub const SUBCLASS_RF: u8 = 0x01;
pub const PROTO_BT: u8 = 0x01;

// Subclasses / protocols
pub const AUDIO_SUBCLASS_CONTROL: u8 = 0x01;
pub const AUDIO_SUBCLASS_STREAMING: u8 = 0x02;
pub const AUDIO_SUBCLASS_MIDI: u8 = 0x03;
pub const AUDIO_PROTO_UAC1: u8 = 0x00;
pub const AUDIO_PROTO_UAC2: u8 = 0x20;
pub const CDC_SUBCLASS_ACM: u8 = 0x02;
pub const CDC_SUBCLASS_ECM: u8 = 0x06;
pub const CDC_SUBCLASS_NCM: u8 = 0x0D;
pub const MSC_SUBCLASS_SCSI: u8 = 0x06;
pub const MSC_PROTO_BOT: u8 = 0x50;
pub const VIDEO_SUBCLASS_CONTROL: u8 = 0x01;
pub const VIDEO_SUBCLASS_STREAMING: u8 = 0x02;
pub const VIDEO_SUBCLASS_COLLECTION: u8 = 0x03;

pub const HID_SUBCLASS_BOOT: u8 = 1;
pub const HID_PROTOCOL_KEYBOARD: u8 = 1;
pub const HID_PROTOCOL_MOUSE: u8 = 2;

/// Hub port features (`SET_FEATURE` / `CLEAR_FEATURE` to a port).
pub const PORT_FEAT_RESET: u16 = 4;
pub const PORT_FEAT_POWER: u16 = 8;
pub const PORT_FEAT_C_CONNECTION: u16 = 16;
pub const PORT_FEAT_C_ENABLE: u16 = 17;
pub const PORT_FEAT_C_SUSPEND: u16 = 18;
pub const PORT_FEAT_C_OVER_CURRENT: u16 = 19;
pub const PORT_FEAT_C_RESET: u16 = 20;
pub const PORT_FEAT_C_LINK_STATE: u16 = 25;
pub const PORT_FEAT_C_CONFIG_ERROR: u16 = 26;
/// A warm reset of a USB 3 hub port, and its change bit.
pub const PORT_FEAT_BH_RESET: u16 = 28;
pub const PORT_FEAT_C_BH_RESET: u16 = 29;

/// Bits of `PortStatus::change` both hub generations share.
pub const PORT_CHANGE_CONNECTION: u16 = 1 << 0;
pub const PORT_CHANGE_RESET: u16 = 1 << 4;

/// USB 3 link states a port does not leave by itself: it needs a warm reset.
pub const LINK_INACTIVE: u8 = 6;
pub const LINK_COMPLIANCE: u8 = 10;

/// The eight bytes of a control transfer's setup stage.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SetupPacket {
    pub request_type: u8,
    pub request: u8,
    pub value: u16,
    pub index: u16,
    pub length: u16,
}

impl SetupPacket {
    pub const fn new(request_type: u8, request: u8, value: u16, index: u16, length: u16) -> Self {
        Self { request_type, request, value, index, length }
    }

    /// The packet as the little-endian word a Setup TRB carries it in.
    pub const fn to_u64(self) -> u64 {
        self.request_type as u64 | (self.request as u64) << 8 | (self.value as u64) << 16 | (self.index as u64) << 32 | (self.length as u64) << 48
    }

    pub const fn from_u64(v: u64) -> Self {
        Self { request_type: v as u8, request: (v >> 8) as u8, value: (v >> 16) as u16, index: (v >> 32) as u16, length: (v >> 48) as u16 }
    }

    /// The data stage, if any, goes from the device to the host.
    pub const fn device_to_host(&self) -> bool {
        self.request_type & 0x80 != 0
    }

    pub const fn get_descriptor(kind: u8, index: u8, length: u16) -> Self {
        Self::new(0x80, 6, (kind as u16) << 8 | index as u16, 0, length)
    }

    pub const fn set_configuration(value: u8) -> Self {
        Self::new(0x00, 9, value as u16, 0, 0)
    }

    /// `CLEAR_FEATURE(ENDPOINT_HALT)`: the device side of a stall's recovery.
    pub const fn clear_endpoint_halt(address: u8) -> Self {
        Self::new(0x02, 1, 0, address as u16, 0)
    }

    /// HID `SET_PROTOCOL`: 0 is the boot protocol, 1 the report protocol.
    pub const fn hid_set_protocol(interface: u8, protocol: u16) -> Self {
        Self::new(0x21, 0x0B, protocol, interface as u16, 0)
    }

    /// HID `SET_IDLE` with duration 0: a report only when something changed.
    pub const fn hid_set_idle(interface: u8) -> Self {
        Self::new(0x21, 0x0A, 0, interface as u16, 0)
    }

    pub const fn hub_descriptor(usb3: bool, length: u16) -> Self {
        Self::new(0xA0, 6, (if usb3 { DESC_SS_HUB } else { DESC_HUB } as u16) << 8, 0, length)
    }

    /// The four bytes `parse_port_status` reads.
    pub const fn hub_port_status(port: u8) -> Self {
        Self::new(0xA3, 0, 0, port as u16, 4)
    }

    pub const fn hub_set_port_feature(port: u8, feature: u16) -> Self {
        Self::new(0x23, 3, feature, port as u16, 0)
    }

    pub const fn hub_clear_port_feature(port: u8, feature: u16) -> Self {
        Self::new(0x23, 1, feature, port as u16, 0)
    }

    /// Tells a USB 3 hub how many hubs are between it and the root port (0 on a root port).
    pub const fn hub_set_depth(depth: u8) -> Self {
        Self::new(0x20, 12, depth as u16, 0, 0)
    }

    pub const fn set_interface(interface: u8, alt: u8) -> Self {
        Self::new(0x01, 11, alt as u16, interface as u16, 0)
    }

    pub const fn get_string_descriptor(index: u8, lang_id: u16, length: u16) -> Self {
        Self::new(0x80, 6, (DESC_STRING as u16) << 8 | index as u16, lang_id, length)
    }

    pub const fn hid_get_report_descriptor(interface: u8, length: u16) -> Self {
        Self::new(0x81, 6, (DESC_HID_REPORT as u16) << 8, interface as u16, length)
    }

    pub const fn hid_set_report(interface: u8, report_type: u8, report_id: u8, length: u16) -> Self {
        Self::new(0x21, 0x09, (report_type as u16) << 8 | report_id as u16, interface as u16, length)
    }

    pub const fn class_interface_out(req: u8, value: u16, index: u16, length: u16) -> Self {
        Self::new(0x21, req, value, index, length)
    }

    pub const fn class_interface_in(req: u8, value: u16, index: u16, length: u16) -> Self {
        Self::new(0xA1, req, value, index, length)
    }

    pub const fn class_endpoint_out(req: u8, value: u16, ep: u16, length: u16) -> Self {
        Self::new(0x22, req, value, ep, length)
    }

    pub const fn class_endpoint_in(req: u8, value: u16, ep: u16, length: u16) -> Self {
        Self::new(0xA2, req, value, ep, length)
    }
}

// --- speeds --------------------------------------------------------------------------------------

/// A device's speed, numbered as xHCI's port speed and slot context fields number it.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UsbSpeed {
    Full = 1,
    Low = 2,
    High = 3,
    Super = 4,
    SuperPlus = 5,
}

impl UsbSpeed {
    /// A root port's speed field. 0 (no device) and values no default table names are `None`.
    pub const fn from_port_speed(id: u32) -> Option<Self> {
        match id {
            1 => Some(Self::Full),
            2 => Some(Self::Low),
            3 => Some(Self::High),
            4 => Some(Self::Super),
            5..=7 => Some(Self::SuperPlus),
            _ => None,
        }
    }

    pub const fn is_super(self) -> bool {
        matches!(self, Self::Super | Self::SuperPlus)
    }

    /// Endpoint 0's packet size before the device descriptor says it. A full-speed device may
    /// name 8 to 64: its first 8 bytes are read with 8, which every size can answer.
    pub const fn default_max_packet0(self) -> u16 {
        match self {
            Self::Low | Self::Full => 8,
            Self::High => 64,
            Self::Super | Self::SuperPlus => 512,
        }
    }
}

// --- descriptors ---------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeviceDesc {
    pub usb_bcd: u16,
    pub class: u8,
    pub max_packet0: u8,
    pub vendor: u16,
    pub product: u16,
    pub configs: u8,
}

/// Transfer type bits `EndpointDesc::attributes & 0x03`.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransferType {
    Control = 0,
    Isochronous = 1,
    Bulk = 2,
    Interrupt = 3,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SsEpCompanionDesc {
    pub max_burst: u8,
    pub attributes: u8,
    pub bytes_per_interval: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IadDesc {
    pub first_interface: u8,
    pub interface_count: u8,
    pub function_class: u8,
    pub function_subclass: u8,
    pub function_protocol: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EndpointDesc {
    pub address: u8,
    pub attributes: u8,
    pub max_packet: u16,
    pub interval: u8,
}

impl EndpointDesc {
    pub const fn transfer_type(&self) -> TransferType {
        match self.attributes & 0x03 {
            0 => TransferType::Control,
            1 => TransferType::Isochronous,
            2 => TransferType::Bulk,
            _ => TransferType::Interrupt,
        }
    }

    pub const fn is_in(&self) -> bool {
        self.address & 0x80 != 0
    }

    pub const fn is_out(&self) -> bool {
        self.address & 0x80 == 0
    }

    pub const fn ep_num(&self) -> u8 {
        self.address & 0x0F
    }

    /// xHCI Device Context Index (2..=31 for non-EP0).
    pub const fn dci(&self) -> u8 {
        (self.address & 0x0F) * 2 + (self.address >> 7)
    }

    pub const fn max_packet_size(&self) -> u16 {
        self.max_packet & 0x07FF
    }

    /// Additional transactions per microframe (USB 2.0 HS Isoch/Int: 0, 1, or 2).
    pub const fn hs_additional_tx(&self) -> u8 {
        ((self.max_packet >> 11) & 0x03) as u8
    }

    pub const fn is_interrupt_in(&self) -> bool {
        self.address & 0x80 != 0 && self.attributes & 3 == 3
    }

    pub const fn is_interrupt_out(&self) -> bool {
        self.address & 0x80 == 0 && self.attributes & 3 == 3
    }

    pub const fn is_bulk_in(&self) -> bool {
        self.address & 0x80 != 0 && self.attributes & 3 == 2
    }

    pub const fn is_bulk_out(&self) -> bool {
        self.address & 0x80 == 0 && self.attributes & 3 == 2
    }

    pub const fn is_isoch_in(&self) -> bool {
        self.address & 0x80 != 0 && self.attributes & 3 == 1
    }

    pub const fn is_isoch_out(&self) -> bool {
        self.address & 0x80 == 0 && self.attributes & 3 == 1
    }

    /// Isoch synchronization type (`(attributes >> 2) & 0x03`): 0=None, 1=Async, 2=Adaptive, 3=Sync.
    pub const fn isoch_sync_type(&self) -> u8 {
        (self.attributes >> 2) & 0x03
    }

    /// Isoch usage type (`(attributes >> 4) & 0x03`): 0=Data, 1=Feedback, 2=ImplicitFeedback.
    pub const fn isoch_usage_type(&self) -> u8 {
        (self.attributes >> 4) & 0x03
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InterfaceDesc {
    pub number: u8,
    pub alt: u8,
    pub class: u8,
    pub subclass: u8,
    pub protocol: u8,
}

impl InterfaceDesc {
    /// A keyboard or mouse that speaks the boot protocol.
    pub const fn is_boot_hid(&self) -> bool {
        self.class == CLASS_HID && self.subclass == HID_SUBCLASS_BOOT && (self.protocol == HID_PROTOCOL_KEYBOARD || self.protocol == HID_PROTOCOL_MOUSE)
    }
}

const fn le16(b: &[u8], at: usize) -> u16 {
    b[at] as u16 | (b[at + 1] as u16) << 8
}

/// The 18-byte device descriptor.
pub fn parse_device(b: &[u8]) -> Option<DeviceDesc> {
    if b.len() < 18 || b[0] < 18 || b[1] != DESC_DEVICE {
        return None;
    }
    Some(DeviceDesc { usb_bcd: le16(b, 2), class: b[4], max_packet0: b[7], vendor: le16(b, 8), product: le16(b, 10), configs: b[17] })
}

/// Parses a 6-byte SuperSpeed Endpoint Companion descriptor (`0x30`).
pub fn parse_ss_ep_companion(b: &[u8]) -> Option<SsEpCompanionDesc> {
    if b.len() < 6 || b[0] < 6 || usize::from(b[0]) > b.len() || b[1] != DESC_SS_EP_COMPANION {
        return None;
    }
    Some(SsEpCompanionDesc {
        max_burst: b[2],
        attributes: b[3],
        bytes_per_interval: le16(b, 4),
    })
}

/// Parses an 8-byte Interface Association Descriptor (`0x0B`).
pub fn parse_iad(b: &[u8]) -> Option<IadDesc> {
    if b.len() < 8 || b[0] < 8 || usize::from(b[0]) > b.len() || b[1] != DESC_IAD {
        return None;
    }
    Some(IadDesc {
        first_interface: b[2],
        interface_count: b[3],
        function_class: b[4],
        function_subclass: b[5],
        function_protocol: b[6],
    })
}

/// Decodes a USB UTF-16LE string descriptor (type `0x03`) into ASCII (`out`), replacing
/// non-ASCII code units with `b'?'`. Returns bytes written or `None` if malformed.
pub fn decode_string_desc_ascii(b: &[u8], out: &mut [u8]) -> Option<usize> {
    if b.len() < 2 || b[1] != DESC_STRING {
        return None;
    }
    let len = usize::from(b[0]);
    if len < 2 || len > b.len() || (len & 1) != 0 {
        return None;
    }
    let mut written = 0usize;
    let mut at = 2usize;
    while at + 2 <= len && written < out.len() {
        let cu = le16(b, at);
        out[written] = if cu <= 0x7F { cu as u8 } else { b'?' };
        written += 1;
        at += 2;
    }
    Some(written)
}

/// Endpoint 0's packet size from the first 8 bytes of the device descriptor. `None` for a value
/// the speed does not allow: the caller keeps the default.
pub fn ep0_max_packet(first8: &[u8], speed: UsbSpeed) -> Option<u16> {
    if first8.len() < 8 || first8[1] != DESC_DEVICE {
        return None;
    }
    match (speed.is_super(), first8[7]) {
        (true, 9) => Some(512), // an exponent at these speeds
        (false, n @ (8 | 16 | 32 | 64)) => Some(u16::from(n)),
        _ => None,
    }
}

/// One descriptor of a configuration, as `walk_config` hands it out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfigItem<'a> {
    /// The configuration itself: the value `SET_CONFIGURATION` takes.
    Config { value: u8, interfaces: u8 },
    Interface(InterfaceDesc),
    Endpoint(EndpointDesc),
    /// Any other descriptor (HID, endpoint companion, class-specific), whole.
    Other { kind: u8, body: &'a [u8] },
}

/// Walks a configuration descriptor; bounded by `wTotalLength` and each `bLength >= 2`.
///
/// The walk ends at the first descriptor that is shorter than its own header or runs past the
/// bytes that are there, so a device cannot make it loop or read outside `b`. A descriptor too
/// short for its kind comes out as `Other`.
pub fn walk_config<'a>(b: &'a [u8], mut each: impl FnMut(ConfigItem<'a>)) {
    if b.len() < 9 || b[1] != DESC_CONFIG {
        return;
    }
    let end = usize::from(le16(b, 2)).min(b.len());
    let mut at = 0;
    while at + 2 <= end {
        let len = usize::from(b[at]);
        if len < 2 || at + len > end {
            return;
        }
        let d = &b[at..at + len];
        each(match (d[1], len) {
            (DESC_CONFIG, 9..) => ConfigItem::Config { value: d[5], interfaces: d[4] },
            (DESC_INTERFACE, 9..) => ConfigItem::Interface(InterfaceDesc { number: d[2], alt: d[3], class: d[5], subclass: d[6], protocol: d[7] }),
            (DESC_ENDPOINT, 7..) => ConfigItem::Endpoint(EndpointDesc { address: d[2], attributes: d[3], max_packet: le16(d, 4), interval: d[6] }),
            (kind, _) => ConfigItem::Other { kind, body: d },
        });
        at += len;
    }
}

/// Boot-protocol interfaces one device is driven for. A receiver with a keyboard and a mouse
/// behind it has two; a keyboard with extra key blocks may have more.
pub const MAX_BOOT_HID: usize = 4;

/// One boot keyboard or mouse interface and the endpoint its reports come in on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BootHid {
    pub interface: u8,
    /// `HID_PROTOCOL_KEYBOARD` or `HID_PROTOCOL_MOUSE`.
    pub protocol: u8,
    pub endpoint: EndpointDesc,
}

/// What the driver uses of a configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConfigSummary {
    pub value: u8,
    /// A hub interface's status-change endpoint.
    pub hub: Option<EndpointDesc>,
    pub hid: [Option<BootHid>; MAX_BOOT_HID],
    /// Boot interfaces beyond `MAX_BOOT_HID`, left alone.
    pub hid_skipped: u8,
}

/// The hub interface and the boot keyboards and mice of a configuration descriptor, each with
/// its first interrupt IN endpoint. Alternate settings other than 0 are skipped. `None` when
/// `b` is not a configuration descriptor.
pub fn summarize_config(b: &[u8]) -> Option<ConfigSummary> {
    #[derive(Clone, Copy)]
    enum Open {
        None,
        Hub,
        Hid(InterfaceDesc),
    }
    let mut found: Option<ConfigSummary> = None;
    let mut open = Open::None;
    let mut hids = 0;
    walk_config(b, |item| match item {
        ConfigItem::Config { value, .. } if found.is_none() => found = Some(ConfigSummary { value, hub: None, hid: [None; MAX_BOOT_HID], hid_skipped: 0 }),
        ConfigItem::Interface(i) => {
            open = match i {
                _ if i.alt != 0 => Open::None,
                _ if i.class == CLASS_HUB => Open::Hub,
                _ if i.is_boot_hid() => Open::Hid(i),
                _ => Open::None,
            }
        }
        ConfigItem::Endpoint(endpoint) if endpoint.is_interrupt_in() => {
            let Some(s) = found.as_mut() else { return };
            match open {
                Open::Hub if s.hub.is_none() => s.hub = Some(endpoint),
                Open::Hid(i) if hids < MAX_BOOT_HID => {
                    s.hid[hids] = Some(BootHid { interface: i.number, protocol: i.protocol, endpoint });
                    hids += 1;
                }
                Open::Hid(_) => s.hid_skipped = s.hid_skipped.saturating_add(1),
                _ => return,
            }
            open = Open::None; // one endpoint per interface
        }
        _ => {}
    });
    found
}

// --- hubs ----------------------------------------------------------------------------------------

/// A hub descriptor, type 0x29 (USB 2) or 0x2A (USB 3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HubDesc {
    pub ports: u8,
    /// The transaction translator's think time code (0..=3); 0 for a USB 3 hub, which has none.
    pub tt_think_time: u8,
    /// From power on a port until its power is good.
    pub power_on_ms: u16,
}

pub fn parse_hub(b: &[u8]) -> Option<HubDesc> {
    if b.len() < 7 || b[0] < 7 || !(b[1] == DESC_HUB || b[1] == DESC_SS_HUB) {
        return None;
    }
    let tt_think_time = if b[1] == DESC_HUB { ((le16(b, 3) >> 5) & 3) as u8 } else { 0 };
    Some(HubDesc { ports: b[2], tt_think_time, power_on_ms: u16::from(b[5]) * 2 })
}

/// A hub port's `GET_STATUS` answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PortStatus {
    pub connected: bool,
    pub enabled: bool,
    pub reset: bool,
    pub powered: bool,
    pub speed: UsbSpeed,
    /// The link state of a USB 3 hub's port (0 = U0); 0 on a USB 2 hub.
    pub link_state: u8,
    /// `wPortChange` as the hub sent it.
    pub change: u16,
}

/// The two generations lay the status word out differently: a USB 2 hub has power at bit 8 and
/// the speed at bits 9 and 10; a USB 3 hub has the link state at bits 5..=8 and power at bit 9,
/// and every device behind it is SuperSpeed.
pub fn parse_port_status(b: [u8; 4], usb3_hub: bool) -> PortStatus {
    let status = le16(&b, 0);
    let change = le16(&b, 2);
    let bit = |n: u32| status >> n & 1 != 0;
    if usb3_hub {
        PortStatus { connected: bit(0), enabled: bit(1), reset: bit(4), powered: bit(9), speed: UsbSpeed::Super, link_state: (status >> 5 & 0xF) as u8, change }
    } else {
        let speed = if bit(9) {
            UsbSpeed::Low
        } else if bit(10) {
            UsbSpeed::High
        } else {
            UsbSpeed::Full
        };
        PortStatus { connected: bit(0), enabled: bit(1), reset: bit(4), powered: bit(8), speed, link_state: 0, change }
    }
}

/// The `CLEAR_FEATURE` selector of every change bit set in `change`.
pub fn for_each_change_feature(change: u16, usb3_hub: bool, mut each: impl FnMut(u16)) {
    const USB2: [(u16, u16); 5] = [(0, PORT_FEAT_C_CONNECTION), (1, PORT_FEAT_C_ENABLE), (2, PORT_FEAT_C_SUSPEND), (3, PORT_FEAT_C_OVER_CURRENT), (4, PORT_FEAT_C_RESET)];
    const USB3: [(u16, u16); 6] =
        [(0, PORT_FEAT_C_CONNECTION), (3, PORT_FEAT_C_OVER_CURRENT), (4, PORT_FEAT_C_RESET), (5, PORT_FEAT_C_BH_RESET), (6, PORT_FEAT_C_LINK_STATE), (7, PORT_FEAT_C_CONFIG_ERROR)];
    let table: &[(u16, u16)] = if usb3_hub { &USB3 } else { &USB2 };
    for &(bit, feature) in table {
        if change >> bit & 1 != 0 {
            each(feature);
        }
    }
}

// --- HID boot reports ----------------------------------------------------------------------------

/// The most events one report becomes.
pub const MAX_REPORT_EVENTS: usize = 21;

pub const REL_X: u16 = 0;
pub const REL_Y: u16 = 1;
/// The first mouse button; the others follow (right, middle, side, extra).
pub const BTN_LEFT: u16 = 0x110;
const MOUSE_BUTTONS: u8 = 0x1F;

/// The keys of the modifier byte's bits 0..=7: left Ctrl, Shift, Alt, Meta, then the right ones.
const MODIFIER_KEYS: [u16; 8] = [29, 42, 56, 125, 97, 54, 100, 126];

/// HID keyboard page (7) usages 0x00..=0x94 as evdev key codes, 16 to a row; 0 = no key.
#[rustfmt::skip]
const USAGE_KEYS: [u8; 0x95] = [
    // 0x00: none, three error codes, then A..L
    0, 0, 0, 0, 30, 48, 46, 32, 18, 33, 34, 35, 23, 36, 37, 38,
    // 0x10: M..Z, 1, 2
    50, 49, 24, 25, 16, 19, 31, 20, 22, 47, 17, 45, 21, 44, 2, 3,
    // 0x20: 3..0, Enter, Esc, Backspace, Tab, Space, - = [
    4, 5, 6, 7, 8, 9, 10, 11, 28, 1, 14, 15, 57, 12, 13, 26,
    // 0x30: ] \ (and its non-US twin) ; ' ` , . / CapsLock F1..F6
    27, 43, 43, 39, 40, 41, 51, 52, 53, 58, 59, 60, 61, 62, 63, 64,
    // 0x40: F7..F12, SysRq, ScrollLock, Pause, Insert, Home, PageUp, Delete, End, PageDown, Right
    65, 66, 67, 68, 87, 88, 99, 70, 119, 110, 102, 104, 111, 107, 109, 106,
    // 0x50: Left, Down, Up, NumLock, keypad / * - + Enter 1..7
    105, 108, 103, 69, 98, 55, 74, 78, 96, 79, 80, 81, 75, 76, 77, 71,
    // 0x60: keypad 8 9 0 . then the 102nd key, Compose, Power, keypad =, F13..F20
    72, 73, 82, 83, 86, 127, 116, 117, 183, 184, 185, 186, 187, 188, 189, 190,
    // 0x70: F21..F24, Open, Help, Props, Front, Stop, Again, Undo, Cut, Copy, Paste, Find, Mute
    191, 192, 193, 194, 134, 138, 130, 132, 128, 129, 131, 137, 133, 135, 136, 113,
    // 0x80: VolumeUp, VolumeDown, three locking keys, keypad comma, -, RO, Kana, Yen, Henkan,
    // Muhenkan, keypad JP comma
    115, 114, 0, 0, 0, 121, 0, 89, 93, 124, 92, 94, 95, 0, 0, 0,
    // 0x90: Hangeul, Hanja, Katakana, Hiragana, Zenkaku/Hankaku
    122, 123, 90, 91, 85,
];

/// HID page 7 -> evdev `KEY_*`, 0 = none.
pub const fn hid_usage_to_key(usage: u8) -> u16 {
    match usage {
        0xE0..=0xE7 => MODIFIER_KEYS[(usage - 0xE0) as usize],
        _ if (usage as usize) < USAGE_KEYS.len() => USAGE_KEYS[usage as usize] as u16,
        _ => 0,
    }
}

/// A boot keyboard's last report: what is down.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct KbdState {
    prev: [u8; 8],
}

impl KbdState {
    pub const fn new() -> Self {
        Self { prev: [0; 8] }
    }

    /// Presses, releases and one SYN per changed report; a roll-over report (0x01) changes nothing.
    ///
    /// `r` is the 8-byte boot report: the modifier bits, a reserved byte and up to six usages.
    /// A shorter report is ignored. Modifiers come out first, then releases, then presses. A
    /// usage with no key code makes no event; a report that changed only such keys makes none.
    pub fn report(&mut self, r: &[u8], out: &mut impl FnMut(VirtioInputEvent)) {
        if r.len() < 8 {
            return;
        }
        let cur = [r[0], 0, r[2], r[3], r[4], r[5], r[6], r[7]];
        // 1 is roll-over (more keys down than the report holds), 2 and 3 are the keyboard's own
        // errors: none of them says which keys are down.
        if cur[2..].iter().any(|u| (1..=3).contains(u)) {
            return;
        }
        let mut sent = false;
        let mut key = |code: u16, down: bool| {
            if code != 0 {
                out(VirtioInputEvent::new(EV_KEY, code, i32::from(down)));
                sent = true;
            }
        };
        for (bit, &code) in MODIFIER_KEYS.iter().enumerate() {
            if (cur[0] ^ self.prev[0]) >> bit & 1 != 0 {
                key(code, cur[0] >> bit & 1 != 0);
            }
        }
        // A usage listed twice in one report is one key.
        for (i, &usage) in self.prev[2..].iter().enumerate() {
            if usage != 0 && !cur[2..].contains(&usage) && !self.prev[2..2 + i].contains(&usage) {
                key(hid_usage_to_key(usage), false);
            }
        }
        for (i, &usage) in cur[2..].iter().enumerate() {
            if usage != 0 && !self.prev[2..].contains(&usage) && !cur[2..2 + i].contains(&usage) {
                key(hid_usage_to_key(usage), true);
            }
        }
        if sent {
            out(VirtioInputEvent::new(EV_SYN, 0, 0));
        }
        self.prev = cur;
    }

    /// Releases every key still down: the keyboard went away, and nothing above the kernel
    /// would otherwise hear of the release.
    pub fn release_all(&mut self, out: &mut impl FnMut(VirtioInputEvent)) {
        self.report(&[0; 8], out)
    }
}

/// A boot mouse report, bytes 0..3 only: the buttons, then the motion in X and in Y as signed
/// bytes. Changed buttons come out first, then the motion, then one SYN; a report that changed
/// nothing makes no event. A shorter report is ignored.
pub fn mouse_report(prev_buttons: &mut u8, r: &[u8], out: &mut impl FnMut(VirtioInputEvent)) {
    if r.len() < 3 {
        return;
    }
    let buttons = r[0] & MOUSE_BUTTONS;
    let mut sent = false;
    for bit in 0..5u16 {
        if (buttons ^ *prev_buttons) >> bit & 1 != 0 {
            out(VirtioInputEvent::new(EV_KEY, BTN_LEFT + bit, i32::from(buttons >> bit & 1)));
            sent = true;
        }
    }
    for (code, delta) in [(REL_X, r[1] as i8), (REL_Y, r[2] as i8)] {
        if delta != 0 {
            out(VirtioInputEvent::new(EV_REL, code, i32::from(delta)));
            sent = true;
        }
    }
    if sent {
        out(VirtioInputEvent::new(EV_SYN, 0, 0));
    }
    *prev_buttons = buttons;
}

/// Releases the buttons still down (the mouse went away).
pub fn mouse_release_all(prev_buttons: &mut u8, out: &mut impl FnMut(VirtioInputEvent)) {
    mouse_report(prev_buttons, &[0; 3], out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec::Vec;

    const KEY: u16 = EV_KEY;
    const SYN: VirtioInputEvent = VirtioInputEvent::new(EV_SYN, 0, 0);

    fn key(code: u16, value: i32) -> VirtioInputEvent {
        VirtioInputEvent::new(KEY, code, value)
    }

    /// A keyboard with a second (consumer keys) interface: configuration, boot keyboard
    /// interface, its HID descriptor and endpoint, then a non-boot interface with an endpoint.
    #[rustfmt::skip]
    const KBD_CONFIG: [u8; 59] = [
        9, 2, 59, 0, 2, 1, 0, 0xA0, 50,
        9, 4, 0, 0, 1, 3, 1, 1, 0,
        9, 0x21, 0x11, 1, 0, 1, 0x22, 63, 0,
        7, 5, 0x81, 3, 8, 0, 10,
        9, 4, 1, 0, 1, 3, 0, 0, 0,
        9, 0x21, 0x11, 1, 0, 1, 0x22, 40, 0,
        7, 5, 0x82, 3, 4, 0, 10,
    ];

    #[test]
    fn usb_descriptor_walk_is_bounded_and_finds_boot_hid() {
        let mut device = [18, 1, 0x00, 0x02, 0, 0, 0, 8, 0x34, 0x12, 0x78, 0x56, 0, 1, 1, 2, 0, 1];
        assert_eq!(parse_device(&device), Some(DeviceDesc { usb_bcd: 0x0200, class: 0, max_packet0: 8, vendor: 0x1234, product: 0x5678, configs: 1 }), "the device descriptor's fields");
        assert_eq!(parse_device(&device[..17]), None, "a short device descriptor is refused");
        assert_eq!(ep0_max_packet(&device[..8], UsbSpeed::Low), Some(8), "a low-speed endpoint 0 is 8 bytes");
        device[7] = 64;
        assert_eq!(ep0_max_packet(&device[..8], UsbSpeed::Full), Some(64), "a full-speed device names its endpoint 0 size");
        device[7] = 9;
        assert_eq!(ep0_max_packet(&device[..8], UsbSpeed::Super), Some(512), "at SuperSpeed the byte is an exponent");
        assert_eq!(ep0_max_packet(&device[..8], UsbSpeed::Full), None, "a size the speed does not allow keeps the default");
        device[1] = 2;
        assert_eq!(parse_device(&device), None, "another descriptor type is not a device descriptor");

        let mut items = Vec::new();
        walk_config(&KBD_CONFIG, |item| items.push(item));
        assert_eq!(items.len(), 7, "every descriptor of the configuration is visited once");
        assert_eq!(items[0], ConfigItem::Config { value: 1, interfaces: 2 });
        assert_eq!(items[1], ConfigItem::Interface(InterfaceDesc { number: 0, alt: 0, class: 3, subclass: 1, protocol: 1 }));
        assert!(matches!(items[2], ConfigItem::Other { kind: 0x21, body } if body.len() == 9), "the HID descriptor comes out whole");
        assert_eq!(items[3], ConfigItem::Endpoint(EndpointDesc { address: 0x81, attributes: 3, max_packet: 8, interval: 10 }));

        let summary = summarize_config(&KBD_CONFIG).unwrap();
        assert_eq!(summary.value, 1, "the value SET_CONFIGURATION takes");
        assert_eq!(summary.hub, None);
        assert_eq!(summary.hid[0], Some(BootHid { interface: 0, protocol: HID_PROTOCOL_KEYBOARD, endpoint: EndpointDesc { address: 0x81, attributes: 3, max_packet: 8, interval: 10 } }), "the boot keyboard and its endpoint");
        assert_eq!((summary.hid[1], summary.hid_skipped), (None, 0), "the non-boot interface is left alone");

        // wTotalLength bounds the walk, whatever follows in the buffer.
        let mut short = KBD_CONFIG;
        short[2] = 34;
        let mut count = 0;
        walk_config(&short, |_| count += 1);
        assert_eq!(count, 4, "the walk stops at wTotalLength");
        // The buffer bounds it when wTotalLength lies, and a cut descriptor is not handed out.
        count = 0;
        walk_config(&KBD_CONFIG[..30], |_| count += 1);
        assert_eq!(count, 3, "a descriptor cut by the buffer's end is not visited");
        // A zero bLength would never advance: the walk ends there.
        let mut stuck = KBD_CONFIG;
        stuck[18] = 0;
        count = 0;
        walk_config(&stuck, |_| count += 1);
        assert_eq!(count, 2, "bLength below 2 ends the walk");
        // A length that runs past the end ends it too.
        let mut over = KBD_CONFIG;
        over[52] = 200;
        count = 0;
        walk_config(&over, |_| count += 1);
        assert_eq!(count, 6, "a descriptor longer than what is left ends the walk");
        assert_eq!(summarize_config(&over).unwrap().hid[0].unwrap().interface, 0, "what came before it still counts");
        // An endpoint descriptor too short for its fields is not read as one.
        let mut stub = KBD_CONFIG;
        stub[27] = 5;
        stub[32] = 2;
        let mut endpoints = 0;
        walk_config(&stub, |item| endpoints += usize::from(matches!(item, ConfigItem::Endpoint(_))));
        assert_eq!(endpoints, 1, "a 5-byte endpoint descriptor is not an endpoint");
        assert_eq!(summarize_config(&KBD_CONFIG[9..]), None, "bytes that start with no configuration descriptor are nothing");
        walk_config(&[], |_| panic!("an empty buffer has no descriptors"));

        // A receiver: a boot keyboard and a boot mouse on one device; alternate settings skipped.
        #[rustfmt::skip]
        let combo = [
            9, 2, 64, 0, 2, 1, 0, 0xA0, 50,
            9, 4, 0, 0, 1, 3, 1, 1, 0,   7, 5, 0x81, 3, 8, 0, 8,
            9, 4, 1, 1, 1, 3, 1, 2, 0,   7, 5, 0x83, 3, 8, 0, 4,
            9, 4, 1, 0, 1, 3, 1, 2, 0,   7, 5, 0x02, 3, 8, 0, 4,   7, 5, 0x82, 3, 5, 0, 4,
        ];
        let summary = summarize_config(&combo).unwrap();
        assert_eq!(summary.hid[0].map(|h| (h.interface, h.protocol, h.endpoint.address)), Some((0, 1, 0x81)), "the keyboard interface");
        assert_eq!(summary.hid[1].map(|h| (h.interface, h.protocol, h.endpoint.address)), Some((1, 2, 0x82)), "the mouse: alternate 0, its IN endpoint, not the OUT one");
        assert_eq!(summary.hid[2], None);

        // A hub's configuration: one interface of class 9 with its status-change endpoint.
        let hub = [9, 2, 25, 0, 1, 1, 0, 0xE0, 0, 9, 4, 0, 0, 1, 9, 0, 0, 0, 7, 5, 0x81, 3, 1, 0, 12];
        assert_eq!(summarize_config(&hub).unwrap().hub, Some(EndpointDesc { address: 0x81, attributes: 3, max_packet: 1, interval: 12 }), "the hub's status-change endpoint");
    }

    #[test]
    fn usb_kbd_report_diff_press_release_modifiers_rollover() {
        let mut kbd = KbdState::new();
        let mut events = Vec::new();
        let mut feed = |kbd: &mut KbdState, r: [u8; 8]| {
            events.clear();
            kbd.report(&r, &mut |e| events.push(e));
            events.clone()
        };
        assert_eq!(feed(&mut kbd, [0, 0, 0x04, 0, 0, 0, 0, 0]), [key(30, 1), SYN], "A down");
        assert_eq!(feed(&mut kbd, [0, 0, 0x04, 0, 0, 0, 0, 0]), [], "the same report again changes nothing");
        assert_eq!(feed(&mut kbd, [0x02, 0, 0x04, 0x05, 0, 0, 0, 0]), [key(42, 1), key(48, 1), SYN], "left Shift, then B, in one group");
        // Six keys down at once is roll-over on a boot keyboard: every usage byte is 1.
        assert_eq!(feed(&mut kbd, [0x02, 0, 1, 1, 1, 1, 1, 1]), [], "a roll-over report changes nothing");
        assert_eq!(feed(&mut kbd, [0x02, 0, 0x05, 0, 0, 0, 0, 0]), [key(30, 0), SYN], "A up: the state before the roll-over is still the base");
        assert_eq!(feed(&mut kbd, [0x40, 0, 0x05, 0, 0, 0, 0, 0]), [key(42, 0), key(100, 1), SYN], "left Shift up and right Alt down");
        assert_eq!(feed(&mut kbd, [0x40, 0, 0x06, 0x05, 0, 0, 0, 0]), [key(46, 1), SYN], "a key that only moved inside the report is not pressed again");
        assert_eq!(feed(&mut kbd, [0, 0, 0, 0, 0, 0, 0, 0]), [key(100, 0), key(46, 0), key(48, 0), SYN], "modifiers first, then the keys in the order they were listed");
        assert_eq!(feed(&mut kbd, [0xFF, 0, 0, 0, 0, 0, 0, 0]), [key(29, 1), key(42, 1), key(56, 1), key(125, 1), key(97, 1), key(54, 1), key(100, 1), key(126, 1), SYN], "the eight modifier keys");
        assert_eq!(feed(&mut kbd, [0, 0, 0x04, 0x04, 0, 0, 0, 0]).len(), 8 + 1 + 1, "a usage listed twice is pressed once");
        assert_eq!(feed(&mut kbd, [0, 0, 0xA5, 0, 0, 0, 0, 0]), [key(30, 0), SYN], "a usage with no key code makes no event of its own");
        assert_eq!(feed(&mut kbd, [0, 0, 0, 0, 0, 0, 0, 0]), [], "and its release makes none either");

        // The most one report can be: 8 modifiers and 6 keys go up as 6 others go down.
        feed(&mut kbd, [0xFF, 0, 4, 5, 6, 7, 8, 9]);
        assert_eq!(feed(&mut kbd, [0, 0, 10, 11, 12, 13, 14, 15]).len(), MAX_REPORT_EVENTS, "the largest report is MAX_REPORT_EVENTS events");
        let mut released = Vec::new();
        kbd.release_all(&mut |e| released.push(e));
        assert_eq!(released.len(), 7, "release_all lifts the six keys still down");
        assert!(released[..6].iter().all(|e| e.event_type == EV_KEY && e.value == 0), "each as a key-up");
        kbd.release_all(&mut |_| panic!("nothing is down any more"));
        kbd.report(&[0, 0, 4], &mut |_| panic!("a short report is ignored"));
    }

    #[test]
    fn usb_mouse_report_buttons_and_motion() {
        let mut buttons = 0u8;
        let mut feed = |r: &[u8]| {
            let mut events = Vec::new();
            mouse_report(&mut buttons, r, &mut |e| events.push(e));
            events
        };
        let rel = |code: u16, value: i32| VirtioInputEvent::new(EV_REL, code, value);
        assert_eq!(feed(&[0, 10, 5]), [rel(REL_X, 10), rel(REL_Y, 5), SYN], "motion right and down");
        assert_eq!(feed(&[0, 0xF6, 0x80]), [rel(REL_X, -10), rel(REL_Y, -128), SYN], "the motion bytes are signed");
        assert_eq!(feed(&[1, 0, 0]), [key(0x110, 1), SYN], "the left button down");
        assert_eq!(feed(&[1, 0, 0]), [], "a report that changed nothing makes no event");
        assert_eq!(feed(&[1, 0, 3]), [rel(REL_Y, 3), SYN], "a drag: the held button is not sent again");
        assert_eq!(feed(&[6, 2, 0, 0x7F]), [key(0x110, 0), key(0x111, 1), key(0x112, 1), rel(REL_X, 2), SYN], "buttons before motion; byte 3 (a wheel) is not read");
        assert_eq!(feed(&[0xE0, 0, 0]), [key(0x111, 0), key(0x112, 0), SYN], "bits above the fifth button are not buttons");
        assert_eq!(feed(&[0x18, 0, 0]), [key(0x113, 1), key(0x114, 1), SYN], "the side and extra buttons");
        assert_eq!(feed(&[1, 2]), [], "a short report is ignored");
        let mut released = Vec::new();
        mouse_release_all(&mut buttons, &mut |e| released.push(e));
        assert_eq!(released, [key(0x113, 0), key(0x114, 0), SYN], "release_all lifts what is down");
        assert_eq!(buttons, 0);
    }

    #[test]
    fn usb_hid_usage_keycode_spot_values() {
        for (usage, code, name) in [
            (0x04u8, 30u16, "A"),
            (0x1D, 44, "Z"),
            (0x1E, 2, "1"),
            (0x27, 11, "0"),
            (0x28, 28, "Enter"),
            (0x29, 1, "Esc"),
            (0x2A, 14, "Backspace"),
            (0x2B, 15, "Tab"),
            (0x2C, 57, "Space"),
            (0x39, 58, "CapsLock"),
            (0x3A, 59, "F1"),
            (0x45, 88, "F12"),
            (0x4C, 111, "Delete"),
            (0x4F, 106, "Right"),
            (0x50, 105, "Left"),
            (0x51, 108, "Down"),
            (0x52, 103, "Up"),
            (0x58, 96, "keypad Enter"),
            (0x64, 86, "the 102nd key"),
            (0xE0, 29, "left Ctrl"),
            (0xE1, 42, "left Shift"),
            (0xE6, 100, "right Alt"),
            (0xE7, 126, "right Meta"),
        ] {
            assert_eq!(hid_usage_to_key(usage), code, "usage {:#04x} is {}", usage, name);
        }
        for usage in [0x00u8, 0x01, 0x02, 0x03, 0x95, 0xA5, 0xDF, 0xE8, 0xFF] {
            assert_eq!(hid_usage_to_key(usage), 0, "usage {:#04x} is no key", usage);
        }
        // No two usages of the main block share a key, except the two backslash positions.
        for a in 4..=0x65u8 {
            for b in a + 1..=0x65 {
                assert!(hid_usage_to_key(a) != hid_usage_to_key(b) || (a, b) == (0x31, 0x32), "usages {:#04x} and {:#04x} map to one key", a, b);
            }
            assert!(hid_usage_to_key(a) != 0, "usage {:#04x} of the main block has a key", a);
        }
    }

    #[test]
    fn usb_hub_descriptor_and_port_status_usb2_and_usb3() {
        // USB 2: 4 ports, think time code 1 (bits 6:5 of wHubCharacteristics), 100 ms power-on.
        assert_eq!(parse_hub(&[9, 0x29, 4, 0x29, 0x00, 50, 100, 0, 0xFF]), Some(HubDesc { ports: 4, tt_think_time: 1, power_on_ms: 100 }), "a USB 2 hub descriptor");
        // USB 3: the same bits mean something else there, and there is no translator.
        assert_eq!(parse_hub(&[12, 0x2A, 4, 0x69, 0x00, 10, 0, 0, 0, 0, 0, 0]), Some(HubDesc { ports: 4, tt_think_time: 0, power_on_ms: 20 }), "a USB 3 hub descriptor");
        assert_eq!(parse_hub(&[9, 0x29, 4, 0, 0, 50]), None, "a cut hub descriptor is refused");
        assert_eq!(parse_hub(&[9, 0x21, 4, 0, 0, 50, 0, 0, 0]), None, "another descriptor type is no hub descriptor");

        // USB 2 status: connected, enabled, powered (bit 8), low speed (bit 9); C_CONNECTION, C_RESET.
        let s = parse_port_status([0x03, 0x03, 0x11, 0x00], false);
        assert_eq!((s.connected, s.enabled, s.reset, s.powered, s.speed, s.link_state, s.change), (true, true, false, true, UsbSpeed::Low, 0, 0x11), "a low-speed device on a USB 2 hub");
        assert_eq!(parse_port_status([0x03, 0x05, 0, 0], false).speed, UsbSpeed::High, "bit 10 is high speed");
        assert_eq!(parse_port_status([0x13, 0x01, 0, 0], false).speed, UsbSpeed::Full, "neither bit is full speed");
        assert!(parse_port_status([0x13, 0x01, 0, 0], false).reset, "bit 4 is a reset in progress");
        // USB 3 status: the same bytes read differently. Bit 9 is power, bits 5..=8 the link state.
        let s = parse_port_status([0x03, 0x02, 0x01, 0x00], true);
        assert_eq!((s.connected, s.enabled, s.powered, s.speed, s.link_state, s.change), (true, true, true, UsbSpeed::Super, 0, 1), "a device on a USB 3 hub, link in U0");
        let s = parse_port_status([0xC1, 0x02, 0x40, 0x00], true);
        assert_eq!((s.enabled, s.link_state, s.change), (false, LINK_INACTIVE, 0x40), "an inactive link and its change bit");
        assert!(!parse_port_status([0x01, 0x01, 0, 0], true).powered, "bit 8 is no power bit on a USB 3 hub");

        let features = |change: u16, usb3: bool| {
            let mut v = Vec::new();
            for_each_change_feature(change, usb3, |f| v.push(f));
            v
        };
        assert_eq!(features(0x1F, false), [16, 17, 18, 19, 20], "the five change bits of a USB 2 port");
        assert_eq!(features(0xFF, true), [16, 19, 20, 29, 25, 26], "the six of a USB 3 port");
        assert_eq!(features(0x11, false), [PORT_FEAT_C_CONNECTION, PORT_FEAT_C_RESET]);
        assert_eq!(features(0, true), []);

        // The requests, as the bytes on the wire.
        assert_eq!(SetupPacket::hub_port_status(3), SetupPacket::new(0xA3, 0, 0, 3, 4));
        assert_eq!(SetupPacket::hub_set_port_feature(2, PORT_FEAT_RESET), SetupPacket::new(0x23, 3, 4, 2, 0));
        assert_eq!(SetupPacket::hub_set_port_feature(2, PORT_FEAT_POWER), SetupPacket::new(0x23, 3, 8, 2, 0));
        assert_eq!(SetupPacket::hub_clear_port_feature(1, PORT_FEAT_C_RESET), SetupPacket::new(0x23, 1, 20, 1, 0));
        assert_eq!(SetupPacket::hub_set_depth(2), SetupPacket::new(0x20, 12, 2, 0, 0));
        assert_eq!(SetupPacket::hub_descriptor(false, 16), SetupPacket::new(0xA0, 6, 0x2900, 0, 16));
        assert_eq!(SetupPacket::hub_descriptor(true, 16), SetupPacket::new(0xA0, 6, 0x2A00, 0, 16));
        assert_eq!(SetupPacket::hid_set_protocol(1, 0), SetupPacket::new(0x21, 0x0B, 0, 1, 0));
        assert_eq!(SetupPacket::hid_set_idle(1), SetupPacket::new(0x21, 0x0A, 0, 1, 0));
        let get = SetupPacket::get_descriptor(DESC_CONFIG, 0, 0x1234);
        assert_eq!(get.to_u64(), 0x1234_0000_0200_0680, "the setup packet as a Setup TRB carries it");
        assert_eq!(SetupPacket::from_u64(get.to_u64()), get);
        assert!(get.device_to_host() && !SetupPacket::set_configuration(1).device_to_host());
        assert_eq!(core::mem::size_of::<SetupPacket>(), 8);
    }

    #[test]
    fn usb_extended_descriptors_and_utf16_string_bounds() {
        // IAD parsing & rejection of malformed/truncated descriptors.
        let iad_raw = [8, DESC_IAD, 0, 2, CLASS_VIDEO, VIDEO_SUBCLASS_COLLECTION, 0x00, 0];
        assert_eq!(
            parse_iad(&iad_raw),
            Some(IadDesc {
                first_interface: 0,
                interface_count: 2,
                function_class: CLASS_VIDEO,
                function_subclass: VIDEO_SUBCLASS_COLLECTION,
                function_protocol: 0,
            })
        );
        assert_eq!(parse_iad(&iad_raw[..7]), None, "truncated IAD rejected");
        assert_eq!(parse_iad(&[0, DESC_IAD, 0, 2, 0x0E, 3, 0, 0]), None, "zero-length IAD rejected");
        assert_eq!(parse_iad(&[10, DESC_IAD, 0, 2, 0x0E, 3, 0, 0]), None, "bLength > buf.len() rejected");
        assert_eq!(parse_iad(&[8, DESC_INTERFACE, 0, 2, 0x0E, 3, 0, 0]), None, "wrong descriptor type rejected");

        // SuperSpeed Endpoint Companion parsing & rejection.
        let ss_raw = [6, DESC_SS_EP_COMPANION, 15, 0x02, 0x00, 0x30];
        assert_eq!(
            parse_ss_ep_companion(&ss_raw),
            Some(SsEpCompanionDesc { max_burst: 15, attributes: 0x02, bytes_per_interval: 0x3000 })
        );
        assert_eq!(parse_ss_ep_companion(&ss_raw[..5]), None, "truncated SS companion rejected");
        assert_eq!(parse_ss_ep_companion(&[0, DESC_SS_EP_COMPANION, 0, 0, 0, 0]), None, "zero-length SS companion rejected");
        assert_eq!(parse_ss_ep_companion(&[8, DESC_SS_EP_COMPANION, 0, 0, 0, 0]), None, "bLength > buf.len() rejected");
        assert_eq!(parse_ss_ep_companion(&[6, DESC_ENDPOINT, 0, 0, 0, 0]), None, "wrong type rejected");

        // EndpointDesc helpers (transfer type, direction, DCI, HS additional tx, isoch sync/usage).
        let isoch_in = EndpointDesc { address: 0x83, attributes: 0x15, max_packet: (2 << 11) | 1024, interval: 1 };
        assert_eq!(isoch_in.transfer_type(), TransferType::Isochronous);
        assert!(isoch_in.is_in() && !isoch_in.is_out() && isoch_in.is_isoch_in() && !isoch_in.is_isoch_out());
        assert_eq!((isoch_in.ep_num(), isoch_in.dci(), isoch_in.max_packet_size(), isoch_in.hs_additional_tx()), (3, 7, 1024, 2));
        assert_eq!((isoch_in.isoch_sync_type(), isoch_in.isoch_usage_type()), (1, 1), "async feedback isoch");

        let bulk_out = EndpointDesc { address: 0x02, attributes: 0x02, max_packet: 512, interval: 0 };
        assert_eq!(bulk_out.transfer_type(), TransferType::Bulk);
        assert!(bulk_out.is_out() && bulk_out.is_bulk_out() && !bulk_out.is_bulk_in());
        assert_eq!((bulk_out.ep_num(), bulk_out.dci(), bulk_out.max_packet_size()), (2, 4, 512));

        let int_out = EndpointDesc { address: 0x04, attributes: 0x03, max_packet: 64, interval: 4 };
        assert_eq!(int_out.transfer_type(), TransferType::Interrupt);
        assert!(int_out.is_interrupt_out() && !int_out.is_interrupt_in());
        assert_eq!(int_out.dci(), 8);

        // UTF-16LE string descriptor decoding: valid ASCII, non-ASCII replacement, output clamping.
        let str_desc = [14, DESC_STRING, b'M', 0, b'k', 0, b'p', 0, 0xE9, 0x00, 0x3D, 0xD8, b'!', 0];
        let mut out = [0u8; 16];
        assert_eq!(decode_string_desc_ascii(&str_desc, &mut out), Some(6));
        assert_eq!(&out[..6], b"Mkp??!", "non-ASCII code units replaced with '?'");
        let mut small = [0u8; 3];
        assert_eq!(decode_string_desc_ascii(&str_desc, &mut small), Some(3));
        assert_eq!(&small, b"Mkp", "clamped cleanly to destination length");
        assert_eq!(decode_string_desc_ascii(&[2, DESC_STRING], &mut out), Some(0), "empty string descriptor");

        // Malformed / hostile string descriptors return None without panic.
        assert_eq!(decode_string_desc_ascii(&[], &mut out), None, "empty slice");
        assert_eq!(decode_string_desc_ascii(&[2], &mut out), None, "1-byte slice");
        assert_eq!(decode_string_desc_ascii(&[0, DESC_STRING, 0, 0], &mut out), None, "zero bLength");
        assert_eq!(decode_string_desc_ascii(&[1, DESC_STRING], &mut out), None, "bLength=1");
        assert_eq!(decode_string_desc_ascii(&[5, DESC_STRING, b'A', 0, b'B'], &mut out), None, "odd bLength");
        assert_eq!(decode_string_desc_ascii(&[10, DESC_STRING, b'A', 0, b'B', 0], &mut out), None, "truncated (bLength > slice.len)");
        assert_eq!(decode_string_desc_ascii(&[4, DESC_DEVICE, b'A', 0], &mut out), None, "wrong descriptor type");

        // New SetupPacket builders wire verification.
        assert_eq!(SetupPacket::set_interface(2, 3), SetupPacket::new(0x01, 11, 3, 2, 0));
        assert_eq!(SetupPacket::get_string_descriptor(4, 0x0409, 64), SetupPacket::new(0x80, 6, 0x0304, 0x0409, 64));
        assert_eq!(SetupPacket::hid_get_report_descriptor(1, 128), SetupPacket::new(0x81, 6, 0x2200, 1, 128));
        assert_eq!(SetupPacket::hid_set_report(0, 2, 1, 1), SetupPacket::new(0x21, 0x09, 0x0201, 0, 1));
        assert_eq!(SetupPacket::class_interface_out(0x01, 0x0100, 1, 34), SetupPacket::new(0x21, 0x01, 0x0100, 1, 34));
        assert_eq!(SetupPacket::class_interface_in(0x81, 0x0100, 1, 34), SetupPacket::new(0xA1, 0x81, 0x0100, 1, 34));
        assert_eq!(SetupPacket::class_endpoint_out(0x01, 0x0100, 0x81, 3), SetupPacket::new(0x22, 0x01, 0x0100, 0x81, 3));
        assert_eq!(SetupPacket::class_endpoint_in(0x81, 0x0100, 0x81, 3), SetupPacket::new(0xA2, 0x81, 0x0100, 0x81, 3));
    }
}
