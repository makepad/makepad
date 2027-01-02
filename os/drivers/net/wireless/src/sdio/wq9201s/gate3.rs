//! Gate 3: from running Wi-Fi firmware to a station interface and a list of the networks around it.
//!
//! [`Operational::start_sta`] follows [`Operational::boot_wifi`]: it configures the firmware, starts the
//! radio and adds one station interface. [`Operational::scan`] then listens on a set of channels, or
//! asks on those where that is allowed. Every message comes from
//! `os/docs/hw/rk3566/wq9201s-sdio-protocol.md`, section 4; what is unknown there is sent as it was
//! recorded. Every wait is bounded, and a [`Gate3Error`] names the step that failed.
//!
//! What comes over the air is hostile input: a frame that does not parse is counted and never fails a
//! scan. Names and addresses of networks tell where the robot is, so `Debug` leaves them out.
#![forbid(unsafe_code)]

use super::super::SdioHost;
use super::boot::{BootFault, Incoming, Loader, WifiBootReport, WqScratch, MM_TASK, STEP_TIMEOUT_MS};
use super::wire::{control_frame_len, kind, le16, le32, start_control, Credits, FrameError, DATA_STREAM};
use super::Operational;
use core::fmt;

/// The tasks of the firmware that take messages here.
const SCANU_TASK: u16 = 4;
pub(super) const ME_TASK: u16 = 5;

/// The messages of this gate.
pub(in crate::sdio) mod msg {
    pub const MM_RESET_REQ: u16 = 0x0000;
    pub const MM_RESET_CFM: u16 = 0x0001;
    pub const MM_START_REQ: u16 = 0x0002;
    pub const MM_START_CFM: u16 = 0x0003;
    pub const MM_ADD_IF_REQ: u16 = 0x0006;
    pub const MM_ADD_IF_CFM: u16 = 0x0007;
    pub const MM_REMOVE_IF_REQ: u16 = 0x0008;
    pub const MM_REMOVE_IF_CFM: u16 = 0x0009;
    pub const MM_CHANNEL_SURVEY_IND: u16 = 0x004F;
    pub const MM_INFO_NOTIFY_REQ: u16 = 0x006F;
    pub const MM_INFO_NOTIFY_CFM: u16 = 0x0070;
    pub const MM_VERSION_EXT_REQ: u16 = 0x007C;
    pub const MM_VERSION_EXT_CFM: u16 = 0x007D;
    /// Only acknowledged.
    pub const MM_INI_CONF_REQ: u16 = 0x0080;
    /// Only acknowledged.
    pub const MM_REG_DM_CODE_REQ: u16 = 0x0084;
    pub const SCANU_START_REQ: u16 = 0x1000;
    pub const SCANU_START_CFM: u16 = 0x1001;
    pub const SCANU_RESULT_IND: u16 = 0x1004;
    pub const ME_CONFIG_REQ: u16 = 0x1400;
    pub const ME_CONFIG_CFM: u16 = 0x1401;
    pub const ME_CHAN_CONFIG_REQ: u16 = 0x1402;
    pub const ME_CHAN_CONFIG_CFM: u16 = 0x1403;
    pub const ME_SET_PS_MODE_REQ: u16 = 0x1413;
    pub const ME_SET_PS_MODE_CFM: u16 = 0x1414;
    pub const ME_TX_CREDIT_SIZE_REQ: u16 = 0x1419;
    pub const ME_TX_CREDIT_SIZE_CFM: u16 = 0x141A;
}
use msg::*;

/// The first start calibrates the radio, which was seen to take 553 ms.
const START_TIMEOUT_MS: u32 = 2500;
const SCAN_BASE_MS: u32 = 1500;
const SCAN_CHANNEL_MS: u32 = 250;
/// What a channel takes beyond a dwell time of the caller's choice.
const SCAN_SWITCH_MS: u32 = 140;
/// Above the time of [`SCAN_CHANNELS`] channels with the firmware's own dwell time.
const SCAN_LIMIT_MS: u32 = 30_000;

/// Parameters of `N` bytes from the fields that are not zero.
const fn layout<const N: usize>(fields: &[(usize, &[u8])]) -> [u8; N] {
    let mut bytes = [0; N];
    let mut n = 0;
    while n < fields.len() {
        let (at, field) = fields[n];
        let mut i = 0;
        while i < field.len() {
            bytes[at + i] = field[i];
            i += 1;
        }
        n += 1;
    }
    bytes
}

/// What the radio can do: one stream, up to 80 MHz.
const ME_CONFIG: [u8; 112] = layout(&[
    // HT: capabilities, A-MPDU, MCS 0 to 7.
    (0x00, &0x0963u16.to_le_bytes()),
    (0x02, &[0x1F]),
    (0x03, &[0xFF]),
    // VHT: capabilities, then MCS 0 to 9 and 390 Mbit/s, each way.
    (0x20, &0x3390_7131u32.to_le_bytes()),
    (0x24, &0xFFFEu16.to_le_bytes()),
    (0x26, &390u16.to_le_bytes()),
    (0x28, &0xFFFEu16.to_le_bytes()),
    (0x2A, &390u16.to_le_bytes()),
    // HE: MAC and PHY capabilities, MCS by width, PPE thresholds.
    (0x2C, &[0x02, 0x00, 0x02]),
    (0x32, &[0x06, 0x70, 0xFA, 0x5B, 0x0D, 0xC0, 0xCF, 0x04, 0x82, 0x32]),
    (0x3E, &[0xFE, 0xFF, 0xFE, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]),
    (0x4A, &[0x38, 0x1C, 0xC7, 0x01]),
    // Lifetime of a frame to send, widest channel, then HT, VHT and HE on.
    (0x64, &100u16.to_le_bytes()),
    (0x66, &[2, 1, 1, 1]),
    (0x6D, &[1]),
]);

/// The PHY's first parameter and the accuracy of the slow clock.
const MM_START: [u8; 92] = layout(&[(0x00, &15u32.to_le_bytes()), (0x44, &20u32.to_le_bytes())]);
const MM_INI_CONF: [u8; 36] = layout(&[(0, &[0x00, 0x20, 0x00, 0x01, 0x1D, 0x00, 0xBF, 0x00])]);
const MM_INFO_NOTIFY: [u8; 36] = layout(&[(0, &[0x00, 0xFF, 0x25, 0x00])]);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum Band {
    #[default]
    Ghz2 = 0,
    Ghz5 = 1,
}

impl Band {
    pub(super) const fn from_raw(raw: u8) -> Option<Band> {
        match raw {
            0 => Some(Band::Ghz2),
            1 => Some(Band::Ghz5),
            _ => None,
        }
    }
}

/// A channel, as the firmware takes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChanDef {
    /// Its centre in MHz.
    pub freq: u16,
    pub band: Band,
    /// [`ChanDef::NO_IR`] and [`ChanDef::RADAR`].
    pub flags: u8,
    /// The most power to send with, in dBm.
    pub tx_power: i8,
}

const _: () = assert!(core::mem::size_of::<ChanDef>() <= 6 && !core::mem::needs_drop::<ChanDef>());

impl ChanDef {
    const BYTES: usize = 6;
    /// The chip only listens here until it has heard an access point.
    pub const NO_IR: u8 = 1 << 0;
    /// Radar has precedence here.
    pub const RADAR: u8 = 1 << 2;

    pub(super) const fn to_bytes(self) -> [u8; Self::BYTES] {
        let [low, high] = self.freq.to_le_bytes();
        [low, high, self.band as u8, self.flags, self.tx_power as u8, 0]
    }

    /// Whether this is one of [`CHANNELS`], with no restriction lifted and no flag of unknown meaning.
    fn is_allowed(&self) -> bool {
        self.flags & !(Self::NO_IR | Self::RADAR) == 0 && CHANNELS.iter().any(|c| (c.freq, c.band) == (self.freq, self.band) && self.flags & c.flags == c.flags && self.tx_power <= c.tx_power)
    }
}

const CHANNELS_2GHZ: usize = 14;
const CHANNELS_5GHZ: usize = 25;

/// Every channel the firmware is told of, 2.4 GHz first. Only 1 to 11 are free to send on at once.
pub const CHANNELS: [ChanDef; CHANNELS_2GHZ + CHANNELS_5GHZ] = {
    let mut channels = [ChanDef { freq: 0, band: Band::Ghz2, flags: 0, tx_power: 20 }; CHANNELS_2GHZ + CHANNELS_5GHZ];
    let mut n = 0;
    while n < channels.len() {
        const RADAR: u8 = ChanDef::NO_IR | ChanDef::RADAR;
        let step = n as u16;
        let (freq, flags) = match step {
            0..=10 => (2412 + 5 * step, 0),
            11..=12 => (2412 + 5 * step, ChanDef::NO_IR),
            13 => (2484, ChanDef::NO_IR),
            14..=17 => (5180 + 20 * (step - 14), ChanDef::NO_IR),
            18..=21 => (5260 + 20 * (step - 18), RADAR),
            22..=33 => (5500 + 20 * (step - 22), RADAR),
            _ => (5745 + 20 * (step - 34), ChanDef::NO_IR),
        };
        channels[n].freq = freq;
        channels[n].flags = flags;
        if n >= CHANNELS_2GHZ {
            channels[n].band = Band::Ghz5;
        }
        n += 1;
    }
    channels
};

/// [`CHANNELS`], with room for 28 in the second band, and the number in each.
const ME_CHAN_CONFIG: [u8; 254] = {
    let mut bytes = [0; 254];
    let mut n = 0;
    while n < CHANNELS.len() {
        let channel = CHANNELS[n].to_bytes();
        let mut i = 0;
        while i < channel.len() {
            bytes[n * ChanDef::BYTES + i] = channel[i];
            i += 1;
        }
        n += 1;
    }
    bytes[0xFC] = CHANNELS_2GHZ as u8;
    bytes[0xFD] = CHANNELS_5GHZ as u8;
    bytes
};

/// The answer to the version message that ends the boot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FirmwareVersion {
    /// Most significant part first: 6.8.2.0 is the known release.
    pub version_lmac: [u8; 4],
    pub version_machw_1: u32,
    pub version_machw_2: u32,
    pub version_phy_1: u32,
    pub version_phy_2: u32,
    pub features: u32,
    pub max_sta_nb: u16,
    pub max_vif_nb: u8,
    /// Two letters.
    pub default_country: [u8; 2],
}

const _: () = assert!(core::mem::size_of::<FirmwareVersion>() <= 32 && !core::mem::needs_drop::<FirmwareVersion>());

impl FirmwareVersion {
    pub fn parse(param: &[u8]) -> Result<FirmwareVersion, FrameError> {
        let Ok(b) = <&[u8; 36]>::try_from(param) else { return Err(FrameError::Length) };
        Ok(FirmwareVersion {
            version_lmac: le32(b, 0x00).to_be_bytes(),
            version_machw_1: le32(b, 0x04),
            version_machw_2: le32(b, 0x08),
            version_phy_1: le32(b, 0x0C),
            version_phy_2: le32(b, 0x10),
            features: le32(b, 0x14),
            max_sta_nb: le16(b, 0x18),
            max_vif_nb: b[0x1A],
            default_country: [b[0x1B], b[0x1C]],
        })
    }
}

impl WifiBootReport {
    pub fn firmware_version(&self) -> Result<FirmwareVersion, FrameError> {
        FirmwareVersion::parse(self.version_cfm_bytes.get(..self.version_cfm_len as usize).ok_or(FrameError::Length)?)
    }
}

/// What [`Operational::start_sta`] found out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StaInitReport {
    /// For [`ScanConfig::vif_idx`] and [`Operational::remove_if`].
    pub vif_idx: u8,
    /// The frames the firmware has room for.
    pub tx_credits: u8,
    /// Of function 2, as last reported.
    pub fn2_credits: Credits,
    /// Of unknown meaning.
    pub version_ext: [u8; 23],
    /// Of unknown meaning.
    pub info: [u8; 6],
}

const _: () = assert!(core::mem::size_of::<StaInitReport>() <= 36 && !core::mem::needs_drop::<StaInitReport>());

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gate3Step {
    /// What the caller gave is checked. Nothing has been sent.
    CheckInput,
    VersionExt,
    TxCreditSize,
    Config,
    RegulatoryDomain,
    ChannelConfig,
    IniConfig,
    InfoNotify,
    /// The radio is calibrated and starts.
    Start,
    AddInterface,
    PowerSave,
    Scan,
    RemoveInterface,
    Reset,
}

/// A scan that the chip or the rules of a channel do not allow.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScanConfigError {
    /// None, or more than [`SCAN_CHANNELS`].
    ChannelCount(usize),
    /// The channel at this frequency is not in [`CHANNELS`], has lost a restriction it has there, or has an
    /// unknown flag.
    Channel(u16),
    /// More than [`SCAN_SSIDS`].
    SsidCount(usize),
    /// A name of more than 32 bytes.
    SsidLength(usize),
    /// More than [`SCAN_IE_BYTES`].
    IeLength(usize),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gate3Fault {
    /// The bus, the framing, or no answer in time.
    Link(BootFault),
    /// All zero or a group address: no station can have it.
    BadMac,
    /// The firmware has no room for frames.
    NoTxCredits,
    /// The firmware answered with this status.
    Refused(u8),
    ScanConfig(ScanConfigError),
}

impl From<BootFault> for Gate3Fault {
    fn from(e: BootFault) -> Self {
        Gate3Fault::Link(e)
    }
}

impl From<FrameError> for Gate3Fault {
    fn from(e: FrameError) -> Self {
        Gate3Fault::Link(e.into())
    }
}

/// A failed step. [`Operational::reset_mac`] or [`Operational::shut_down`] ends what it left running.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gate3Error {
    pub step: Gate3Step,
    pub fault: Gate3Fault,
}

/// The most channels of one scan.
pub const SCAN_CHANNELS: usize = 42;
/// The most names one scan asks for.
pub const SCAN_SSIDS: usize = 2;
/// The most extra elements in the requests of a scan.
pub const SCAN_IE_BYTES: usize = 200;
pub(super) const SSID_BYTES: usize = 32;
/// The parameters of a scan, without extra elements.
const SCAN_PARAM: usize = 340;

/// What to scan. It has no `Debug`, because it may name the owner's networks.
#[derive(Clone, Copy)]
pub struct ScanConfig<'a> {
    pub vif_idx: u8,
    /// 1 to [`SCAN_CHANNELS`] of [`CHANNELS`]. One without [`ChanDef::NO_IR`] is asked on.
    pub channels: &'a [ChanDef],
    /// The names to ask for; an empty one asks for every network. With none the scan only listens, on
    /// all channels.
    pub ssids: &'a [&'a [u8]],
    /// Extra elements for the requests.
    pub add_ies: &'a [u8],
    /// Sends no request at a CCK rate.
    pub no_cck: bool,
    /// On each channel, in microseconds. 0 leaves it to the firmware: 110 ms when it only listens.
    pub duration_us: u32,
}

impl<'a> ScanConfig<'a> {
    /// Only listens on `channels`, each for as long as the firmware does by itself. Nothing is sent.
    pub const fn passive(vif_idx: u8, channels: &'a [ChanDef]) -> Self {
        ScanConfig { vif_idx, channels, ssids: &[], add_ies: &[], no_cck: false, duration_us: 0 }
    }

    fn check(&self) -> Result<(), ScanConfigError> {
        if !(1..=SCAN_CHANNELS).contains(&self.channels.len()) {
            return Err(ScanConfigError::ChannelCount(self.channels.len()));
        }
        if let Some(channel) = self.channels.iter().find(|c| !c.is_allowed()) {
            return Err(ScanConfigError::Channel(channel.freq));
        }
        if self.ssids.len() > SCAN_SSIDS {
            return Err(ScanConfigError::SsidCount(self.ssids.len()));
        }
        if let Some(ssid) = self.ssids.iter().find(|s| s.len() > SSID_BYTES) {
            return Err(ScanConfigError::SsidLength(ssid.len()));
        }
        if self.add_ies.len() > SCAN_IE_BYTES {
            return Err(ScanConfigError::IeLength(self.add_ies.len()));
        }
        Ok(())
    }

    const fn param_len(&self) -> usize {
        SCAN_PARAM + self.add_ies.len()
    }

    /// Fills in the parameters, which are zero. They have to pass [`ScanConfig::check`].
    fn write(&self, param: &mut [u8]) {
        let listen_only = if self.ssids.is_empty() { ChanDef::NO_IR } else { 0 };
        for (wire, channel) in param.chunks_exact_mut(ChanDef::BYTES).zip(self.channels) {
            wire.copy_from_slice(&ChanDef { flags: channel.flags | listen_only, ..*channel }.to_bytes());
        }
        for (wire, ssid) in param[0x0FC..0x13E].chunks_exact_mut(1 + SSID_BYTES).zip(self.ssids) {
            wire[0] = ssid.len() as u8;
            wire[1..1 + ssid.len()].copy_from_slice(ssid);
        }
        // Of any access point.
        param[0x13E..0x144].fill(0xFF);
        param[0x148..0x14A].copy_from_slice(&(self.add_ies.len() as u16).to_le_bytes());
        param[0x14A..0x14E].copy_from_slice(&[self.vif_idx, self.channels.len() as u8, self.ssids.len() as u8, self.no_cck as u8]);
        param[0x150..0x154].copy_from_slice(&self.duration_us.to_le_bytes());
        param[SCAN_PARAM..].copy_from_slice(self.add_ies);
    }

    fn timeout_ms(&self) -> u32 {
        let channel_ms = (self.duration_us / 1000 + SCAN_SWITCH_MS).max(SCAN_CHANNEL_MS);
        (self.channels.len() as u32).saturating_mul(channel_ms).saturating_add(SCAN_BASE_MS).min(SCAN_LIMIT_MS)
    }
}

/// An access point that a scan has heard.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct ScanEntry {
    /// In MHz, where it was heard best.
    pub freq: u16,
    /// From its beacon, in the bits of 802.11.
    pub capability_info: u16,
    pub bssid: [u8; 6],
    ssid: [u8; SSID_BYTES],
    ssid_len: u8,
    /// The best seen, in dBm.
    pub rssi: i8,
    pub band: Band,
    /// The channel it names itself, or 0. Access points at 5 GHz rarely do.
    pub ds_channel: u8,
    /// It asks for WPA2 or WPA3.
    pub has_rsn: bool,
}

const _: () = assert!(core::mem::size_of::<ScanEntry>() <= 48 && !core::mem::needs_drop::<ScanEntry>());

impl ScanEntry {
    /// The name of the network; empty if the access point hides it.
    pub fn ssid(&self) -> &[u8] {
        &self.ssid[..self.ssid_len as usize]
    }

    /// One with this name and nothing else. For tests: a real one comes from a scan.
    #[cfg(any(test, feature = "sim"))]
    pub fn named(name: &[u8]) -> ScanEntry {
        let mut entry = ScanEntry { ssid_len: name.len() as u8, ..ScanEntry::default() };
        entry.ssid[..name.len()].copy_from_slice(name);
        entry
    }

    /// Reads the parameters of a scan result. `None` for anything but a whole beacon or probe response:
    /// half of one could pass a protected network off as an open one.
    fn parse(param: &[u8]) -> Option<ScanEntry> {
        let (meta, frame) = param.split_first_chunk::<12>()?;
        let (head, mut elements) = frame.split_first_chunk::<36>()?;
        if le16(meta, 0) as usize != frame.len() || !matches!(head[0], 0x80 | 0x50) {
            return None;
        }
        let mut entry = ScanEntry {
            freq: le16(meta, 4),
            band: Band::from_raw(meta[6])?,
            rssi: meta[9] as i8,
            bssid: [head[16], head[17], head[18], head[19], head[20], head[21]],
            capability_info: le16(head, 34),
            ..ScanEntry::default()
        };
        while let [id, len, rest @ ..] = elements {
            let (value, rest) = rest.split_at_checked(*len as usize)?;
            elements = rest;
            match (id, value) {
                // A hidden name is empty, or as long as the real one and zero.
                (0, _) if value.iter().all(|&b| b == 0) => {}
                (0, _) => {
                    // Nothing of a longer name ahead of it may stay.
                    entry.ssid = [0; SSID_BYTES];
                    entry.ssid.get_mut(..value.len())?.copy_from_slice(value);
                    entry.ssid_len = *len;
                }
                (3, [channel]) => entry.ds_channel = *channel,
                (48, _) => entry.has_rsn = true,
                _ => {}
            }
        }
        elements.is_empty().then_some(entry)
    }

    /// Takes in what another frame of the same access point says.
    fn merge(&mut self, newer: &ScanEntry) {
        if newer.ssid_len != 0 {
            (self.ssid, self.ssid_len) = (newer.ssid, newer.ssid_len);
        }
        if newer.rssi > self.rssi {
            (self.rssi, self.freq, self.band, self.ds_channel) = (newer.rssi, newer.freq, newer.band, newer.ds_channel);
        }
        (self.capability_info, self.has_rsn) = (newer.capability_info, newer.has_rsn);
    }
}

impl fmt::Debug for ScanEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ScanEntry")
            .field("bssid", &"<redacted>")
            .field("ssid", &"<redacted>")
            .field("freq", &self.freq)
            .field("band", &self.band)
            .field("ds_channel", &self.ds_channel)
            .field("rssi", &self.rssi)
            .field("capability_info", &self.capability_info)
            .field("has_rsn", &self.has_rsn)
            .finish()
    }
}

/// How busy a channel was while the chip listened.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChannelSurvey {
    /// In MHz.
    pub freq: u16,
    pub noise_dbm: i8,
    pub chan_time_us: u32,
    pub chan_time_busy_us: u32,
}

impl ChannelSurvey {
    fn parse(param: &[u8]) -> Option<ChannelSurvey> {
        let b = <&[u8; 12]>::try_from(param).ok()?;
        Some(ChannelSurvey { freq: le16(b, 0), noise_dbm: b[2] as i8, chan_time_us: le32(b, 4), chan_time_busy_us: le32(b, 8) })
    }
}

/// What the chip says of a frame it received outside a scan's results.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RxDescriptor {
    /// The bytes of the frame behind it.
    pub mpdu_len: u32,
    /// Of the first 20 MHz, in MHz.
    pub prim20_freq: u16,
    pub band: Band,
    /// 255 for none.
    pub vif_idx: u8,
    /// 255 for none.
    pub sta_idx: u8,
    /// [`RxDescriptor::ETHERNET`] or [`RxDescriptor::MANAGEMENT`].
    pub flags: u8,
}

impl RxDescriptor {
    pub const BYTES: usize = 80;
    /// Low nibble selects payload format; high nibble carries QoS priority/TID (e.g. `0x70` on EAPOL and DHCP).
    pub const MODE_MASK: u8 = 0x0F;
    /// Behind it is a frame of data, which the chip has turned into Ethernet.
    pub const ETHERNET: u8 = 0x00;
    /// Behind it is an 802.11 management frame.
    pub const MANAGEMENT: u8 = 0x02;

    pub const fn is_ethernet(self) -> bool { self.flags & Self::MODE_MASK == Self::ETHERNET }
    pub const fn is_management(self) -> bool { self.flags & Self::MODE_MASK == Self::MANAGEMENT }

    /// Splits the body of a received frame into its descriptor and the frame.
    pub fn split(body: &[u8]) -> Result<(RxDescriptor, &[u8]), FrameError> {
        let Some((head, mpdu)) = body.split_first_chunk::<{ Self::BYTES }>() else { return Err(FrameError::Length) };
        // Upper 16 bits carry firmware RX status/aggregation flags (0x4000 and 0x8000 observed on
        // unicast Ethernet RX); the lower 16 bits carry the exact MPDU/Ethernet payload length.
        let mpdu_len = u32::from(le16(head, 0x10));
        if mpdu_len as usize != mpdu.len() {
            return Err(FrameError::Length);
        }
        let band = Band::from_raw(head[0x40]).ok_or(FrameError::Marker)?;
        Ok((RxDescriptor { mpdu_len, prim20_freq: le16(head, 0x42), band, vif_idx: head[0x49], sta_idx: head[0x4A], flags: head[0x48] }, mpdu))
    }
}

/// What a scan brought besides its entries.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ScanSummary {
    /// The entries at the start of the caller's slice, one for each access point.
    pub stored: usize,
    /// Every result that parsed, repeated ones included.
    pub total_seen: u32,
    /// Those of access points the slice had no room for.
    pub dropped: u32,
    /// Results, surveys and received frames that did not parse.
    pub malformed: u32,
    /// Frames received that are no results, such as the requests of other stations.
    pub overheard: u32,
    /// The firmware's own count of its results. One byte, so no total for a long scan.
    pub reported: u8,
    pub survey_count: u32,
    /// The last one. A scan of one channel was seen to bring one.
    pub survey: Option<ChannelSurvey>,
}

const _: () = assert!(core::mem::size_of::<ScanSummary>() <= 56 && !core::mem::needs_drop::<ScanSummary>());

impl ScanSummary {
    fn take(&mut self, incoming: Incoming<'_>, out: &mut [ScanEntry]) {
        match incoming {
            Incoming::Message(SCANU_RESULT_IND, param) => match ScanEntry::parse(param) {
                Some(entry) => self.add(&entry, out),
                None => self.malformed += 1,
            },
            Incoming::Message(MM_CHANNEL_SURVEY_IND, param) => match ChannelSurvey::parse(param) {
                Some(survey) => {
                    self.survey = Some(survey);
                    self.survey_count += 1;
                }
                None => self.malformed += 1,
            },
            Incoming::Other(frame) if !frame.is_control && frame.stream == DATA_STREAM && frame.kind == kind::RX_FRAME => match RxDescriptor::split(frame.body) {
                Ok(_) => self.overheard += 1,
                Err(_) => self.malformed += 1,
            },
            _ => {}
        }
    }

    fn add(&mut self, entry: &ScanEntry, out: &mut [ScanEntry]) {
        self.total_seen += 1;
        if let Some(known) = out[..self.stored].iter_mut().find(|e| e.bssid == entry.bssid) {
            known.merge(entry);
        } else if let Some(free) = out.get_mut(self.stored) {
            *free = *entry;
            self.stored += 1;
        } else {
            self.dropped += 1;
        }
    }
}

impl<H: SdioHost> Operational<'_, H> {
    /// Configures the firmware that [`Operational::boot_wifi`] has started, starts the radio and adds a
    /// station with the address `wlan_mac`. The chip sends nothing by itself after it.
    pub fn start_sta(&mut self, wlan_mac: [u8; 6], scratch: &mut WqScratch<[u8]>) -> Result<StaInitReport, Gate3Error> {
        let mut firmware = Firmware::new(self, scratch, Gate3Step::CheckInput);
        firmware.start_sta(wlan_mac).map_err(|fault| firmware.error(fault))
    }

    /// Looks for access points, and puts them at the start of `out`, in the order they are heard. Waits
    /// until the scan is over: about 120 ms for each channel it only listens on. After an error `out`
    /// has what came before it.
    pub fn scan(&mut self, cfg: &ScanConfig<'_>, out: &mut [ScanEntry], scratch: &mut WqScratch<[u8]>) -> Result<ScanSummary, Gate3Error> {
        let mut firmware = Firmware::new(self, scratch, Gate3Step::CheckInput);
        firmware.scan(cfg, out).map_err(|fault| firmware.error(fault))
    }

    /// Removes an interface that [`Operational::start_sta`] added.
    pub fn remove_if(&mut self, vif_idx: u8, scratch: &mut WqScratch<[u8]>) -> Result<(), Gate3Error> {
        let mut firmware = Firmware::new(self, scratch, Gate3Step::RemoveInterface);
        firmware.request(MM_REMOVE_IF_REQ, MM_TASK, &[vif_idx], MM_REMOVE_IF_CFM, &mut [], STEP_TIMEOUT_MS).map(|_| ()).map_err(|fault| firmware.error(fault))
    }

    /// Stops the radio and forgets the interfaces. [`Operational::start_sta`] may follow.
    pub fn reset_mac(&mut self, scratch: &mut WqScratch<[u8]>) -> Result<(), Gate3Error> {
        let mut firmware = Firmware::new(self, scratch, Gate3Step::Reset);
        firmware.request(MM_RESET_REQ, MM_TASK, &[], MM_RESET_CFM, &mut [], STEP_TIMEOUT_MS).map(|_| ()).map_err(|fault| firmware.error(fault))
    }
}

/// The running Wi-Fi firmware, and what it is being asked.
struct Firmware<'o, 'c, 's, H: SdioHost> {
    link: Loader<'o, 'c, 's, H>,
    step: Gate3Step,
}

impl<'o, 'c, 's, H: SdioHost> Firmware<'o, 'c, 's, H> {
    fn new(chip: &'o mut Operational<'c, H>, scratch: &'s mut WqScratch<[u8]>, step: Gate3Step) -> Self {
        Firmware { link: Loader::booted(chip, scratch), step }
    }

    fn error(&self, fault: Gate3Fault) -> Gate3Error {
        Gate3Error { step: self.step, fault }
    }

    /// Sends a message whose confirmation has to fill `out` exactly.
    fn request(&mut self, id: u16, task: u16, param: &[u8], confirm: u16, out: &mut [u8], timeout_ms: u32) -> Result<Credits, Gate3Fault> {
        Ok(self.link.request(id, task, param, confirm, out, timeout_ms)?)
    }

    fn start_sta(&mut self, wlan_mac: [u8; 6]) -> Result<StaInitReport, Gate3Fault> {
        if wlan_mac == [0; 6] || wlan_mac[0] & 1 != 0 {
            return Err(Gate3Fault::BadMac);
        }
        self.step = Gate3Step::VersionExt;
        let mut version_ext = [0; 23];
        self.request(MM_VERSION_EXT_REQ, MM_TASK, &[], MM_VERSION_EXT_CFM, &mut version_ext, STEP_TIMEOUT_MS)?;
        self.step = Gate3Step::TxCreditSize;
        let mut tx_credits = [0];
        self.request(ME_TX_CREDIT_SIZE_REQ, ME_TASK, &[], ME_TX_CREDIT_SIZE_CFM, &mut tx_credits, STEP_TIMEOUT_MS)?;
        let [tx_credits] = tx_credits;
        if tx_credits == 0 {
            return Err(Gate3Fault::NoTxCredits);
        }
        self.step = Gate3Step::Config;
        self.request(ME_CONFIG_REQ, ME_TASK, &ME_CONFIG, ME_CONFIG_CFM, &mut [], STEP_TIMEOUT_MS)?;
        self.step = Gate3Step::RegulatoryDomain;
        self.link.send_control_ack_only(MM_REG_DM_CODE_REQ, MM_TASK, &[0], STEP_TIMEOUT_MS)?;
        self.step = Gate3Step::ChannelConfig;
        self.request(ME_CHAN_CONFIG_REQ, ME_TASK, &ME_CHAN_CONFIG, ME_CHAN_CONFIG_CFM, &mut [], STEP_TIMEOUT_MS)?;
        self.step = Gate3Step::IniConfig;
        self.link.send_control_ack_only(MM_INI_CONF_REQ, MM_TASK, &MM_INI_CONF, STEP_TIMEOUT_MS)?;
        self.step = Gate3Step::InfoNotify;
        let mut info = [0; 6];
        // The recorded start asks twice, and nobody knows what for.
        for _ in 0..2 {
            self.request(MM_INFO_NOTIFY_REQ, MM_TASK, &MM_INFO_NOTIFY, MM_INFO_NOTIFY_CFM, &mut info, STEP_TIMEOUT_MS)?;
        }
        self.step = Gate3Step::Start;
        self.request(MM_START_REQ, MM_TASK, &MM_START, MM_START_CFM, &mut [], START_TIMEOUT_MS)?;
        self.step = Gate3Step::AddInterface;
        // A station, a byte of padding, its address; no P2P, and padding.
        let mut interface = [0; 10];
        interface[2..8].copy_from_slice(&wlan_mac);
        let mut added = [0; 2];
        self.request(MM_ADD_IF_REQ, MM_TASK, &interface, MM_ADD_IF_CFM, &mut added, STEP_TIMEOUT_MS)?;
        let [status, vif_idx] = added;
        if status != 0 {
            return Err(Gate3Fault::Refused(status));
        }
        self.step = Gate3Step::PowerSave;
        let fn2_credits = self.request(ME_SET_PS_MODE_REQ, ME_TASK, &[0], ME_SET_PS_MODE_CFM, &mut [], STEP_TIMEOUT_MS)?;
        Ok(StaInitReport { vif_idx, tx_credits, fn2_credits, version_ext, info })
    }

    fn scan(&mut self, cfg: &ScanConfig<'_>, out: &mut [ScanEntry]) -> Result<ScanSummary, Gate3Fault> {
        cfg.check().map_err(Gate3Fault::ScanConfig)?;
        self.step = Gate3Step::Scan;
        cfg.write(start_control(self.link.buf, self.link.chip.session.control_seq, SCANU_START_REQ, SCANU_TASK, cfg.param_len()));
        let mut summary = ScanSummary::default();
        let mut confirmed = Err(FrameError::Length);
        self.link.exchange(SCANU_START_REQ, control_frame_len(cfg.param_len()), Some(SCANU_START_CFM), cfg.timeout_ms(), &mut |incoming| match incoming {
            Incoming::Message(SCANU_START_CFM, param) => confirmed = <[u8; 3]>::try_from(param).map_err(|_| FrameError::Length),
            other => summary.take(other, out),
        })?;
        let [_, status, reported] = confirmed?;
        if status != 0 {
            return Err(Gate3Fault::Refused(status));
        }
        summary.reported = reported;
        Ok(summary)
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::super::sim::{beacon, message, probe_request, SimSdioCard, WqChip, WqFault};
    use super::super::boot::tests::{booted, sim};
    use super::super::tests::chip;
    use super::super::Wq9201s;
    use super::*;
    use std::format;
    use std::vec::Vec;

    const MAC: [u8; 6] = [2, 0, 0, 0, 0, 1];
    /// WPA2 with a pre-shared key.
    const RSN: [u8; 22] = [48, 20, 1, 0, 0, 0x0F, 0xAC, 4, 1, 0, 0, 0x0F, 0xAC, 4, 1, 0, 0, 0x0F, 0xAC, 2, 0, 0];
    const NET: [u8; 5] = [0, 3, b'n', b'e', b't'];

    fn listen(channels: &[ChanDef]) -> ScanConfig<'_> {
        ScanConfig::passive(0, channels)
    }

    fn start(wifi: &mut Wq9201s<SimSdioCard>) -> Result<StaInitReport, Gate3Error> {
        chip(wifi).start_sta(MAC, &mut WqScratch::new())
    }

    fn scan(wifi: &mut Wq9201s<SimSdioCard>, cfg: &ScanConfig<'_>, out: &mut [ScanEntry]) -> Result<ScanSummary, Gate3Error> {
        chip(wifi).scan(cfg, out, &mut WqScratch::new())
    }

    pub fn sim_mut(wifi: &mut Wq9201s<SimSdioCard>) -> &mut WqChip {
        wifi.host.chip.as_mut().unwrap()
    }

    pub fn station() -> Wq9201s<SimSdioCard> {
        let (mut wifi, _) = booted(WqFault::None);
        start(&mut wifi).unwrap();
        wifi
    }

    /// Scans channel 6 while `air` is on it.
    fn hear(air: &[Vec<u8>], out: &mut [ScanEntry]) -> ScanSummary {
        let mut wifi = station();
        sim_mut(&mut wifi).air = air.to_vec();
        scan(&mut wifi, &listen(&CHANNELS[5..6]), out).unwrap()
    }

    pub fn ids(wifi: &Wq9201s<SimSdioCard>) -> Vec<u16> {
        sim(wifi).messages.iter().map(|m| m.1).collect()
    }

    #[test]
    fn the_version_has_its_documented_fields() {
        let (_, mut report) = booted(WqFault::None);
        let version = FirmwareVersion {
            version_lmac: [6, 8, 2, 0],
            version_machw_1: 0x0012_FFFB,
            version_machw_2: 0x0001_4047,
            version_phy_1: 0x0200_0000,
            version_phy_2: 0,
            features: 0xD03B_FFFF,
            max_sta_nb: 12,
            max_vif_nb: 4,
            default_country: *b"CN",
        };
        assert_eq!(report.firmware_version(), Ok(version));
        for len in [0, 35, 37, 65] {
            report.version_cfm_len = len;
            assert_eq!(report.firmware_version(), Err(FrameError::Length), "{len}");
        }
    }

    #[test]
    fn a_station_starts_in_the_recorded_order() {
        for apart in [false, true] {
            let (mut wifi, _) = booted(WqFault::None);
            sim_mut(&mut wifi).answers_apart = apart;
            let before = wifi.host.now_ms;
            let report = start(&mut wifi).unwrap();
            assert!((550..700).contains(&(wifi.host.now_ms - before)), "the calibration is waited for");
            let order = [0x0004, 0x007C, 0x1419, 0x1400, 0x0084, 0x1402, 0x0080, 0x006F, 0x006F, 0x0002, 0x0006, 0x1413];
            assert_eq!(ids(&wifi), order);
            assert!(sim(&wifi).messages.iter().map(|m| m.0).eq(1..=12));
            assert_eq!(report.fn2_credits, Credits { window: 0x77, tx_done_seq: 12, tx_credit_head: 0x77 + 12, active_mask: 3 });
            assert_eq!((report.vif_idx, report.tx_credits, report.info), (0, 0x77, [0x25, 0, 2, 0, 0, 0x11]));
            assert!(report.version_ext.into_iter().eq(1..=23));

            let mut scratch = WqScratch::new();
            assert_eq!(chip(&mut wifi).remove_if(report.vif_idx, &mut scratch), Ok(()));
            assert_eq!(chip(&mut wifi).reset_mac(&mut scratch), Ok(()));
            assert_eq!(ids(&wifi)[12..], [0x0008, 0x0000]);
            let before = wifi.host.now_ms;
            start(&mut wifi).unwrap();
            assert!(wifi.host.now_ms - before < 100, "the radio is calibrated by now");
        }
    }

    #[test]
    fn every_failure_names_its_step_and_ends_in_time() {
        use Gate3Step::*;
        let no_answer = Gate3Fault::Link(BootFault::NoAnswer(super::super::wire::IoFn::Wlan));
        let length = Gate3Fault::Link(BootFault::Frame(FrameError::Length));
        let steps = [
            (0x007C, VersionExt),
            (0x1419, TxCreditSize),
            (0x1400, Config),
            (0x0084, RegulatoryDomain),
            (0x1402, ChannelConfig),
            (0x0080, IniConfig),
            (0x006F, InfoNotify),
            (0x0002, Start),
            (0x0006, AddInterface),
            (0x1413, PowerSave),
        ];
        let mut cases = Vec::from([(WqFault::NoTxRoom, TxCreditSize, Gate3Fault::NoTxCredits), (WqFault::Refuses(0x0006), AddInterface, Gate3Fault::Refused(9))]);
        for (id, step) in steps {
            cases.push((WqFault::Unacked(id), step, no_answer));
            if !matches!(step, RegulatoryDomain | IniConfig) {
                cases.extend([(WqFault::Unconfirmed(id), step, no_answer), (WqFault::LongConfirm(id), step, length)]);
            }
        }
        for (fault, step, expected) in cases {
            let (mut wifi, _) = booted(fault);
            let before = wifi.host.now_ms;
            assert_eq!(start(&mut wifi), Err(Gate3Error { step, fault: expected }), "{fault:?}");
            assert!(wifi.host.now_ms - before < 4000, "{fault:?}");
            assert_eq!(sim(&wifi).int_enable(), 0x07, "{fault:?}");
        }

        for (fault, expected) in [(WqFault::Unacked(0x1000), no_answer), (WqFault::Unconfirmed(0x1000), no_answer), (WqFault::LongConfirm(0x1000), length), (WqFault::Refuses(0x1000), Gate3Fault::Refused(9))] {
            let mut wifi = station();
            sim_mut(&mut wifi).fault = fault;
            let before = wifi.host.now_ms;
            assert_eq!(scan(&mut wifi, &listen(&CHANNELS[..1]), &mut []), Err(Gate3Error { step: Scan, fault: expected }), "{fault:?}");
            assert!(wifi.host.now_ms - before < 2000, "{fault:?}");
        }
    }

    #[test]
    fn a_listening_scan_ends_in_a_clean_shutdown() {
        let (mut wifi, report) = booted(WqFault::None);
        let (mut scratch, mut out) = (WqScratch::new(), [ScanEntry::default(); 2]);
        let vif_idx = chip(&mut wifi).start_sta(report.chip_info.wlan_mac, &mut scratch).unwrap().vif_idx;
        sim_mut(&mut wifi).air = Vec::from([beacon(1, -40, &NET)]);
        let summary = chip(&mut wifi).scan(&ScanConfig::passive(vif_idx, &CHANNELS[..1]), &mut out, &mut scratch).unwrap();
        assert_eq!((summary.stored, out[0].rssi), (1, -40));
        assert_eq!(sim(&wifi).last_param[..6], [0x6C, 0x09, 0, 1, 20, 0], "2412 MHz, without a request");
        assert_eq!(chip(&mut wifi).remove_if(vif_idx, &mut scratch), Ok(()));
        assert_eq!(chip(&mut wifi).shut_down(&mut scratch), Ok(()));
        assert_eq!((ids(&wifi).last(), sim(&wifi).log.last(), sim(&wifi).int_enable()), (Some(&0x0008), Some(&(0xB1, 0)), 0));
    }

    #[test]
    fn a_late_answer_is_not_taken_for_a_new_one() {
        let mut wifi = station();
        sim_mut(&mut wifi).air = Vec::from([message(0x1001, &[0, 7, 0])]);
        // The end of the scan is heard early, so its real end is still to come.
        assert_eq!(scan(&mut wifi, &listen(&CHANNELS[..1]), &mut []).unwrap_err().fault, Gate3Fault::Refused(7));
        sim_mut(&mut wifi).air = Vec::from([beacon(1, -40, &NET)]);
        let mut out = [ScanEntry::default(); 1];
        assert_eq!(scan(&mut wifi, &listen(&CHANNELS[..1]), &mut out).unwrap().stored, 1);
    }

    #[test]
    fn no_message_goes_out_without_credit() {
        let (mut wifi, _) = booted(WqFault::WlanStalls);
        let mut scratch = WqScratch::new();
        let refused = loop {
            if let Err(e) = chip(&mut wifi).reset_mac(&mut scratch) {
                break e;
            }
        };
        assert_eq!(refused, Gate3Error { step: Gate3Step::Reset, fault: Gate3Fault::Link(BootFault::NoCredit(super::super::wire::IoFn::Wlan)) });
        assert!((118..=120).contains(&ids(&wifi).len()), "the 119 of the window");
    }

    #[test]
    fn a_bad_address_or_scan_sends_nothing() {
        let (mut wifi, _) = booted(WqFault::None);
        for mac in [[0; 6], [0xFF; 6], [1, 0, 0, 0, 0, 1]] {
            assert_eq!(chip(&mut wifi).start_sta(mac, &mut WqScratch::new()), Err(Gate3Error { step: Gate3Step::CheckInput, fault: Gate3Fault::BadMac }));
        }
        use ScanConfigError::*;
        let one = &CHANNELS[..1];
        let many = [CHANNELS[0]; 43];
        // Radar or not, a 5 GHz channel is never asked on at once; nor is an unknown one scanned.
        let free = [ChanDef { flags: 0, ..CHANNELS[14] }];
        let no_radar = [ChanDef { flags: ChanDef::NO_IR, ..CHANNELS[18] }];
        let loud = [ChanDef { tx_power: 21, ..CHANNELS[0] }];
        let unknown = [ChanDef { freq: 2413, ..CHANNELS[0] }];
        let odd_flag = [ChanDef { flags: 1 << 1, ..CHANNELS[0] }];
        let high_flag = [ChanDef { flags: CHANNELS[18].flags | 1 << 7, ..CHANNELS[18] }];
        let name: &[u8] = &[b'a'; 33];
        for (cfg, error) in [
            (listen(&[]), ChannelCount(0)),
            (listen(&many), ChannelCount(43)),
            (listen(&free), Channel(5180)),
            (listen(&no_radar), Channel(5260)),
            (listen(&loud), Channel(2412)),
            (listen(&unknown), Channel(2413)),
            (listen(&odd_flag), Channel(2412)),
            (listen(&high_flag), Channel(5260)),
            (ScanConfig { ssids: &[&[], &[], &[]], ..listen(one) }, SsidCount(3)),
            (ScanConfig { ssids: &[name], ..listen(one) }, SsidLength(33)),
            (ScanConfig { add_ies: &[0; 201], ..listen(one) }, IeLength(201)),
        ] {
            assert_eq!(scan(&mut wifi, &cfg, &mut []), Err(Gate3Error { step: Gate3Step::CheckInput, fault: Gate3Fault::ScanConfig(error) }));
        }
        assert_eq!(ids(&wifi), [4]);
    }

    #[test]
    fn a_scan_request_has_its_documented_bytes() {
        let mut wifi = station();
        // The recorded one: channel 1, only listening, though the channel is free to send on.
        scan(&mut wifi, &listen(&CHANNELS[..1]), &mut []).unwrap();
        let mut expected = Vec::from([0; 340]);
        expected[..6].copy_from_slice(&[0x6C, 0x09, 0, 1, 20, 0]);
        expected[0x13E..0x144].fill(0xFF);
        expected[0x14B] = 1;
        assert_eq!(sim(&wifi).last_param, expected);

        // By name, with extra elements, on every channel.
        let cfg = ScanConfig { ssids: &[b"net", &[b'x'; 32]], add_ies: &[9; 139], no_cck: true, duration_us: 0x0001_0203, ..listen(&CHANNELS) };
        scan(&mut wifi, &cfg, &mut []).unwrap();
        let param = &sim(&wifi).last_param;
        assert_eq!(param.len(), 479);
        assert_eq!(param[..6], [0x6C, 0x09, 0, 0, 20, 0], "free to ask on");
        assert_eq!(param[18 * 6..][..6], [0x8C, 0x14, 1, 5, 20, 0], "5260 MHz");
        assert_eq!((&param[0xFC..0x101], &param[0x11D..0x11F], param[0x13D]), (&[3, b'n', b'e', b't', 0][..], &[32, b'x'][..], b'x'));
        assert_eq!(param[0x148..0x154], [139, 0, 0, 39, 2, 1, 0, 0, 3, 2, 1, 0]);
        assert_eq!(param[0x154..], [9; 139]);
        let longest = ScanConfig { duration_us: u32::MAX, ..listen(&CHANNELS) };
        assert_eq!((listen(&CHANNELS[..1]).timeout_ms(), listen(&CHANNELS).timeout_ms(), longest.timeout_ms()), (1750, 11_250, 30_000));
    }

    #[test]
    fn a_scan_lists_each_access_point_once() {
        let hidden = [0, 3, 0, 0, 0, 3, 1, 6];
        let air = [
            beacon(1, -75, &hidden),
            probe_request(&[0x40; 46]),
            beacon(2, -60, &[&NET[..], &RSN].concat()),
            beacon(1, -50, &[&[0, 2, b'h', b'i', 3, 1, 6][..], &RSN].concat()),
            beacon(1, -80, &[&hidden[..], &RSN].concat()),
            beacon(3, -40, &[]),
        ];
        for apart in [false, true] {
            let mut wifi = station();
            let chip = sim_mut(&mut wifi);
            (chip.answers_apart, chip.air) = (apart, air.to_vec());
            let mut out = [ScanEntry::default(); 2];
            let summary = scan(&mut wifi, &listen(&CHANNELS[5..6]), &mut out).unwrap();
            let survey = ChannelSurvey { freq: 2412, noise_dbm: -94, chan_time_us: 110_000, chan_time_busy_us: 31 };
            let expected = ScanSummary { stored: 2, total_seen: 5, dropped: 1, malformed: 0, overheard: 1, reported: 5, survey_count: 1, survey: Some(survey) };
            assert_eq!(summary, expected);
            let [one, two] = out;
            assert_eq!((one.bssid, one.ssid(), one.rssi, one.ds_channel, one.has_rsn), ([2, 0, 0, 0, 0, 1], &b"hi"[..], -50, 6, true));
            assert_eq!((two.bssid, two.ssid(), two.rssi, two.ds_channel, two.has_rsn), ([2, 0, 0, 0, 0, 2], &b"net"[..], -60, 0, true));
            assert_eq!((one.freq, one.band, one.capability_info), (2437, Band::Ghz2, 0x0411));
        }
    }

    #[test]
    fn what_does_not_parse_is_counted_and_fails_no_scan() {
        let mut out = [ScanEntry::default(); 4];
        let whole = beacon(1, -50, &NET);
        // The parameters start behind the two headers; 5 elements' bytes, then padding and footer.
        let param = &whole[32..32 + 12 + 36 + NET.len()];
        let changed = |at: usize, value: u8| {
            let mut bad = param.to_vec();
            bad[at] = value;
            message(0x1004, &bad)
        };
        let long_name = [&[0u8, 33][..], &[b'a'; 33]].concat();
        let mut wrong_length = probe_request(&[0x40; 46]);
        wrong_length[0x28] += 1;
        let air = [
            beacon(2, -50, &[0, 4, b'n', b'e', b't']),
            beacon(2, -50, &[&NET[..], &[48]].concat()),
            beacon(2, -50, &long_name),
            changed(0, 1),
            changed(6, 7),
            changed(12, 0xB0),
            message(0x1004, &param[..47]),
            message(0x1004, &[]),
            message(0x004F, &[0; 11]),
            wrong_length,
            whole.clone(),
        ];
        let summary = hear(&air, &mut out);
        assert_eq!((summary.stored, summary.total_seen, summary.malformed, summary.overheard), (1, 1, 10, 0));
        assert_eq!((out[0].ssid(), out[1]), (&b"net"[..], ScanEntry::default()));
        // Of two names the last one counts, and nothing stays of the first.
        hear(&[beacon(1, -50, &[&[0, 5, b'o', b't', b'h', b'e', b'r'][..], &NET].concat())], &mut out);
        assert!(out[0].ssid() == b"net" && out[0].ssid[3..] == [0; 29]);
        // Every cut of the longest result ends in time and in bounds.
        let full = beacon(1, -50, &[&NET[..], &RSN].concat());
        for len in 0..12 + 36 + 27 {
            let mut cut = full[32..32 + len].to_vec();
            if len >= 2 {
                cut[..2].copy_from_slice(&(len as u16).wrapping_sub(12).to_le_bytes());
            }
            assert_eq!(ScanEntry::parse(&cut).is_some(), [48, 53].contains(&len), "{len}");
        }
    }

    #[test]
    fn more_than_the_buffer_holds_is_an_error() {
        let mut wifi = station();
        sim_mut(&mut wifi).air = Vec::from([message(0x1004, &[0; 4100])]);
        let e = scan(&mut wifi, &listen(&CHANNELS[..1]), &mut []).unwrap_err();
        assert!(e.step == Gate3Step::Scan && matches!(e.fault, Gate3Fault::Link(BootFault::TooLong(_, 4136))), "{e:?}");
        assert_eq!(sim(&wifi).int_enable(), 0x07, "function 2 may ask for service again");
    }

    #[test]
    fn a_received_frame_has_its_documented_descriptor() {
        let frame = probe_request(&[0x40; 46]);
        let body = &frame[0x18..][..126];
        let expected = RxDescriptor { mpdu_len: 46, prim20_freq: 2412, band: Band::Ghz2, vif_idx: 0xFF, sta_idx: 0xFF, flags: RxDescriptor::MANAGEMENT };
        assert_eq!(RxDescriptor::split(body), Ok((expected, &[0x40; 46][..])));
        for len in 0..126 {
            assert_eq!(RxDescriptor::split(&body[..len]), Err(FrameError::Length), "{len}");
        }
        // Firmware sets upper-16-bit flags (0x4000 and 0x8000 observed on unicast Ethernet RX) while keeping the exact length in the low 16 bits.
        for hi in [0x40u8, 0x80, 0xC0] {
            let mut with_flags = body.to_vec();
            with_flags[0x13] |= hi;
            assert_eq!(RxDescriptor::split(&with_flags), Ok((expected, &[0x40; 46][..])), "{hi:#x}");
        }
        let mut bad_len = body.to_vec();
        bad_len[0x10] ^= 1;
        assert_eq!(RxDescriptor::split(&bad_len), Err(FrameError::Length));
    }

    #[test]
    fn debug_tells_neither_name_nor_address() {
        let mut out = [ScanEntry::default(); 1];
        hear(&[beacon(0xAB, -50, &NET)], &mut out);
        let text = format!("{out:?}");
        assert!(text.contains("2437") && text.matches("<redacted>").count() == 2, "{text}");
        assert!(["net", "110", "171", "0xAB"].iter().all(|secret| !text.contains(secret)), "{text}");
    }
}
