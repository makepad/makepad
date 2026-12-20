//! The DCP's DisplayPort transmitter port service (`dcpdptx-port-epic`, AFK endpoint `0x2a`).
//!
//! The DCP firmware runs link training itself but owns no PHY: it asks the AP, as IPC commands
//! on the port's channel, to activate the PHY, report its limits and change the link rate or
//! lane count ([`PortRequest`], 27 commands). The AP in turn tells the DCP where the port is
//! routed and when the sink's hot-plug line changes ([`ApPortCommand`]). [`PortResponder`]
//! answers every request from a [`PortModel`] and hands the PHY work to the caller as
//! [`PhyAction`]s, so the protocol is host-tested without hardware.
//!
//! Layouts follow `docs/hw-specs/apple-m4-t8132.md` §6.3, §10.3 and §10.4.3.
#![forbid(unsafe_code)]

use alloc::vec;
use alloc::vec::Vec;

use crate::epic::{u32le, u64le, IO_RETURN_SUCCESS};

/// `'ipcx'` command groups (header `+0x02`): the port command set, and the per-lane drive
/// settings, whose command numbers `3` and `4` overlap it (§10.4.3).
pub const GROUP_PORT: u16 = 0;
pub const GROUP_LANE_DRIVE: u16 = 1;

/// DCP->AP requests on a port channel (`cmd = 0..=26`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum PortRequest {
    Activate = 0,
    Deactivate = 1,
    GetMaxDriveSettings = 2,
    SetDriveSettings = 3,
    GetDriveSettings = 4,
    WillChangeLinkConfiguration = 5,
    DidChangeLinkConfiguration = 6,
    GetMaxLinkRate = 7,
    GetLinkRate = 8,
    SetLinkRate = 9,
    GetMaxLaneCount = 10,
    GetActiveLaneCount = 11,
    SetActiveLaneCount = 12,
    GetSupportsDownspread = 13,
    GetDownspread = 14,
    SetDownspread = 15,
    GetSupportsLaneMapping = 16,
    SetLaneMap = 17,
    GetSupportsHpd = 18,
    ForceHotPlugDetect = 19,
    InactiveSinkDetected = 20,
    SetDisplayHints = 21,
    DeviceNotResponding = 22,
    DeviceBusyTimeout = 23,
    DeviceNotStarted = 24,
    SetResourceAvailable = 25,
    GetVirtualDeviceMode = 26,
}

impl PortRequest {
    pub const ALL: [PortRequest; 27] = [
        Self::Activate, Self::Deactivate, Self::GetMaxDriveSettings, Self::SetDriveSettings, Self::GetDriveSettings,
        Self::WillChangeLinkConfiguration, Self::DidChangeLinkConfiguration, Self::GetMaxLinkRate, Self::GetLinkRate,
        Self::SetLinkRate, Self::GetMaxLaneCount, Self::GetActiveLaneCount, Self::SetActiveLaneCount,
        Self::GetSupportsDownspread, Self::GetDownspread, Self::SetDownspread, Self::GetSupportsLaneMapping,
        Self::SetLaneMap, Self::GetSupportsHpd, Self::ForceHotPlugDetect, Self::InactiveSinkDetected,
        Self::SetDisplayHints, Self::DeviceNotResponding, Self::DeviceBusyTimeout, Self::DeviceNotStarted,
        Self::SetResourceAvailable, Self::GetVirtualDeviceMode,
    ];

    pub fn from_cmd(cmd: u32) -> Option<Self> {
        Self::ALL.get(cmd as usize).copied()
    }

    /// The fixed payload length of the request (and of its response).
    pub const fn payload_len(self) -> usize {
        match self {
            Self::Activate | Self::Deactivate | Self::WillChangeLinkConfiguration | Self::DidChangeLinkConfiguration
            | Self::ForceHotPlugDetect | Self::InactiveSinkDetected | Self::DeviceNotResponding
            | Self::DeviceBusyTimeout | Self::DeviceNotStarted => 0x10,
            Self::GetSupportsDownspread => 0x30,
            Self::SetDisplayHints => 0xa0,
            _ => 0x20,
        }
    }

    /// Where the request's status word goes in the response payload.
    pub const fn status_offset(self) -> usize {
        match self {
            Self::GetDriveSettings | Self::GetSupportsDownspread | Self::SetLaneMap => 0x10,
            Self::SetDisplayHints => 0x90,
            _ => 0,
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::Activate => "Activate",
            Self::Deactivate => "Deactivate",
            Self::GetMaxDriveSettings => "GetMaxDriveSettings",
            Self::SetDriveSettings => "SetDriveSettings",
            Self::GetDriveSettings => "GetDriveSettings",
            Self::WillChangeLinkConfiguration => "WillChangeLinkConfiguration",
            Self::DidChangeLinkConfiguration => "DidChangeLinkConfiguration",
            Self::GetMaxLinkRate => "GetMaxLinkRate",
            Self::GetLinkRate => "GetLinkRate",
            Self::SetLinkRate => "SetLinkRate",
            Self::GetMaxLaneCount => "GetMaxLaneCount",
            Self::GetActiveLaneCount => "GetActiveLaneCount",
            Self::SetActiveLaneCount => "SetActiveLaneCount",
            Self::GetSupportsDownspread => "GetSupportsDownspread",
            Self::GetDownspread => "GetDownspread",
            Self::SetDownspread => "SetDownspread",
            Self::GetSupportsLaneMapping => "GetSupportsLaneMapping",
            Self::SetLaneMap => "SetLaneMap",
            Self::GetSupportsHpd => "GetSupportsHPD",
            Self::ForceHotPlugDetect => "ForceHotPlugDetect",
            Self::InactiveSinkDetected => "InactiveSinkDetected",
            Self::SetDisplayHints => "SetDisplayHints",
            Self::DeviceNotResponding => "DeviceNotResponding",
            Self::DeviceBusyTimeout => "DeviceBusyTimeout",
            Self::DeviceNotStarted => "DeviceNotStarted",
            Self::SetResourceAvailable => "SetResourceAvailable",
            Self::GetVirtualDeviceMode => "GetVirtualDeviceMode",
        }
    }
}

/// AP->DCP commands on a port channel: `(cmd, payload_len, ipcx flags)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApPortCommand {
    Open,
    Close,
    /// Power the port on (`true`) or off; zeroed arguments.
    SetPowerState(bool),
    DisplayRelease,
    /// The sink's hot-plug line, `u64 @ +0x10`.
    HotPlugDetectChange(bool),
    InterruptRequest,
    /// Routes the port to a crossbar endpoint, `u64 PortAttributes @ +0x00`.
    ConnectTo(PortAttributes),
    /// Asks whether a route is valid: return code `@ +0x10`, status `@ +0x20`.
    ValidateConnection(PortAttributes),
}

impl ApPortCommand {
    pub const fn cmd(self) -> u32 {
        match self {
            Self::Open => 4,
            Self::Close => 5,
            Self::SetPowerState(_) => 6,
            Self::DisplayRelease => 7,
            Self::HotPlugDetectChange(_) => 8,
            Self::InterruptRequest => 9,
            Self::ConnectTo(_) => 11,
            Self::ValidateConnection(_) => 12,
        }
    }

    pub const fn flags(self) -> u16 {
        match self {
            Self::DisplayRelease | Self::HotPlugDetectChange(_) | Self::InterruptRequest => 8,
            _ => 0,
        }
    }

    /// The payload length of the command and of its response.
    pub const fn payload_len(self) -> usize {
        match self {
            Self::Close | Self::SetPowerState(_) | Self::DisplayRelease | Self::InterruptRequest => 0x10,
            Self::ValidateConnection(_) => 0x30,
            Self::Open | Self::HotPlugDetectChange(_) | Self::ConnectTo(_) => 0x20,
        }
    }

    pub fn payload(self) -> Vec<u8> {
        let mut p = vec![0u8; self.payload_len()];
        match self {
            Self::HotPlugDetectChange(on) => p[0x10..0x18].copy_from_slice(&u64::from(on).to_le_bytes()),
            Self::ConnectTo(a) | Self::ValidateConnection(a) => p[..8].copy_from_slice(&a.encode().to_le_bytes()),
            _ => {}
        }
        p
    }

    /// Where the command's `IOReturn` sits in its response payload (§10.3: `+0x10` for
    /// `ConnectTo` and `ValidateConnection`, `+0x00` otherwise).
    pub const fn status_offset(self) -> usize {
        match self {
            Self::ConnectTo(_) | Self::ValidateConnection(_) => 0x10,
            _ => 0,
        }
    }

    /// Decodes the response payload of this command; None if it is shorter than the command's.
    pub fn decode_reply(self, payload: &[u8]) -> Option<PortReply> {
        if payload.len() < self.payload_len() {
            return None;
        }
        let result_flags = matches!(self, Self::ValidateConnection(_)).then(|| u32le(payload, 0x20));
        Some(PortReply { status: u32le(payload, self.status_offset()), result_flags })
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::Open => "Open",
            Self::Close => "Close",
            Self::SetPowerState(_) => "SetPowerState",
            Self::DisplayRelease => "DisplayRelease",
            Self::HotPlugDetectChange(_) => "HotPlugDetectChange",
            Self::InterruptRequest => "InterruptRequest",
            Self::ConnectTo(_) => "ConnectTo",
            Self::ValidateConnection(_) => "ValidateConnection",
        }
    }
}

/// The DCP's answer to an [`ApPortCommand`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PortReply {
    /// The command's `IOReturn` (`0` = success).
    pub status: u32,
    /// `ValidateConnection`'s validation result word (`+0x20`).
    pub result_flags: Option<u32>,
}

impl PortReply {
    /// True if both the response envelope's `status` and the command's own status are success.
    pub const fn is_ok(self, envelope_status: u32) -> bool {
        envelope_status == IO_RETURN_SUCCESS && self.status == IO_RETURN_SUCCESS
    }
}

/// Crossbar port types.
pub const PORT_TYPE_DP: u16 = 1;
pub const PORT_TYPE_HDMI: u16 = 6;
/// Crossbar endpoint of the `dptx-phy`.
pub const ENDPOINT_DPTX_PHY: u8 = 4;
/// Port role: downstream-facing.
pub const ROLE_DFP: u8 = 1;

/// The 64-bit route descriptor of `ConnectTo` / `ValidateConnection`:
/// `[7:0] role`, `[15:8] supports_hpd`, `[31:16] port_type`, `[35:32] port`,
/// `[39:36] endpoint`, `[41:40] domain`, `[47] address_valid`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PortAttributes {
    pub role: u8,
    pub supports_hpd: u8,
    pub port_type: u16,
    pub port: u8,
    pub endpoint: u8,
    pub domain: u8,
    pub address_valid: bool,
}

impl PortAttributes {
    /// A downstream route to `port` of the `dptx-phy` endpoint.
    pub const fn dptx(port_type: u16, port: u8) -> Self {
        Self { role: ROLE_DFP, supports_hpd: 1, port_type, port, endpoint: ENDPOINT_DPTX_PHY, domain: 0, address_valid: true }
    }

    pub const fn encode(self) -> u64 {
        self.role as u64
            | (self.supports_hpd as u64) << 8
            | (self.port_type as u64) << 16
            | ((self.port & 0xf) as u64) << 32
            | ((self.endpoint & 0xf) as u64) << 36
            | ((self.domain & 0x3) as u64) << 40
            | (self.address_valid as u64) << 47
    }

    pub const fn decode(v: u64) -> Self {
        Self {
            role: v as u8,
            supports_hpd: (v >> 8) as u8,
            port_type: (v >> 16) as u16,
            port: ((v >> 32) & 0xf) as u8,
            endpoint: ((v >> 36) & 0xf) as u8,
            domain: ((v >> 40) & 0x3) as u8,
            address_valid: v & 1 << 47 != 0,
        }
    }
}

/// DisplayPort link-rate codes (`SetLinkRate`, `GetMaxLinkRate`).
pub const LINK_RATE_RBR: u8 = 0x06;
pub const LINK_RATE_HBR: u8 = 0x0a;
pub const LINK_RATE_HBR2: u8 = 0x14;
pub const LINK_RATE_HBR3: u8 = 0x1e;

/// What the AP's PHY offers and is currently configured to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PortModel {
    pub max_link_rate: u8,
    pub max_lanes: u8,
    pub link_rate: u8,
    pub lanes: u8,
    pub downspread: bool,
    pub active: bool,
    pub supports_hpd: bool,
}

impl Default for PortModel {
    fn default() -> Self {
        Self { max_link_rate: LINK_RATE_HBR3, max_lanes: 4, link_rate: 0, lanes: 0, downspread: false, active: false, supports_hpd: true }
    }
}

/// One lane's drive levels, as link training steps them (DisplayPort `TRAINING_LANEx_SET`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LaneDrive {
    pub voltage_swing: u8,
    pub pre_emphasis: u8,
}

/// The per-lane levels of the last accepted `SetDriveSettings`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DriveSettings {
    pub lanes: u8,
    pub levels: [LaneDrive; 4],
}

impl DriveSettings {
    const ENVELOPE: usize = 0x20;
    const TRIPLE: usize = 12;

    /// The payload length of a drive-settings request for `lanes` lanes.
    pub const fn payload_len(lanes: usize) -> usize {
        Self::ENVELOPE + Self::TRIPLE * lanes
    }

    /// Decodes the triples of a request whose lane count is `count`: `(0, swing, pre-emphasis)`
    /// per lane, each level and their sum at most 3. None for anything else.
    fn decode(input: &[u8], count: u32) -> Option<Self> {
        if !matches!(count, 1 | 2 | 4) || input.len() != Self::payload_len(count as usize) {
            return None;
        }
        let mut levels = [LaneDrive::default(); 4];
        for (lane, level) in levels.iter_mut().enumerate().take(count as usize) {
            let at = Self::ENVELOPE + Self::TRIPLE * lane;
            let (zero, swing, pre) = (u32le(input, at), u32le(input, at + 4), u32le(input, at + 8));
            if zero != 0 || swing > 3 || pre > 3 || swing + pre > 3 {
                return None;
            }
            *level = LaneDrive { voltage_swing: swing as u8, pre_emphasis: pre as u8 };
        }
        Some(Self { lanes: count as u8, levels })
    }

    fn encode_triples(&self, out: &mut [u8]) {
        for (lane, level) in self.levels.iter().enumerate().take(usize::from(self.lanes)) {
            let at = Self::ENVELOPE + Self::TRIPLE * lane;
            out[at..at + 4].fill(0);
            out[at + 4..at + 8].copy_from_slice(&u32::from(level.voltage_swing).to_le_bytes());
            out[at + 8..at + 12].copy_from_slice(&u32::from(level.pre_emphasis).to_le_bytes());
        }
    }
}

/// PHY work a request asks for. The response is sent either way: a PHY failure is the
/// caller's to log, and the DCP sees it as a failed link-training step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PhyAction {
    Activate,
    Deactivate,
    SetLinkRate(u8),
    SetLanes(u8),
    SetDownspread(bool),
}

/// Something the DCP reported that the bring-up waits for or must log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PortEvent {
    DeviceNotResponding,
    DeviceBusyTimeout,
    DeviceNotStarted,
    InactiveSinkDetected,
    ForceHotPlugDetect,
    LinkConfigurationChanged,
}

/// The answer to one request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PortAnswer {
    pub request: PortRequest,
    pub status: u32,
    pub payload: Vec<u8>,
    pub action: Option<PhyAction>,
    pub event: Option<PortEvent>,
}

/// Answers the DCP's port requests and tracks the link it configured.
#[derive(Clone, Debug, Default)]
pub struct PortResponder {
    pub model: PortModel,
    pub requests: u32,
    pub last: Option<PortRequest>,
    /// The levels link training last asked for; a new link rate starts over without any.
    pub drive: Option<DriveSettings>,
}

impl PortResponder {
    pub fn new(model: PortModel) -> Self {
        Self { model, requests: 0, last: None, drive: None }
    }

    /// Validates and builds the response to `cmd` of `group` (`'ipcx' +0x02`), handing any PHY
    /// work back in `action`. Call [`Self::commit`] once the PHY succeeds so failed PHY
    /// transitions never update state.
    pub fn answer(&mut self, group: u16, cmd: u32, input: &[u8]) -> Result<PortAnswer, u32> {
        let Some(request) = PortRequest::from_cmd(cmd) else { return Err(crate::epic::IO_RETURN_UNSUPPORTED) };
        let per_lane = matches!(request, PortRequest::SetDriveSettings | PortRequest::GetDriveSettings);
        // The drive settings are served in their per-lane form only; nothing else has a group.
        if group != if per_lane { GROUP_LANE_DRIVE } else { GROUP_PORT } {
            return Err(crate::epic::IO_RETURN_UNSUPPORTED);
        }
        let mut drive = None;
        if per_lane {
            if input.len() < DriveSettings::ENVELOPE { return Err(crate::epic::IO_RETURN_BAD_ARGUMENT); }
            let set = request == PortRequest::SetDriveSettings;
            let count = u32le(input, if set { 0x10 } else { 0 });
            // Both name the lanes of the link being trained; the levels read back are those
            // last set for exactly these lanes.
            let found = if set { DriveSettings::decode(input, count) } else { self.drive.filter(|d| input.len() == DriveSettings::payload_len(usize::from(d.lanes))) };
            drive = found.filter(|d| u32::from(d.lanes) == count && d.lanes == self.model.lanes);
            if drive.is_none() {
                return Err(crate::epic::IO_RETURN_BAD_ARGUMENT);
            }
        } else if input.len() != request.payload_len() {
            return Err(crate::epic::IO_RETURN_BAD_ARGUMENT);
        }
        self.requests += 1;
        self.last = Some(request);
        let mut out = Vec::new();
        out.try_reserve_exact(input.len()).map_err(|_| crate::epic::IO_RETURN_UNSUPPORTED)?;
        out.extend_from_slice(input);
        let m = self.model;
        let arg = |at: usize| u64le(input, at);
        let put = |out: &mut [u8], at: usize, v: u64| out[at..at + 8].copy_from_slice(&v.to_le_bytes());
        let (mut action, mut event) = (None, None);
        match request {
            PortRequest::Activate => action = Some(PhyAction::Activate),
            PortRequest::Deactivate => action = Some(PhyAction::Deactivate),
            PortRequest::GetMaxDriveSettings => {
                put(&mut out, 0x10, 3 << 32);
                out[0x18..0x1c].copy_from_slice(&3u32.to_le_bytes());
            }
            PortRequest::GetMaxLinkRate => put(&mut out, 0x10, u64::from(m.max_link_rate)),
            PortRequest::GetLinkRate => put(&mut out, 0x10, u64::from(m.link_rate)),
            PortRequest::SetLinkRate => {
                let rate = input[0x10];
                if !matches!(rate, 0 | LINK_RATE_RBR | LINK_RATE_HBR | LINK_RATE_HBR2 | LINK_RATE_HBR3) {
                    return Err(crate::epic::IO_RETURN_BAD_ARGUMENT);
                }
                action = Some(PhyAction::SetLinkRate(rate));
            }
            PortRequest::GetMaxLaneCount => put(&mut out, 0x10, u64::from(m.max_lanes)),
            PortRequest::GetActiveLaneCount => put(&mut out, 0x10, u64::from(m.lanes)),
            PortRequest::SetActiveLaneCount => {
                let count = u32le(input, 0x10);
                if !matches!(count, 0 | 1 | 2 | 4) || count > u32::from(m.max_lanes) {
                    return Err(crate::epic::IO_RETURN_BAD_ARGUMENT);
                }
                action = Some(PhyAction::SetLanes(count as u8));
            }
            // Spread-spectrum clocking stays off: one PHY variable fewer during bring-up.
            PortRequest::GetSupportsDownspread => out[0x20] = 0,
            PortRequest::GetDownspread => put(&mut out, 0x10, u64::from(m.downspread)),
            PortRequest::SetDownspread => {
                action = Some(PhyAction::SetDownspread(arg(0x10) != 0));
            }
            PortRequest::GetSupportsLaneMapping => put(&mut out, 0x10, 0),
            PortRequest::GetSupportsHpd => put(&mut out, 0x10, u64::from(m.supports_hpd)),
            PortRequest::GetVirtualDeviceMode => put(&mut out, 0x10, 0),
            PortRequest::SetDisplayHints => out[0x70..0x90].fill(0),
            PortRequest::GetDriveSettings => {
                out[0x14..DriveSettings::ENVELOPE].fill(0);
                if let Some(d) = drive { d.encode_triples(&mut out); }
            }
            PortRequest::WillChangeLinkConfiguration | PortRequest::DidChangeLinkConfiguration => {
                event = Some(PortEvent::LinkConfigurationChanged);
            }
            PortRequest::DeviceNotResponding => event = Some(PortEvent::DeviceNotResponding),
            PortRequest::DeviceBusyTimeout => event = Some(PortEvent::DeviceBusyTimeout),
            PortRequest::DeviceNotStarted => event = Some(PortEvent::DeviceNotStarted),
            PortRequest::InactiveSinkDetected => event = Some(PortEvent::InactiveSinkDetected),
            PortRequest::ForceHotPlugDetect => event = Some(PortEvent::ForceHotPlugDetect),
            // The `dptx-phy` registers behind a level are not specified (§10.4.2): the request
            // is recorded and acknowledged with the PHY at its power-up level, where HBR2 trains.
            PortRequest::SetDriveSettings => self.drive = drive,
            PortRequest::SetLaneMap | PortRequest::SetResourceAvailable => {}
        }
        let at = request.status_offset();
        out[at..at + 4].copy_from_slice(&IO_RETURN_SUCCESS.to_le_bytes());
        Ok(PortAnswer { request, status: IO_RETURN_SUCCESS, payload: out, action, event })
    }

    /// Commits a [`PhyAction`] after hardware programming succeeded.
    pub fn commit(&mut self, action: PhyAction) {
        let m = &mut self.model;
        match action {
            PhyAction::Activate => {
                m.active = true;
                if m.lanes == 0 { m.lanes = m.max_lanes; }
            }
            PhyAction::Deactivate => m.active = false,
            PhyAction::SetLinkRate(rate) => {
                m.link_rate = rate;
                self.drive = None;
            }
            PhyAction::SetLanes(lanes) => m.lanes = lanes,
            PhyAction::SetDownspread(on) => m.downspread = on,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn port_attributes_bitfield() {
        // The route that ValidateConnection rejected live with portType 1.
        let dp = PortAttributes::dptx(PORT_TYPE_DP, 0);
        assert_eq!(dp.encode(), 0x0000_8040_0001_0101);
        assert_eq!(PortAttributes::decode(0x0000_8040_0001_0101), dp);
        let hdmi = PortAttributes::dptx(PORT_TYPE_HDMI, 1);
        assert_eq!(hdmi.encode(), 0x0000_8041_0006_0101);
        assert_eq!(PortAttributes::decode(hdmi.encode()), hdmi);
        let a = PortAttributes { role: 0xab, supports_hpd: 0xcd, port_type: 0x1234, port: 0xf, endpoint: 0xf, domain: 3, address_valid: false };
        assert_eq!(a.encode(), 0x0000_03ff_1234_cdab);
        assert_eq!(PortAttributes::decode(a.encode()), a);
        assert!(!PortAttributes::decode(1 << 46).address_valid, "only bit 47 marks the address valid");
    }

    #[test]
    fn ap_commands_match_the_wire_table() {
        let table: [(ApPortCommand, u32, usize, u16); 8] = [
            (ApPortCommand::Open, 4, 0x20, 0),
            (ApPortCommand::Close, 5, 0x10, 0),
            (ApPortCommand::SetPowerState(true), 6, 0x10, 0),
            (ApPortCommand::DisplayRelease, 7, 0x10, 8),
            (ApPortCommand::HotPlugDetectChange(true), 8, 0x20, 8),
            (ApPortCommand::InterruptRequest, 9, 0x10, 8),
            (ApPortCommand::ConnectTo(PortAttributes::dptx(PORT_TYPE_HDMI, 0)), 11, 0x20, 0),
            (ApPortCommand::ValidateConnection(PortAttributes::dptx(PORT_TYPE_HDMI, 0)), 12, 0x30, 0),
        ];
        for (c, cmd, len, flags) in table {
            assert_eq!((c.cmd(), c.payload().len(), c.flags()), (cmd, len, flags), "{}", c.name());
        }
        assert_eq!(u64le(&ApPortCommand::HotPlugDetectChange(true).payload(), 0x10), 1);
        let attrs = PortAttributes::dptx(PORT_TYPE_HDMI, 0);
        assert_eq!(u64le(&ApPortCommand::ConnectTo(attrs).payload(), 0), attrs.encode());
        assert!(ApPortCommand::SetPowerState(true).payload().iter().all(|&b| b == 0), "zeroed arguments");
    }

    #[test]
    fn hdmi_route_word_matches_the_dptx_phy() {
        let hdmi = PortAttributes::dptx(PORT_TYPE_HDMI, 0);
        assert_eq!(hdmi.encode(), 0x0000_8040_0006_0101);
        let validate = ApPortCommand::ValidateConnection(hdmi).payload();
        assert_eq!(validate[..8], [0x01, 0x01, 0x06, 0x00, 0x40, 0x80, 0x00, 0x00], "role, HPD, portType 6, address");
        assert!(validate[8..].iter().all(|&b| b == 0));
        assert_eq!(ApPortCommand::ConnectTo(hdmi).payload()[..8], validate[..8]);
    }

    #[test]
    fn port_command_replies_decode_at_their_status_slots() {
        let hdmi = PortAttributes::dptx(PORT_TYPE_HDMI, 0);
        let mut v = vec![0u8; 0x30];
        v[..8].copy_from_slice(&hdmi.encode().to_le_bytes());
        v[0x10..0x14].copy_from_slice(&0xe000_02c2u32.to_le_bytes());
        v[0x20..0x24].copy_from_slice(&0x5u32.to_le_bytes());
        let r = ApPortCommand::ValidateConnection(hdmi).decode_reply(&v).unwrap();
        assert_eq!(r, PortReply { status: 0xe000_02c2, result_flags: Some(5) });
        assert!(!r.is_ok(0), "bad argument from the command");
        assert_eq!(r.status, crate::epic::IO_RETURN_BAD_ARGUMENT);
        assert_eq!(ApPortCommand::ValidateConnection(hdmi).decode_reply(&v[..0x2c]), None, "short reply");

        let mut c = vec![0u8; 0x20];
        c[..8].copy_from_slice(&hdmi.encode().to_le_bytes());
        let r = ApPortCommand::ConnectTo(hdmi).decode_reply(&c).unwrap();
        assert_eq!(r, PortReply { status: 0, result_flags: None }, "status at +0x10, not the echoed route");
        assert!(r.is_ok(0));
        assert!(!r.is_ok(crate::epic::IO_RETURN_UNSUPPORTED), "a failed envelope fails the reply");

        let mut p = vec![0u8; 0x10];
        p[..4].copy_from_slice(&1u32.to_le_bytes());
        assert_eq!(ApPortCommand::SetPowerState(true).decode_reply(&p), Some(PortReply { status: 1, result_flags: None }));
        assert_eq!(ApPortCommand::SetPowerState(true).decode_reply(&p[..8]), None);
        assert_eq!(ApPortCommand::ConnectTo(hdmi).status_offset(), 0x10);
        assert_eq!(ApPortCommand::SetPowerState(true).status_offset(), 0);
    }

    #[test]
    fn every_request_has_a_name_size_and_status_slot() {
        for (i, r) in PortRequest::ALL.iter().enumerate() {
            assert_eq!(PortRequest::from_cmd(i as u32), Some(*r));
            assert!(r.status_offset() + 4 <= r.payload_len(), "{}", r.name());
        }
        assert_eq!(PortRequest::from_cmd(27), None);
        assert_eq!(PortRequest::SetDisplayHints.payload_len(), 0xa0);
        assert_eq!(PortRequest::GetSupportsDownspread.payload_len(), 0x30);
    }

    #[test]
    fn responder_answers_queries_and_hands_phy_work_back() {
        let mut p = PortResponder::new(PortModel::default());
        let q = |p: &mut PortResponder, r: PortRequest, input: &[u8]| p.answer(GROUP_PORT, r as u32, input).unwrap();
        let blank = |r: PortRequest| vec![0xeeu8; r.payload_len()];

        let a = q(&mut p, PortRequest::GetVirtualDeviceMode, &blank(PortRequest::GetVirtualDeviceMode));
        assert_eq!((u32le(&a.payload, 0), u64le(&a.payload, 0x10)), (0, 0), "status 0, not a virtual device");
        let a = q(&mut p, PortRequest::GetSupportsHpd, &blank(PortRequest::GetSupportsHpd));
        assert_eq!(u64le(&a.payload, 0x10), 1);
        let a = q(&mut p, PortRequest::Activate, &blank(PortRequest::Activate));
        assert_eq!((a.action, a.payload.len(), u32le(&a.payload, 0)), (Some(PhyAction::Activate), 0x10, 0));
        assert_eq!(u64le(&q(&mut p, PortRequest::GetMaxLaneCount, &[0; 0x20]).payload, 0x10), 4);
        assert_eq!(u64le(&q(&mut p, PortRequest::GetMaxLinkRate, &[0; 0x20]).payload, 0x10), u64::from(LINK_RATE_HBR3));
        let a = q(&mut p, PortRequest::GetMaxDriveSettings, &[0; 0x20]);
        assert_eq!((u64le(&a.payload, 0x10), u32le(&a.payload, 0x18)), (3 << 32, 3));

        let mut set = [0u8; 0x20];
        set[0x10] = LINK_RATE_HBR2;
        let act = q(&mut p, PortRequest::SetLinkRate, &set).action.unwrap();
        assert_eq!(act, PhyAction::SetLinkRate(LINK_RATE_HBR2));
        p.commit(act);
        assert_eq!(q(&mut p, PortRequest::GetLinkRate, &[0; 0x20]).payload[0x10], LINK_RATE_HBR2);
        set[0x10] = 2;
        let act = q(&mut p, PortRequest::SetActiveLaneCount, &set).action.unwrap();
        assert_eq!(act, PhyAction::SetLanes(2));
        p.commit(act);
        assert_eq!(u64le(&q(&mut p, PortRequest::GetActiveLaneCount, &[0; 0x20]).payload, 0x10), 2);
        set[0x10] = 3;
        assert_eq!(p.answer(GROUP_PORT, PortRequest::SetActiveLaneCount as u32, &set), Err(crate::epic::IO_RETURN_BAD_ARGUMENT));
        set[0x10] = 9;
        assert_eq!(p.answer(GROUP_PORT, PortRequest::SetActiveLaneCount as u32, &set), Err(crate::epic::IO_RETURN_BAD_ARGUMENT));

        assert_eq!(p.answer(GROUP_PORT, PortRequest::Activate as u32, &[0; 0x20]), Err(crate::epic::IO_RETURN_BAD_ARGUMENT), "oversized fixed request rejected");
        assert_eq!(p.answer(GROUP_LANE_DRIVE, PortRequest::Activate as u32, &[0; 0x10]), Err(crate::epic::IO_RETURN_UNSUPPORTED), "only the drive settings live in group 1");
        let a = q(&mut p, PortRequest::SetDisplayHints, &blank(PortRequest::SetDisplayHints));
        assert_eq!((u32le(&a.payload, 0x90), a.payload[0x70]), (0, 0));
        assert_eq!(&a.payload[..0x6c], &[0xee; 0x6c][..], "hints are echoed");
        let a = q(&mut p, PortRequest::DeviceNotResponding, &[0; 0x10]);
        assert_eq!((a.event, a.action), (Some(PortEvent::DeviceNotResponding), None));
        let act = q(&mut p, PortRequest::Deactivate, &[0; 0x10]).action.unwrap();
        assert_eq!(act, PhyAction::Deactivate);
        p.commit(act);
        assert!(!p.model.active);
        assert_eq!(p.answer(GROUP_PORT, 27, &[0; 0x10]), Err(crate::epic::IO_RETURN_UNSUPPORTED));
        assert_eq!(p.answer(GROUP_PORT, PortRequest::GetLinkRate as u32, &[]), Err(crate::epic::IO_RETURN_BAD_ARGUMENT), "short requests are rejected");
    }

    /// A `SetDriveSettings` as the firmware sends it: uninitialised envelope bytes around the
    /// lane count at `+0x10`, then one `(0, swing, pre-emphasis)` triple per lane.
    fn set_drive(lanes: u32, level: (u32, u32, u32)) -> Vec<u8> {
        let mut v = vec![0xeeu8; DriveSettings::payload_len(lanes as usize)];
        v[0x10..0x14].copy_from_slice(&lanes.to_le_bytes());
        for lane in 0..lanes as usize {
            for (i, w) in [level.0, level.1, level.2].into_iter().enumerate() {
                v[0x20 + lane * 12 + i * 4..][..4].copy_from_slice(&w.to_le_bytes());
            }
        }
        v
    }

    fn get_drive(lanes: u32) -> Vec<u8> {
        let mut v = vec![0xeeu8; DriveSettings::payload_len(lanes as usize)];
        v[..4].copy_from_slice(&lanes.to_le_bytes());
        v
    }

    #[test]
    fn drive_settings_follow_link_training() {
        const SET: u32 = PortRequest::SetDriveSettings as u32;
        const GET: u32 = PortRequest::GetDriveSettings as u32;
        const BAD: u32 = crate::epic::IO_RETURN_BAD_ARGUMENT;
        let mut p = PortResponder::new(PortModel::default());
        p.commit(PhyAction::SetLinkRate(LINK_RATE_HBR3));
        p.commit(PhyAction::SetLanes(4));
        assert_eq!(p.answer(GROUP_LANE_DRIVE, GET, &get_drive(4)), Err(BAD), "nothing set at this rate yet");

        // Training steps the swing 0..3 on all four lanes; every step is echoed with status 0.
        for swing in 0..=3 {
            let req = set_drive(4, (0, swing, 0));
            let a = p.answer(GROUP_LANE_DRIVE, SET, &req).unwrap();
            assert_eq!((a.request, a.status, a.action, a.payload.len()), (PortRequest::SetDriveSettings, 0, None, 0x50));
            assert_eq!(u32le(&a.payload, 0), 0, "status");
            assert_eq!(&a.payload[4..], &req[4..], "the envelope and the triples come back as sent");
            assert_eq!(p.drive, Some(DriveSettings { lanes: 4, levels: [LaneDrive { voltage_swing: swing as u8, pre_emphasis: 0 }; 4] }));
        }
        let a = p.answer(GROUP_LANE_DRIVE, GET, &get_drive(4)).unwrap();
        assert_eq!((u32le(&a.payload, 0), u32le(&a.payload, 0x10)), (4, 0), "lane count kept, status after it");
        assert_eq!(&a.payload[4..0x10], &[0xee; 0xc][..]);
        assert!(a.payload[0x14..0x20].iter().all(|&b| b == 0));
        assert_eq!(&a.payload[0x20..], &set_drive(4, (0, 3, 0))[0x20..], "the levels last set");

        // Limits: each level and their sum at most 3, a zero first word, the trained lane count.
        for (level, why) in [((0, 4, 0), "swing"), ((0, 0, 4), "pre-emphasis"), ((0, 2, 2), "sum"), ((1, 0, 0), "first word")] {
            assert_eq!(p.answer(GROUP_LANE_DRIVE, SET, &set_drive(4, level)), Err(BAD), "{why}");
        }
        assert!(p.answer(GROUP_LANE_DRIVE, SET, &set_drive(4, (0, 1, 2))).is_ok());
        assert_eq!(p.answer(GROUP_LANE_DRIVE, SET, &set_drive(2, (0, 1, 0))), Err(BAD), "not the active lane count");
        assert_eq!(p.answer(GROUP_LANE_DRIVE, SET, &set_drive(3, (0, 1, 0))), Err(BAD), "three lanes do not exist");
        assert_eq!(p.answer(GROUP_LANE_DRIVE, SET, &set_drive(4, (0, 1, 0))[..0x44]), Err(BAD), "a triple short");
        assert_eq!(p.answer(GROUP_LANE_DRIVE, SET, &[0; 0x1f]), Err(BAD), "no envelope");
        assert_eq!(p.answer(GROUP_LANE_DRIVE, GET, &get_drive(2)), Err(BAD), "levels were set for four lanes");
        assert_eq!(p.drive.map(|d| d.levels[3]), Some(LaneDrive { voltage_swing: 1, pre_emphasis: 2 }), "refused requests change nothing");
        assert_eq!(p.answer(GROUP_PORT, SET, &set_drive(4, (0, 1, 0))), Err(crate::epic::IO_RETURN_UNSUPPORTED), "the group-0 form is not served");
        assert_eq!(p.answer(GROUP_PORT, GET, &get_drive(4)), Err(crate::epic::IO_RETURN_UNSUPPORTED));

        // A new link rate restarts training without levels.
        p.commit(PhyAction::SetLinkRate(LINK_RATE_HBR2));
        assert_eq!((p.drive, p.answer(GROUP_LANE_DRIVE, GET, &get_drive(4))), (None, Err(BAD)));
        p.commit(PhyAction::SetLanes(2));
        assert!(p.answer(GROUP_LANE_DRIVE, SET, &set_drive(2, (0, 0, 0))).is_ok());
        let a = p.answer(GROUP_LANE_DRIVE, GET, &get_drive(2)).unwrap();
        assert_eq!((a.payload.len(), u32le(&a.payload, 0x10)), (0x38, 0));
        assert!(a.payload[0x14..].iter().all(|&b| b == 0), "level 0 on both lanes");
    }
}
