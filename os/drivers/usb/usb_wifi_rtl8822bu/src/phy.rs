//! The external `MPRTPHY1` radio profile, indirect RF access and channel tuning
//! (`usb.rtl8822bu`, "Baseband, RF and channel tuning"). The vendor-tuned values live in the
//! user's file alone. This source holds the documented fields and none of those tables.
use crate::efuse::{Efuse, PowerRecord};
use crate::regs::{self as r, Bus};
use crate::Error;
use alloc::vec::Vec;
use makepad_os_core::{abi::crc32_ieee, drv::Clock, safe_hw::UsbDeviceCap};

const MAGIC: &[u8; 8] = b"MPRTPHY1";
const CHIP: u16 = 0x8822;
const HEADER_LEN: usize = 32;
const SECTION_LEN: usize = 16;
const RECORD_LEN: usize = 12;
const RF_DATA: u32 = 0x000f_ffff;
const MAX_DELAY_US: u32 = 100_000;

const RF_CHANNEL: u8 = 0x18;
/// The per-channel synthesizer constant, path A only.
const RF_SYNTH: u8 = 0xbe;
const RF_SYNTH_FIELD: u32 = 7 << 15;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PhyError {
    /// No file, or an EFUSE without a front-end type to match it with.
    Missing,
    UnknownFrontEnd,
    /// The container's header, lengths or records are not valid.
    Malformed,
    Checksum,
    /// A record names a register or RF address outside the profile's ranges.
    ForbiddenAddress,
    /// No RF section for the fitted cut and front-end type.
    NoMatch,
    /// No synthesizer constant for this channel, no TX power for it, or no setting of this
    /// board's front-end switch.
    NoChannelData,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    Mac = 1,
    Baseband,
    Agc,
    Rf,
    Channel,
    TxPower,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Record {
    Register { width: u8, address: u16, mask: u32, value: u32 },
    Rf { address: u8, mask: u32, value: u32 },
    DelayUs(u32),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Section {
    kind: Kind,
    path: Option<Path>,
    bands: u8,
    widths: u8,
    channels: (u8, u8),
    records: Vec<Record>,
}

/// A validated profile, reduced to the sections of one cut and front-end type.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PhyProfile {
    sections: Vec<Section>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Path {
    A = 0,
    B = 1,
}

fn take<'a>(bytes: &mut &'a [u8], len: usize) -> Result<&'a [u8], PhyError> {
    let (head, tail) = bytes.split_at_checked(len).ok_or(PhyError::Malformed)?;
    *bytes = tail;
    Ok(head)
}
fn u16_at(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}
fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

/// MAC timing, baseband and AGC only: a profile cannot reach power, EFUSE, MCU, USB or the
/// engine enables.
fn allowed(address: u16, width: u8) -> bool {
    let last = u32::from(address) + u32::from(width) - 1;
    [(0x0400, 0x07ff), (0x0800, 0x0fff), (0x1400, 0x1fff)]
        .iter()
        .any(|&(from, to)| u32::from(address) >= from && last <= to)
}

fn record(b: &[u8], path: Option<Path>) -> Result<Record, PhyError> {
    let (width, address, mask, value) = (b[1], u16_at(b, 2), u32_at(b, 4), u32_at(b, 8));
    match b[0] {
        1 => {
            if !matches!(width, 1 | 2 | 4) || address % u16::from(width) != 0 {
                return Err(PhyError::Malformed);
            }
            if !allowed(address, width) {
                return Err(PhyError::ForbiddenAddress);
            }
            let all = u32::MAX >> (32 - 8 * u32::from(width));
            if mask & !all != 0 || value & !mask != 0 {
                return Err(PhyError::Malformed);
            }
            Ok(Record::Register { width, address, mask, value })
        }
        2 => {
            let address = u8::try_from(address).map_err(|_| PhyError::ForbiddenAddress)?;
            if width != 0 || path.is_none() || (mask | value) & !RF_DATA != 0 || value & !mask != 0 {
                return Err(PhyError::Malformed);
            }
            Ok(Record::Rf { address, mask, value })
        }
        3 if width == 0 && address == 0 && value <= MAX_DELAY_US => Ok(Record::DelayUs(value)),
        _ => Err(PhyError::Malformed),
    }
}

impl PhyProfile {
    /// Checks the whole file, also the sections for other boards, and keeps this board's.
    pub fn parse(file: &[u8], cut: u8, rfe_type: u8) -> Result<Self, PhyError> {
        let mut rest = file;
        let header = take(&mut rest, HEADER_LEN)?;
        if &header[..8] != MAGIC
            || u16_at(header, 8) != CHIP
            || usize::from(u16_at(header, 10)) != HEADER_LEN
            || u32_at(header, 16) as usize != file.len()
            || header[24..32] != [0; 8]
        {
            return Err(PhyError::Malformed);
        }
        let mut zeroed = file.to_vec();
        zeroed[20..24].fill(0);
        if crc32_ieee(&zeroed) != u32_at(header, 20) {
            return Err(PhyError::Checksum);
        }
        let mut sections = Vec::new();
        for _ in 0..u32_at(header, 12) {
            let s = take(&mut rest, SECTION_LEN)?;
            let kind = match s[0] {
                1 => Kind::Mac,
                2 => Kind::Baseband,
                3 => Kind::Agc,
                4 => Kind::Rf,
                5 => Kind::Channel,
                6 => Kind::TxPower,
                _ => return Err(PhyError::Malformed),
            };
            let path = match s[1] {
                0 => Some(Path::A),
                1 => Some(Path::B),
                0xff if kind != Kind::Rf => None,
                _ => return Err(PhyError::Malformed),
            };
            let size = (u32_at(s, 12) as usize).checked_mul(RECORD_LEN).ok_or(PhyError::Malformed)?;
            let records = take(&mut rest, size)?
                .chunks_exact(RECORD_LEN)
                .map(|b| record(b, path))
                .collect::<Result<Vec<_>, _>>()?;
            let fits = 1u16.checked_shl(cut.into()).is_some_and(|bit| u16_at(s, 2) & bit != 0)
                && 1u32.checked_shl(rfe_type.into()).is_some_and(|bit| u32_at(s, 4) & bit != 0);
            if fits {
                sections.push(Section { kind, path, bands: s[8], widths: s[9], channels: (s[10], s[11]), records });
            }
        }
        if !rest.is_empty() {
            return Err(PhyError::Malformed);
        }
        if !sections.iter().any(|s| s.kind == Kind::Rf && !s.records.is_empty()) {
            return Err(PhyError::NoMatch);
        }
        Ok(Self { sections })
    }

    fn for_channel(&self, kind: Kind, c: Channel) -> impl Iterator<Item = &Section> {
        self.sections.iter().filter(move |s| {
            s.kind == kind
                && s.bands & if c.five_ghz() { 2 } else { 1 } != 0
                && s.widths & 1 << c.width as u8 != 0
                && (s.channels.0..=s.channels.1).contains(&c.center)
        })
    }

    /// Whether the profile itself sets the front-end switch of both paths.
    fn switches_front_end(&self, c: Channel) -> bool {
        [0x0cb0, 0x0eb0].iter().all(|reg| {
            self.for_channel(Kind::Channel, c)
                .flat_map(|s| &s.records)
                .any(|r| matches!(r, Record::Register { address, .. } if address & !3 == *reg))
        })
    }

    /// The 5 GHz synthesizer needs its constant from the profile.
    fn covers(&self, c: Channel) -> bool {
        !c.five_ghz()
            || self.for_channel(Kind::Channel, c).filter(|s| s.path == Some(Path::A)).any(|s| {
                s.records.iter().any(|r| {
                    matches!(r, Record::Rf { address: RF_SYNTH, mask, .. } if mask & RF_SYNTH_FIELD == RF_SYNTH_FIELD)
                })
            })
    }
}

/// The values of one path's front-end switch on one band. Path B's registers are `0x200` higher.
struct FrontEndSwitch {
    /// `0x0cb0[23:0]`.
    pins: u32,
    /// `0x0cb4[15:8]`.
    pins_high: u8,
    /// The bits of `0x0cb8` to clear.
    invert: u32,
    /// `0x0ca0[15:0]`.
    table: u16,
}

impl FrontEndSwitch {
    /// `None` for a board type whose switch is not documented.
    fn of(rfe_type: Option<u8>, five_ghz: bool) -> Option<Self> {
        let pins_high = if five_ghz { 0x75 } else { 0x57 };
        match (rfe_type?, five_ghz) {
            (3 | 5, false) => Some(Self { pins: 0x74_5774, pins_high, invert: 0, table: 0xa501 }),
            (3 | 5, true) => Some(Self { pins: 0x47_7547, pins_high, invert: 0, table: 0xa5a5 }),
            (2, false) => Some(Self { pins: 0x70_5770, pins_high, invert: 1 << 4, table: 0xa501 }),
            (2, true) => Some(Self { pins: 0x17_7517, pins_high, invert: 1 << 5, table: 0xa501 }),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Width {
    Mhz20 = 0,
    Mhz40 = 1,
    Mhz80 = 2,
}

/// A center channel and the 20 MHz primary channel inside it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Channel {
    center: u8,
    primary: u8,
    width: Width,
}

impl Channel {
    pub fn new(center: u8, primary: u8, width: Width) -> Option<Self> {
        let twenty = matches!(primary, 1..=14)
            || (matches!(primary, 36..=64 | 100..=144) && primary % 4 == 0)
            || (matches!(primary, 149..=165) && primary % 4 == 1);
        let offset = center.abs_diff(primary);
        let valid = twenty
            && match width {
                Width::Mhz20 => offset == 0,
                Width::Mhz40 if primary <= 14 => offset == 2 && (3..=11).contains(&center),
                Width::Mhz40 => {
                    offset == 2 && matches!(center, 38 | 46 | 54 | 62 | 102 | 110 | 118 | 126 | 134 | 142 | 151 | 159)
                }
                Width::Mhz80 => matches!(offset, 2 | 6) && matches!(center, 42 | 58 | 106 | 122 | 138 | 155),
            };
        valid.then_some(Self { center, primary, width })
    }

    pub fn twenty(channel: u8) -> Option<Self> {
        Self::new(channel, channel, Width::Mhz20)
    }

    pub fn primary(self) -> u8 {
        self.primary
    }
    pub fn five_ghz(self) -> bool {
        self.center > 14
    }

    /// Radar channels and the region-limited top of 2.4 GHz: a station may answer an access
    /// point it heard there, and must not probe.
    pub fn passive(self) -> bool {
        matches!(self.primary, 12..=14 | 52..=144)
    }

    /// The primary subchannel index of the MAC, the baseband and the TX descriptor.
    fn primary_index(self) -> u8 {
        match i16::from(self.primary) - i16::from(self.center) {
            2 => 1,
            -2 => 2,
            6 => 3,
            -6 => 4,
            _ => 0,
        }
    }

    fn subchannel(self) -> u8 {
        let forty = match self.width {
            Width::Mhz80 if self.primary > self.center => 9,
            Width::Mhz80 => 10,
            _ => 0,
        };
        forty << 4 | self.primary_index()
    }

    fn rf_fields(self) -> (u32, u32) {
        let band = if self.five_ghz() { 1 << 16 | 1 << 8 } else { 0 };
        let width = match self.width {
            Width::Mhz20 => 3,
            Width::Mhz40 => 2,
            Width::Mhz80 => 1,
        };
        let range = match self.center {
            0..80 => 0,
            80..=144 => 1,
            _ => 2,
        };
        (7 << 16 | 0x0fff, band | width << 10 | range << 17 | u32::from(self.center))
    }
}

/// The base-index groups: 2.4 GHz CCK, 2.4 GHz OFDM, 5 GHz.
fn power_group(center: u8) -> usize {
    const TOPS_2G: [u8; 4] = [2, 5, 8, 11];
    const TOPS_5G: [u8; 13] = [42, 50, 58, 64, 106, 114, 122, 130, 138, 144, 155, 161, 171];
    let tops = if center > 14 { &TOPS_5G[..] } else { &TOPS_2G[..] };
    tops.iter().take_while(|&&top| center > top).count()
}

/// The indices of the two rate families this driver sends, from one path's calibration record,
/// and the lowest index of the path for the rates it never sends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PowerIndices {
    pub cck: u8,
    pub ofdm: u8,
    pub ht20: u8,
    pub others: u8,
}

pub(crate) fn power_indices(record: &PowerRecord, c: Channel) -> Option<PowerIndices> {
    let signed = |nibble: u8| i16::from((nibble << 4) as i8 >> 4);
    let index = |base: u8, difference: i16| (i16::from(base) + difference).clamp(0, 0x3f) as u8;
    let group = power_group(c.center);
    let (base, one_stream) = if c.five_ghz() { (record[18 + group], record[32]) } else { (record[6 + group], record[11]) };
    let cck = match (c.five_ghz(), c.center) {
        (true, _) => base,
        (false, 14) => record[5],
        _ => record[group],
    };
    if base > 0x3f || cck > 0x3f {
        return None;
    }
    let ofdm = index(base, signed(one_stream & 15));
    let ht20 = index(base, signed(one_stream >> 4));
    Some(PowerIndices { cck, ofdm, ht20, others: cck.min(ofdm).min(ht20).min(base) })
}

impl PowerIndices {
    fn at(self, rate: u16) -> u8 {
        match rate {
            0x00..=0x03 => self.cck,
            0x04..=0x0b => self.ofdm,
            0x0c..=0x13 => self.ht20,
            _ => self.others,
        }
    }
}

impl<D: UsbDeviceCap, C: Clock> Bus<D, C> {
    fn rf_read(&mut self, path: Path, address: u8) -> Result<u32, Error> {
        let window = [0x2800, 0x2c00][path as usize];
        Ok(self.read32(window + 4 * u16::from(address))? & RF_DATA)
    }

    /// The serial command has no byte enables: a partial change is a read, a merge and a write.
    fn rf_modify(&mut self, path: Path, address: u8, mask: u32, value: u32) -> Result<(), Error> {
        let old = if mask == RF_DATA { 0 } else { self.rf_read(path, address)? };
        let command = [0x0c90, 0x0e90][path as usize];
        self.write32(command, u32::from(address) << 20 | old & !mask & RF_DATA | value & mask)?;
        self.delay_us(13);
        Ok(())
    }

    fn apply(&mut self, section: &Section) -> Result<(), Error> {
        for &record in &section.records {
            match record {
                Record::Register { width: 1, address, mask: 0xff, value } => self.write8(address, value as u8)?,
                Record::Register { width: 1, address, mask, value } => self.modify8(address, mask as u8, value as u8)?,
                Record::Register { width: 2, address, mask: 0xffff, value } => self.write16(address, value as u16)?,
                Record::Register { width: 2, address, mask, value } => self.modify16(address, mask as u16, value as u16)?,
                Record::Register { address, mask: u32::MAX, value, .. } => self.write32(address, value)?,
                Record::Register { address, mask, value, .. } => self.modify32(address, mask, value)?,
                Record::Rf { address, mask, value } => {
                    self.rf_modify(section.path.unwrap_or(Path::A), address, mask, value)?
                }
                Record::DelayUs(us) => self.delay_us(us),
            }
        }
        Ok(())
    }

    fn apply_all(&mut self, profile: &PhyProfile, kind: Kind) -> Result<(), Error> {
        profile.sections.iter().filter(|s| s.kind == kind).try_for_each(|s| self.apply(s))
    }

    /// Baseband and RF out of reset, with the start sections of `profile` if there is one.
    /// Without one the front end stays parked.
    pub fn start_phy(&mut self, crystal_cap: u8, profile: Option<&PhyProfile>) -> Result<(), Error> {
        self.set8(r::SYS_FUNC_EN, 3)?;
        self.set8(r::RF_CTRL, 7)?;
        self.set32(r::WLRF1, 7 << 24)?;
        self.clear32(r::PHY_ENABLE, 3 << 28)?;
        if let Some(profile) = profile {
            for kind in [Kind::Mac, Kind::Baseband, Kind::Agc, Kind::Rf] {
                self.apply_all(profile, kind)?;
            }
        }
        self.set32(r::PHY_ENABLE, 3 << 28)?;
        let crystal = u32::from(crystal_cap & 0x3f);
        self.modify32(r::AFE_CTRL, 0x3f << 25, crystal << 25)?;
        self.modify32(r::AFE_CTRL_HI, 0x3f << 1, crystal << 1)?;
        if profile.is_some() {
            self.start_paths()?;
            self.start_rf_mode_table()?;
            self.start_front_end()?;
        }
        Ok(())
    }

    /// Both paths receive and transmit. One stream at a basic rate leaves on path A.
    fn start_paths(&mut self) -> Result<(), Error> {
        for path in [0, 0x200] {
            self.modify32(0x0c08 + path, 0xffff, 0x3231)?;
        }
        self.modify32(0x093c, 0xfff << 20 | 3 << 18, 1 << 20 | 3 << 18)?;
        self.modify32(r::TX_PATH, 7 << 28, 1 << 30 | 1 << 28)?;
        self.modify32(0x0940, 0xfff << 4, 0x43 << 4)?;
        self.write8(r::TX_PATH, 0x33)?;
        self.modify32(0x0a04, 0xff << 24, 0x80 << 24)?;
        self.clear32(0x0a2c, 1 << 22 | 1 << 18)?;
        self.write8(r::PHY_ENABLE, 0x33)?;
        self.set32(0x1904, 1 << 16)?;
        self.set32(0x0800, 1 << 28)?;
        self.set32(0x0850, 1 << 23)?;
        self.write32(0x1c94, 0xafff_afff)
    }

    fn start_rf_mode_table(&mut self) -> Result<(), Error> {
        const OPEN: (u8, u32) = (0xef, 0x80000);
        const ENTRY: (u8, u32) = (0x33, 0x00001);
        const CLOSE: (u8, u32) = (0xef, 0);
        let mut ready = false;
        for _ in 0..100 {
            for (address, value) in [OPEN, ENTRY] {
                self.rf_modify(Path::A, address, RF_DATA, value)?;
            }
            self.delay_us(2);
            ready = self.rf_read(Path::A, ENTRY.0)? == ENTRY.1;
            if ready {
                break;
            }
        }
        if !ready {
            return Err(Error::Radio("RF mode table"));
        }
        for (address, value) in [OPEN, ENTRY, (0x3e, 0x00034), (0x3f, 0x4080c), CLOSE, CLOSE] {
            self.rf_modify(Path::A, address, RF_DATA, value)?;
        }
        Ok(())
    }

    /// The front end's pins to the baseband, and the antenna switch to WLAN.
    fn start_front_end(&mut self) -> Result<(), Error> {
        self.set32(r::PAD_CTRL1, 3 << 28)?;
        self.modify32(r::LED_CFG, 0xf << 23, 1 << 24)?;
        self.set8(r::GPIO_MUXCFG, 1 << 2)?;
        self.modify32(0x1990, 0x0f3f, 0x0c30)?;
        self.modify32(0x0974, 0x0cff, 0x0cff)?;
        self.clear8(0x0cbe, 1 << 3)
    }

    /// Band, width, synthesizer and power of `c`. The caller stopped both directions, and
    /// starts them again only after success.
    pub fn write_channel(&mut self, c: Channel, profile: &PhyProfile, efuse: &Efuse) -> Result<(), Error> {
        let from_profile = profile.for_channel(Kind::TxPower, c).any(|s| !s.records.is_empty());
        let power = [0, 1].map(|path| power_indices(efuse.power_record(path), c));
        let switch = FrontEndSwitch::of(efuse.rfe_type(), c.five_ghz());
        let switched = switch.is_some() || profile.switches_front_end(c);
        if !profile.covers(c) || !switched || (!from_profile && power.contains(&None)) {
            return Err(PhyError::NoChannelData.into());
        }
        self.band(c)?;
        self.width(c)?;
        if c.width == Width::Mhz80 && matches!(efuse.rfe_type(), Some(2 | 3)) {
            self.modify32(0x0840, 0xf << 12, 6 << 12)?;
            self.set32(0x08c8, 1 << 10)?;
        }
        if let Some(switch) = switch {
            self.front_end(&switch)?;
        }
        if !c.five_ghz() {
            self.rf_modify(Path::A, RF_SYNTH, RF_SYNTH_FIELD, 0)?;
        }
        for section in profile.for_channel(Kind::Channel, c) {
            self.apply(section)?;
        }
        if c.width == Width::Mhz20 && matches!(c.center, 100..=144) {
            self.modify32(0x0838, 0xf << 4, 4 << 4)?;
        }
        self.rf_modify(Path::A, 0xdf, 1 << 18, u32::from(c.center == 144) << 18)?;
        let (mask, value) = c.rf_fields();
        for path in [Path::A, Path::B] {
            self.rf_modify(path, RF_CHANNEL, mask, value)?;
        }
        for level in [0, 1 << 19] {
            self.rf_modify(Path::A, 0xb8, 1 << 19, level)?;
        }
        for path in [Path::A, Path::B] {
            if self.rf_read(path, RF_CHANNEL)? as u8 != c.center {
                return Err(Error::Radio("RF channel readback"));
            }
        }
        for (path, indices) in power.into_iter().enumerate() {
            if let Some(indices) = indices {
                self.write_power(path as u16, indices)?;
            }
        }
        for section in profile.for_channel(Kind::TxPower, c) {
            self.apply(section)?;
        }
        self.restart_gain()
    }

    fn band(&mut self, c: Channel) -> Result<(), Error> {
        let five = c.five_ghz();
        self.modify32(r::PHY_ENABLE, 1 << 28, u32::from(!five) << 28)?;
        self.modify8(r::CCK_CHECK, 1 << 7, u8::from(five) << 7)?;
        self.modify32(0x0a80, 1 << 18, u32::from(five) << 18)?;
        let (field_0958, field_0860) = match c.center {
            0..=14 => (0, 0x96a),
            15..=48 => (1, 0x494),
            49..=64 => (1, 0x453),
            65..=116 => (2, 0x452),
            117..=144 => (2, 0x412),
            _ => (3, 0x412),
        };
        let (field_0814, field_0cbc) = if five { (34, 1) } else { (15, 2) };
        self.modify32(0x0814, 0x3f << 10, field_0814 << 10)?;
        self.modify32(0x0958, 0x1f, field_0958)?;
        self.modify32(0x0860, 0xfff << 17, field_0860 << 17)?;
        if !five {
            let (cck, cck2) = if c.center == 14 { (0x0000_6577, 0) } else { (0x384f_6577, 0x1525) };
            self.write32(0x0a24, cck)?;
            self.write16(0x0a28, cck2)?;
        }
        self.modify32(0x0cbc, 3 << 8, field_0cbc << 8)
    }

    fn front_end(&mut self, switch: &FrontEndSwitch) -> Result<(), Error> {
        for path in [0, 0x200] {
            self.modify32(0x0cb0 + path, 0x00ff_ffff, switch.pins)?;
            self.modify32(0x0cb4 + path, 0xff << 8, u32::from(switch.pins_high) << 8)?;
            if switch.invert != 0 {
                self.clear32(0x0cb8 + path, switch.invert)?;
            }
            // Bits 9:8 belong to the band.
            self.clear32(0x0cbc + path, 0x0c3f)?;
            self.modify32(0x0ca0 + path, 0xffff, switch.table.into())?;
        }
        Ok(())
    }

    fn width(&mut self, c: Channel) -> Result<(), Error> {
        let index = u32::from(c.primary_index());
        let (cleared, filter, filter2, narrow) = match c.width {
            Width::Mhz20 => (0x0030_03ff, 2, 2, 1),
            Width::Mhz40 => (0x00c0_0cff, 1, 0, 0),
            Width::Mhz80 => (0x0310_30ff, 2, 1, 0),
        };
        self.modify16(r::WMAC_MODE, 3 << 7, (c.width as u16) << 7)?;
        self.write8(r::DATA_SC, c.subchannel())?;
        self.modify32(0x08ac, cleared, index << 2 | c.width as u32)?;
        self.set32(0x08c4, 1 << 30)?;
        if c.width == Width::Mhz40 {
            self.modify8(0x0a00, 1 << 4, u8::from(c.primary > c.center) << 4)?;
        }
        self.modify32(0x0948, 3 << 28, filter << 28)?;
        self.modify32(0x094c, 3 << 28, filter2 << 28)?;
        self.modify32(0x0c20, 1 << 31, narrow << 31)?;
        self.modify32(0x0e20, 1 << 31, narrow << 31)?;
        // The MAC counts microseconds at 80 MHz.
        self.clear32(r::AFE_CTRL, 3 << 20)?;
        self.write8(0x055c, 80)?;
        self.write8(0x0638, 80)
    }

    fn write_power(&mut self, path: u16, indices: PowerIndices) -> Result<(), Error> {
        for group in (0x00..0x1c).chain(0x2c..0x40).step_by(4) {
            let four = [0, 1, 2, 3].map(|i| indices.at(group + i));
            self.write32(0x1d00 + path * 0x80 + group, u32::from_le_bytes(four))?;
        }
        Ok(())
    }

    fn restart_gain(&mut self) -> Result<(), Error> {
        const LOWEST: u8 = 0x1c;
        let gains = [self.read8(0x0c50)? & 0x7f, self.read8(0x0e50)? & 0x7f];
        for down in [2, 0] {
            for (reg, gain) in [0x0c50, 0x0e50].into_iter().zip(gains) {
                self.modify8(reg, 0x7f, gain.saturating_sub(down).max(LOWEST))?;
            }
        }
        // The receive paths off and on again.
        self.write8(r::PHY_ENABLE, 0)?;
        self.write8(r::PHY_ENABLE, 0x33)
    }

    /// Waits for the firmware's calibration, requested by the caller.
    pub fn finish_calibration(&mut self) -> Result<(), Error> {
        self.poll("IQ calibration", 20_000, 6_000_000, |bus| Ok(bus.rf_read(Path::A, 0x08)? == 0xabcde))?;
        self.rf_modify(Path::A, 0x08, RF_DATA, 0)?;
        if self.read8(r::IQK_STATUS)? != 0 {
            return Err(Error::Radio("IQ calibration"));
        }
        Ok(())
    }
}
