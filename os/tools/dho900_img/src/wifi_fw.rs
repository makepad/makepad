#![forbid(unsafe_code)]
//! The two files the RTL8822BU Wi-Fi driver takes from outside: the MCU image and the
//! `MPRTPHY1` radio profile (`usb.rtl8822bu`, "Boundary for PHY tables").
//!
//! Neither is part of MakepadOS, and nothing here holds a value of either. The user's own machine
//! downloads them, or reads local copies: the MCU image is checked and passed on as it is, and the
//! radio tables, C source files with plain number arrays, are compiled into a profile.
//!
//! A table is a list of (address, value) pairs. A pair with bit 31 of its address set opens an
//! arm of a condition, which bits 29:28 name: 0 if, 1 else-if, 2 else, 3 end. If and else-if
//! carry the RFE type in bits 7:0 and the cut in bits 27:24 (0: any cut), and are followed by a
//! pair with only bit 30 set. The first arm that fits the board counts.
//!
//! The 5 GHz synthesizer constants are three more arrays, in the source of the chip's channel
//! change: one number for every second channel number, 0xff where no channel has its center. The
//! source names each array's first channel where it reads the array.
use crate::{flags::Flags, le32, lz4_pack::sha256_hex, Result};
use makepad_os_core::abi::crc32_ieee;
use std::{
    fmt,
    io::{Read, Write},
    path::Path,
    process::{Command, Stdio},
};

pub const FW_NAME: &str = "rtw8822b_fw.bin";
pub const PHY_NAME: &str = "rtw8822b_phy.bin";
/// Where the driver looks for them.
pub const FW_KEY: &str = "/firmware/rtw88/rtw8822b_fw.bin";
pub const PHY_KEY: &str = "/firmware/rtw88/rtw8822b_phy.bin";

pub const FW_URL: &str = "https://git.kernel.org/pub/scm/linux/kernel/git/firmware/linux-firmware.git/plain/rtw88/rtw8822b_fw.bin";
pub const TABLE_URL: &str =
    "https://git.kernel.org/pub/scm/linux/kernel/git/torvalds/linux.git/plain/drivers/net/wireless/realtek/rtw88/rtw8822b_table.c";
pub const CHIP_URL: &str =
    "https://git.kernel.org/pub/scm/linux/kernel/git/torvalds/linux.git/plain/drivers/net/wireless/realtek/rtw88/rtw8822b.c";
/// More than ten times any of the files.
const MAX_BYTES: u64 = 8 << 20;

fn le16(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}

// ---- The MCU image ----------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FwInfo {
    pub version: u16,
    pub subversion: u8,
    /// Address and length, checksum included.
    pub sections: Vec<(u32, usize)>,
}

impl fmt::Display for FwInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "version {}.{}, {} sections", self.version, self.subversion, self.sections.len())?;
        self.sections.iter().try_for_each(|(address, len)| write!(f, ", {len} B at {address:#x}"))
    }
}

/// The driver's checks: a 64-byte header, and exactly the sections it names.
pub fn validate_rtw8822b_fw(file: &[u8]) -> Result<FwInfo> {
    const HEADER: usize = 64;
    const CHECKSUM: usize = 8;
    let bad = |why: &str| format!("{FW_NAME}: not an RTL8822B firmware image: {why}");
    let (header, mut rest) = file.split_at_checked(HEADER).ok_or_else(|| bad("shorter than its header"))?;
    let extended = header[0x18] & 1 << 4 != 0;
    let mut sections = Vec::new();
    for (name, size, address, present) in [("DMEM", 0x24, 0x20, true), ("IMEM", 0x30, 0x3c, true), ("EMEM", 0x34, 0x38, extended)] {
        if !present {
            continue;
        }
        let (size, address) = (le32(header, size) as usize, le32(header, address) & !(1 << 31));
        let stored = size.checked_add(CHECKSUM).filter(|_| size != 0).ok_or_else(|| bad(&format!("no {name} length")))?;
        let (_, tail) = rest.split_at_checked(stored).ok_or_else(|| bad(&format!("the file ends inside {name}")))?;
        u32::try_from(stored).ok().and_then(|n| address.checked_add(n)).ok_or_else(|| bad(&format!("{name} has no valid address")))?;
        sections.push((address, stored));
        rest = tail;
    }
    if !rest.is_empty() {
        return Err(bad(&format!("{} bytes follow the last section", rest.len())));
    }
    Ok(FwInfo { version: le16(header, 4), subversion: header[6], sections })
}

// ---- The container ----------------------------------------------------------------------------

const MAGIC: &[u8; 8] = b"MPRTPHY1";
const CHIP: u16 = 0x8822;
const HEADER_LEN: usize = 32;
const SECTION_LEN: usize = 16;
const RECORD_LEN: usize = 12;
const RF_DATA: u32 = 0x000f_ffff;
const MAX_DELAY_US: u32 = 100_000;
/// The synthesizer constant that every 5 GHz tune needs, on path A.
const RF_SYNTH: u16 = 0xbe;
const RF_SYNTH_FIELD: u32 = 7 << 15;
/// The 5 GHz center channels the driver tunes to, for 20, 40 and 80 MHz.
const CENTERS_5G: [&[u8]; 3] = [
    &[36, 40, 44, 48, 52, 56, 60, 64, 100, 104, 108, 112, 116, 120, 124, 128, 132, 136, 140, 144, 149, 153, 157, 161, 165],
    &[38, 46, 54, 62, 102, 110, 118, 126, 134, 142, 151, 159],
    &[42, 58, 106, 122, 138, 155],
];

/// Each 5 GHz center channel with the bit of its width.
fn centers_5g() -> impl Iterator<Item = (u8, u8)> {
    CENTERS_5G.into_iter().zip([1, 2, 4]).flat_map(|(centers, width)| centers.iter().map(move |&center| (center, width)))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Mac = 1,
    Baseband,
    Agc,
    Rf,
    Channel,
    TxPower,
}

impl Kind {
    const ALL: [Self; 6] = [Self::Mac, Self::Baseband, Self::Agc, Self::Rf, Self::Channel, Self::TxPower];
}

/// The registers a profile may write: MAC timing, baseband and AGC.
fn allowed(address: u32, width: u32) -> bool {
    width > 0
        && address.checked_add(width - 1).is_some_and(|last| {
            [(0x0400, 0x07ff), (0x0800, 0x0fff), (0x1400, 0x1fff)].iter().any(|&(from, to)| address >= from && last <= to)
        })
}

fn record(op: u8, width: u8, address: u16, mask: u32, value: u32) -> [u8; RECORD_LEN] {
    let mut out = [0; RECORD_LEN];
    (out[0], out[1]) = (op, width);
    out[2..4].copy_from_slice(&address.to_le_bytes());
    out[4..8].copy_from_slice(&mask.to_le_bytes());
    out[8..].copy_from_slice(&value.to_le_bytes());
    out
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PhyInfo {
    /// Sections and records of each kind, in the order of `Kind`.
    pub kinds: [(usize, usize); 6],
    /// For each cut, the RFE types with RF values for both paths.
    pub boards: [u32; 16],
    /// 5 GHz center channels with a synthesizer constant for all of these boards.
    pub five_ghz: usize,
}

impl fmt::Display for PhyInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let total = self.kinds.iter().fold((0, 0), |sum, n| (sum.0 + n.0, sum.1 + n.1));
        write!(f, "{} sections, {} records (", total.0, total.1)?;
        for (i, (kind, n)) in ["MAC", "baseband", "AGC", "RF", "channel", "TX power"].iter().zip(self.kinds).enumerate() {
            write!(f, "{}{kind} {}/{}", if i == 0 { "" } else { ", " }, n.0, n.1)?;
        }
        let types = self.boards.iter().fold(u32::MAX, |all, types| all & types);
        write!(f, "); all cuts: {} RFE types; 2.4 GHz", types.count_ones())?;
        match (self.five_ghz, centers_5g().count()) {
            (0, _) => f.write_str(" only: it has no 5 GHz synthesizer constants"),
            (n, all) if n == all => write!(f, " and 5 GHz ({n} center channels)"),
            (n, all) => write!(f, " and {n} of {all} 5 GHz center channels"),
        }
    }
}

/// The driver's checks of a whole profile, for every board in it.
pub fn validate_rtw8822b_phy(file: &[u8]) -> Result<PhyInfo> {
    fn take<'a>(rest: &mut &'a [u8], len: usize) -> Result<&'a [u8]> {
        let (head, tail) = rest.split_at_checked(len).ok_or(format!("{PHY_NAME}: the file ends early"))?;
        *rest = tail;
        Ok(head)
    }
    let bad = |why: &str| format!("{PHY_NAME}: not a valid MPRTPHY1 profile: {why}");
    let mut rest = file;
    let header = take(&mut rest, HEADER_LEN)?;
    if &header[..8] != MAGIC || le16(header, 8) != CHIP || usize::from(le16(header, 10)) != HEADER_LEN || header[24..] != [0; 8] {
        return Err(bad("header"));
    }
    if le32(header, 16) as usize != file.len() {
        return Err(bad("length"));
    }
    let mut zeroed = file.to_vec();
    zeroed[20..24].fill(0);
    if crc32_ieee(&zeroed) != le32(header, 20) {
        return Err(bad("CRC-32"));
    }
    let mut info = PhyInfo { kinds: Default::default(), boards: [0; 16], five_ghz: 0 };
    let mut paths = [[0u32; 16]; 2];
    let mut synth = Vec::new();
    for _ in 0..le32(header, 12) {
        let s = take(&mut rest, SECTION_LEN)?;
        let kind = Kind::ALL.into_iter().find(|k| *k as u8 == s[0]).ok_or_else(|| bad("section kind"))?;
        let path = match s[1] {
            path @ (0 | 1) => Some(usize::from(path)),
            0xff if kind != Kind::Rf => None,
            _ => return Err(bad("RF path")),
        };
        let count = le32(s, 12) as usize;
        let records = take(&mut rest, count.checked_mul(RECORD_LEN).ok_or_else(|| bad("record count"))?)?;
        for r in records.chunks_exact(RECORD_LEN) {
            let (width, address, mask, value) = (r[1], le16(r, 2), le32(r, 4), le32(r, 8));
            let limit = match r[0] {
                1 if matches!(width, 1 | 2 | 4) && address % u16::from(width) == 0 && allowed(address.into(), width.into()) => u32::MAX >> (32 - 8 * u32::from(width)),
                2 if width == 0 && address <= 0xff && path.is_some() => RF_DATA,
                3 if width == 0 && address == 0 && value <= MAX_DELAY_US => continue,
                _ => return Err(bad(&format!("record {:#x} at {address:#06x}", r[0]))),
            };
            if mask & !limit != 0 || value & !mask != 0 {
                return Err(bad(&format!("value at {address:#06x}")));
            }
            if kind == Kind::Channel && path == Some(0) && s[8] & 2 != 0 && r[0] == 2 && address == RF_SYNTH && mask & RF_SYNTH_FIELD == RF_SYNTH_FIELD {
                synth.push(s);
            }
        }
        let n = &mut info.kinds[kind as usize - 1];
        *n = (n.0 + 1, n.1 + count);
        if let (Kind::Rf, Some(path), true) = (kind, path, count != 0) {
            for cut in (0..16).filter(|cut| le16(s, 2) & 1 << cut != 0) {
                paths[path][cut] |= le32(s, 4);
            }
        }
    }
    if !rest.is_empty() {
        return Err(bad("bytes follow the last section"));
    }
    info.boards = std::array::from_fn(|cut| paths[0][cut] & paths[1][cut]);
    if info.boards == [0; 16] {
        return Err(bad("no board has RF values for both paths"));
    }
    let tunes = |center, width| {
        let of_center = || synth.iter().filter(move |s| s[9] & width != 0 && (s[10]..=s[11]).contains(&center));
        info.boards.iter().enumerate().all(|(cut, types)| {
            types & !of_center().filter(|s| le16(s, 2) & 1 << cut != 0).fold(0, |all, s| all | le32(s, 4)) == 0
        })
    };
    info.five_ghz = centers_5g().filter(|&(center, width)| tunes(center, width)).count();
    Ok(info)
}

// ---- The compiler -----------------------------------------------------------------------------

/// The boards an arm is for: for each cut, a mask of RFE types.
type Boards = [u32; 16];
const EVERY_BOARD: Boards = [u32::MAX; 16];
/// Band mask, width mask, first and last center channel of start values.
const EVERY_CHANNEL: [u8; 4] = [3, 7, 1, 0xff];

/// The numbers of the array `name` in C source `text` (without comments).
fn array(text: &str, name: &str) -> Result<Vec<u32>> {
    let word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let mut found = None;
    for (at, _) in text.match_indices(name) {
        if text[..at].ends_with(word) {
            continue;
        }
        let mut rest = text[at + name.len()..].trim_start();
        // Its length may stand in the brackets.
        let mut len = "";
        let opened = ["[", "]", "=", "{"].iter().all(|c| {
            if *c == "]" {
                let digits = rest.len() - rest.trim_start_matches(|c: char| c.is_ascii_digit()).len();
                (len, rest) = rest.split_at(digits);
                rest = rest.trim_start();
            }
            rest.strip_prefix(c).map(|tail| rest = tail.trim_start()).is_some()
        });
        if opened && found.replace((len, rest)).is_some() {
            return Err(format!("the array {name} is there twice"));
        }
    }
    let (len, body) = found.ok_or_else(|| format!("no array {name}: not the RTL8822B source"))?;
    let (body, _) = body.split_once('}').ok_or_else(|| format!("the array {name} does not end"))?;
    let mut items: Vec<&str> = body.split(',').map(str::trim).collect();
    // A comma may follow the last number.
    if items.last() == Some(&"") {
        items.pop();
    }
    if !len.is_empty() && len.parse() != Ok(items.len()) {
        return Err(format!("the array {name} has {} numbers, not {len}", items.len()));
    }
    items
        .into_iter()
        .map(|item| {
            let digits = item.trim_end_matches(['u', 'U', 'l', 'L']);
            match digits.strip_prefix("0x").or(digits.strip_prefix("0X")) {
                // `from_str_radix` takes a sign; reject leading-zero octal literals.
                Some(hex) if !hex.starts_with('+') => u32::from_str_radix(hex, 16).ok(),
                None if !digits.starts_with('+') && (digits.len() == 1 || !digits.starts_with('0')) => digits.parse().ok(),
                _ => None,
            }
            .ok_or_else(|| format!("{name}: {:?} is not a number", item.chars().take(40).collect::<String>()))
        })
        .collect()
}

/// The channel whose constant is the first number of the array `name`, from the one place that
/// reads the array.
fn first_channel(text: &str, name: &str) -> Result<u8> {
    let word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let mut found = text.match_indices(name).filter_map(|(at, _)| {
        if text[..at].ends_with(word) {
            return None;
        }
        let index: String = text[at + name.len()..].split_once(']')?.0.split_whitespace().collect();
        let digits = index.strip_prefix("[(channel-")?.strip_suffix(")>>1")?;
        if digits.starts_with('+') {
            return None;
        }
        digits.parse().ok()
    });
    match (found.next(), found.next()) {
        (Some(first), None) => Ok(first),
        _ => Err(format!("{name}: its first channel is not clear")),
    }
}

fn without_comments(mut text: &str) -> Result<String> {
    let mut out = String::with_capacity(text.len());
    while let Some(at) = text.as_bytes().windows(2).position(|w| w == b"//" || w == b"/*") {
        out.push_str(&text[..at]);
        out.push(' ');
        text = if text[at..].starts_with("//") {
            text[at..].find('\n').map_or("", |end| &text[at + end..])
        } else {
            text[at + 2..].split_once("*/").ok_or("a comment does not end")?.1
        };
    }
    out.push_str(text);
    Ok(out)
}

#[derive(Clone, Copy)]
enum Cond {
    None,
    If(Boards),
    Else,
}

/// Sections in the order of the tables, which is the order the driver applies them in.
#[derive(Default)]
struct Profile {
    bytes: Vec<u8>,
    sections: u32,
    skipped: Vec<(&'static str, u32)>,
}

impl Profile {
    fn section(&mut self, kind: Kind, path: u8, boards: &Boards, channels: [u8; 4], records: &mut Vec<[u8; RECORD_LEN]>) -> Result<()> {
        let mut left = if records.is_empty() { [0; 16] } else { *boards };
        let section_bytes = SECTION_LEN.checked_add(records.len().checked_mul(RECORD_LEN).ok_or("the profile is too large")?).ok_or("the profile is too large")?;
        // Cuts with the same RFE types share a section.
        while let Some(&types) = left.iter().find(|types| **types != 0) {
            let next_len = HEADER_LEN.checked_add(self.bytes.len()).and_then(|n| n.checked_add(section_bytes)).ok_or("the profile is too large")?;
            if next_len as u64 > MAX_BYTES {
                return Err(format!("{PHY_NAME}: compiled profile exceeds {} MiB", MAX_BYTES >> 20));
            }
            let mut cuts = 0u16;
            for (cut, of_cut) in left.iter_mut().enumerate().filter(|(_, of_cut)| **of_cut == types) {
                cuts |= 1 << cut;
                *of_cut = 0;
            }
            self.bytes.extend_from_slice(&[kind as u8, path]);
            self.bytes.extend_from_slice(&cuts.to_le_bytes());
            self.bytes.extend_from_slice(&types.to_le_bytes());
            self.bytes.extend_from_slice(&channels);
            self.bytes.extend_from_slice(&(records.len() as u32).to_le_bytes());
            self.bytes.extend(records.iter().flatten());
            self.sections += 1;
        }
        records.clear();
        Ok(())
    }

    /// One value of a table, or `None` for a register outside the profile's ranges.
    fn value(name: &str, kind: Kind, address: u32, value: u32) -> Result<Option<[u8; RECORD_LEN]>> {
        let delay = |us| Ok(Some(record(3, 0, 0, 0, us)));
        match (kind, address) {
            (Kind::Rf, 0xffe) => return delay(50_000),
            (Kind::Rf, 0xfe) => return delay(100),
            (Kind::Baseband | Kind::Agc, 0xfe) => return delay(50_000),
            (Kind::Baseband | Kind::Agc, 0xfd) => return delay(5_000),
            (Kind::Baseband | Kind::Agc, 0xfc) => return delay(1_000),
            (Kind::Baseband | Kind::Agc, 0xfb) => return delay(50),
            (Kind::Baseband | Kind::Agc, 0xfa) => return delay(5),
            (Kind::Baseband | Kind::Agc, 0xf9) => return delay(1),
            _ => {}
        }
        let (op, width, mask) = match kind {
            Kind::Rf => (2, 0, RF_DATA),
            Kind::Mac => (1, 1, 0xff),
            _ => (1, 4, u32::MAX),
        };
        let fits = if kind == Kind::Rf { address <= 0xff } else { address <= 0xffff && address % u32::from(width) == 0 };
        if !fits || value & !mask != 0 {
            return Err(format!("{name}: {value:#x} at {address:#x} does not fit the register"));
        }
        if kind != Kind::Rf && !allowed(address, width.into()) {
            return Ok(None);
        }
        Ok(Some(record(op, width, address as u16, mask, value)))
    }

    fn table(&mut self, text: &str, name: &'static str, kind: Kind, path: u8) -> Result<()> {
        let numbers = array(text, name)?;
        if numbers.is_empty() || numbers.len() % 2 != 0 {
            return Err(format!("{name}: {} numbers are no list of pairs", numbers.len()));
        }
        let mut pairs = numbers.chunks_exact(2).map(|p| (p[0], p[1]));
        let mut records = Vec::new();
        // The boards of this arm, and in a condition those no arm has taken yet.
        let (mut boards, mut cond) = (EVERY_BOARD, Cond::None);
        while let Some((address, value)) = pairs.next() {
            if address >> 30 == 0 {
                match Self::value(name, kind, address, value)? {
                    Some(record) => records.push(record),
                    None => self.skipped.push((name, address)),
                }
                continue;
            }
            self.section(kind, path, &boards, EVERY_CHANNEL, &mut records)?;
            let bad = |why: &str| format!("{name}: condition {address:#010x} {value:#x}: {why}");
            let (arm, cut, rfe) = (address >> 28, address >> 24 & 15, address & 0xff);
            if value != 0 || address & 0x00ff_ff00 != 0 || (arm >= 0xa && address & 0x0fff_ffff != 0) {
                return Err(bad("depends on more than the cut and the RFE type"));
            }
            match (arm, cond) {
                (0x8, Cond::None) | (0x9, Cond::If(_)) => {
                    if rfe > 31 || pairs.next() != Some((1 << 30, 0)) {
                        return Err(bad("unknown form"));
                    }
                    let mut left = match cond {
                        Cond::If(left) => left,
                        _ => EVERY_BOARD,
                    };
                    for (n, (arm, left)) in boards.iter_mut().zip(&mut left).enumerate() {
                        *arm = if cut == 0 || cut as usize == n { *left & 1 << rfe } else { 0 };
                        *left &= !*arm;
                    }
                    cond = Cond::If(left);
                }
                (0xa, Cond::If(left)) => (boards, cond) = (left, Cond::Else),
                (0xb, Cond::If(_) | Cond::Else) => (boards, cond) = (EVERY_BOARD, Cond::None),
                _ => return Err(bad("out of place")),
            }
        }
        if !matches!(cond, Cond::None) {
            return Err(format!("{name}: a condition does not end"));
        }
        self.section(kind, path, &boards, EVERY_CHANNEL, &mut records)
    }

    /// The synthesizer constant of each 5 GHz center channel, for every board.
    fn synthesizer(&mut self, text: &str) -> Result<()> {
        let mut constants = [None; 256];
        for name in ["low_band", "middle_band", "high_band"] {
            let values = array(text, name)?;
            let first = first_channel(text, name)?;
            for (i, value) in values.into_iter().enumerate() {
                let center = usize::from(first) + 2 * i;
                match (value, constants.get_mut(center)) {
                    (0xff, _) => {}
                    (0..=7, Some(constant @ None)) if center > 14 => *constant = Some(value),
                    _ => return Err(format!("{name}: {value:#x} for channel {center} is no synthesizer constant")),
                }
            }
        }
        for (center, width) in centers_5g() {
            let value = constants[usize::from(center)].ok_or_else(|| format!("no synthesizer constant for channel {center}"))?;
            let constant = record(2, 0, RF_SYNTH, RF_SYNTH_FIELD, value << RF_SYNTH_FIELD.trailing_zeros());
            self.section(Kind::Channel, 0, &EVERY_BOARD, [2, width, center, center], &mut vec![constant])?;
        }
        Ok(())
    }
}

/// A radio profile, and the writes that were left out of it: the array and the register.
#[derive(Debug)]
pub struct Compiled {
    pub phy: Vec<u8>,
    pub skipped: Vec<(&'static str, u32)>,
}

/// Compiles the start tables of `rtw8822b_table.c` and the 5 GHz synthesizer constants of
/// `rtw8822b.c` into a profile for every cut and RFE type. The power tables stay out: the driver
/// takes each board's power from its EFUSE.
pub fn compile_rtw8822b_phy(tables: &[u8], chip: &[u8]) -> Result<Compiled> {
    let source = |bytes, what: &str| {
        let text = std::str::from_utf8(bytes).map_err(|_| format!("the {what} are not a text file"))?;
        without_comments(text).map_err(|e| format!("the {what}: {e}"))
    };
    let (text, chip) = (source(tables, "radio tables")?, source(chip, "channel constants")?);
    let mut profile = Profile::default();
    for (name, kind, path) in [
        ("rtw8822b_mac", Kind::Mac, 0xff),
        ("rtw8822b_bb", Kind::Baseband, 0xff),
        ("rtw8822b_agc", Kind::Agc, 0xff),
        ("rtw8822b_rf_a", Kind::Rf, 0),
        ("rtw8822b_rf_b", Kind::Rf, 1),
    ] {
        profile.table(&text, name, kind, path)?;
    }
    profile.synthesizer(&chip)?;
    let mut phy = Vec::with_capacity(HEADER_LEN + profile.bytes.len());
    phy.extend_from_slice(MAGIC);
    phy.extend_from_slice(&CHIP.to_le_bytes());
    phy.extend_from_slice(&(HEADER_LEN as u16).to_le_bytes());
    phy.extend_from_slice(&profile.sections.to_le_bytes());
    phy.extend_from_slice(&((HEADER_LEN + profile.bytes.len()) as u32).to_le_bytes());
    phy.resize(HEADER_LEN, 0);
    phy.append(&mut profile.bytes);
    let crc = crc32_ieee(&phy);
    phy[20..24].copy_from_slice(&crc.to_le_bytes());
    validate_rtw8822b_phy(&phy)?;
    Ok(Compiled { phy, skipped: profile.skipped })
}

// ---- Getting them -----------------------------------------------------------------------------

/// Both files, checked.
#[derive(Clone, Debug)]
pub struct WifiFirmware {
    fw: Vec<u8>,
    phy: Vec<u8>,
}

impl WifiFirmware {
    fn new(fw: Vec<u8>, phy: Vec<u8>, out: &mut impl Write) -> Result<Self> {
        let (fw_info, phy_info) = (validate_rtw8822b_fw(&fw)?, validate_rtw8822b_phy(&phy)?);
        say(out, format_args!("{FW_NAME}: {} bytes, SHA-256 {}: {fw_info}", fw.len(), sha256_hex(&fw)))?;
        say(out, format_args!("{PHY_NAME}: {} bytes, SHA-256 {}: {phy_info}", phy.len(), sha256_hex(&phy)))?;
        Ok(Self { fw, phy })
    }

    /// The profile goes first: the driver starts as soon as it sees the MCU image.
    pub fn files(self) -> [(&'static str, Vec<u8>); 2] {
        [(PHY_KEY, self.phy), (FW_KEY, self.fw)]
    }

    pub fn len(&self) -> usize {
        self.fw.len() + self.phy.len()
    }
}

/// Where the two files come from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source<'a> {
    /// A folder `wifi-fw fetch` wrote.
    Dir(&'a Path),
    Fetch(Inputs<'a>),
}

/// What a fetch reads instead of the pinned URLs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Inputs<'a> {
    pub fw_file: Option<&'a str>,
    pub table_file: Option<&'a str>,
    pub chip_file: Option<&'a str>,
    pub fw_url: Option<&'a str>,
    pub table_url: Option<&'a str>,
    pub chip_url: Option<&'a str>,
}

impl<'a> Source<'a> {
    /// The store options of `usb-make` and `install-pkg`.
    pub fn from_flags(f: &Flags<'a>) -> Result<Option<Self>> {
        match (f.get("--wifi-fw-dir"), f.get("--fetch-wifi-fw")) {
            (Some(_), Some(_)) => Err("give --wifi-fw-dir or --fetch-wifi-fw, not both".into()),
            (Some(dir), None) => Ok(Some(Self::Dir(Path::new(dir)))),
            (None, Some(_)) => Ok(Some(Self::Fetch(Inputs::default()))),
            (None, None) => Ok(None),
        }
    }

    pub fn load(self, out: &mut impl Write) -> Result<WifiFirmware> {
        match self {
            Self::Dir(dir) => WifiFirmware::new(read(&dir.join(FW_NAME))?, read(&dir.join(PHY_NAME))?, out),
            Self::Fetch(inputs) => fetch_rtw8822b(inputs, out),
        }
    }
}

fn say(out: &mut impl Write, text: fmt::Arguments<'_>) -> Result<()> {
    writeln!(out, "{text}").map_err(|e| e.to_string())
}

fn read(path: &Path) -> Result<Vec<u8>> {
    std::fs::File::open(path).map_err(|e| e.to_string()).and_then(bounded).map_err(|e| format!("{}: {e}", path.display()))
}

fn bounded(from: impl Read) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    from.take(MAX_BYTES + 1).read_to_end(&mut bytes).map_err(|e| e.to_string())?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(format!("larger than {} MiB", MAX_BYTES >> 20));
    }
    Ok(bytes)
}

fn curl_args(url: &str) -> Result<Vec<String>> {
    if !url.starts_with("https://") || url.bytes().any(|b| b <= b' ' || b == 0x7f) {
        return Err(format!("{url:?}: only https:// addresses"));
    }
    // `-q` first: no user configuration. Redirects are not followed.
    let args = ["-q", "-fsS", "--globoff", "--proto", "=https", "--tlsv1.2", "--connect-timeout", "20", "--max-time", "180", "--max-filesize"];
    let limit = MAX_BYTES.to_string();
    Ok(args.into_iter().chain([limit.as_str(), "--url", url]).map(String::from).collect())
}

fn download(url: &str) -> Result<Vec<u8>> {
    let mut child = Command::new("curl")
        .args(curl_args(url)?)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot run curl ({e}): install it, or download {url} yourself and give the file"))?;
    let stdout = child.stdout.take().ok_or("curl: no output".to_string())?;
    let stderr = child.stderr.take().ok_or("curl: no error output".to_string())?;
    let (bytes, err_bytes) = std::thread::scope(|s| {
        let err_handle = s.spawn(move || {
            let mut buf = Vec::new();
            let _ = stderr.take(64 * 1024).read_to_end(&mut buf);
            buf
        });
        let bytes = bounded(stdout);
        if bytes.is_err() {
            let _ = child.kill();
        }
        (bytes, err_handle.join().unwrap_or_default())
    });
    let status = child.wait().map_err(|e| format!("curl: {e}"))?;
    let bytes = bytes.map_err(|e| format!("{url}: {e}"))?;
    if !status.success() {
        let msg = String::from_utf8_lossy(&err_bytes);
        let msg = msg.trim();
        return Err(if msg.is_empty() { format!("{url}: curl exited with {status}") } else { format!("{url}: {msg}") });
    }
    Ok(bytes)
}

/// Reads or downloads the MCU image, the radio tables and the channel constants, and compiles
/// the last two.
pub fn fetch_rtw8822b(inputs: Inputs<'_>, out: &mut impl Write) -> Result<WifiFirmware> {
    let mut get = |file: Option<&str>, url: Option<&str>, pinned: &str, what: &str| match (file, url) {
        (Some(_), Some(_)) => Err(format!("give a file or an address for the {what}, not both")),
        (Some(file), None) => read(Path::new(file)),
        (None, url) => {
            let url = url.unwrap_or(pinned);
            say(out, format_args!("Downloading the {what} from {url}"))?;
            out.flush().map_err(|e| e.to_string())?;
            download(url)
        }
    };
    let fw = get(inputs.fw_file, inputs.fw_url, FW_URL, "RTL8822B firmware")?;
    validate_rtw8822b_fw(&fw)?;
    let table = get(inputs.table_file, inputs.table_url, TABLE_URL, "RTL8822B radio tables")?;
    let chip = get(inputs.chip_file, inputs.chip_url, CHIP_URL, "RTL8822B channel constants")?;
    let Compiled { phy, skipped } = compile_rtw8822b_phy(&table, &chip)?;
    for (name, address) in &skipped {
        say(out, format_args!("Left out {name} register {address:#x}: outside the ranges a profile may write"))?;
    }
    WifiFirmware::new(fw, phy, out)
}

/// `dho900-img wifi-fw fetch`.
pub fn run(args: &[String], out: &mut impl Write) -> Result<()> {
    let Some(("fetch", args)) = args.split_first().map(|(cmd, args)| (cmd.as_str(), args)) else {
        return Err("expected wifi-fw fetch --out-dir DIR [--fw-file FILE | --fw-url URL] [--table-file FILE | --table-url URL] [--chip-file FILE | --chip-url URL]".into());
    };
    let f = Flags::parse(args, &["--out-dir", "--fw-file", "--table-file", "--chip-file", "--fw-url", "--table-url", "--chip-url"], &[])?;
    let dir = Path::new(f.require("--out-dir")?);
    let inputs = Inputs {
        fw_file: f.get("--fw-file"),
        table_file: f.get("--table-file"),
        chip_file: f.get("--chip-file"),
        fw_url: f.get("--fw-url"),
        table_url: f.get("--table-url"),
        chip_url: f.get("--chip-url"),
    };
    let WifiFirmware { fw, phy } = fetch_rtw8822b(inputs, out)?;
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    for (name, bytes) in [(FW_NAME, fw), (PHY_NAME, phy)] {
        let path = dir.join(name);
        crate::write_image(&path, bytes.len() as u64, false, |file| file.write_all(&bytes).map_err(|e| e.to_string()))?;
        say(out, format_args!("Wrote {}", path.display()))?;
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use usb_wifi_rtl8822bu::{Channel, Firmware, PhyError, PhyProfile, Width};

    /// An image of made-up bytes: DMEM, IMEM and, with `extended`, EMEM.
    pub(crate) fn test_fw(extended: bool) -> Vec<u8> {
        let mut file = vec![0; 64];
        (file[4], file[6], file[0x18]) = (3, 7, u8::from(extended) << 4);
        for (at, value) in [(0x20, 0x8020_0000), (0x24, 24), (0x30, 40), (0x34, 16), (0x38, 0x8010_0000), (0x3c, 0x8000_0000u32)] {
            crate::put_le32(&mut file, at, value);
        }
        file.resize(64 + 24 + 40 + 16 + if extended { 24 } else { 0 }, 0x5a);
        file
    }

    /// Made-up tables in the shape of the real source.
    pub(crate) const TABLES: &str = "
/* rtw8822b_mac[] = { 1, 2 } in a comment */
#include \"x.h\"
static const u32 rtw8822b_mac[] = {
	0x010, 0x000000AA, // outside the ranges
	0x404, 0x00000055,
	0xFFFF, 0x00000000,
};
DECLARE(rtw8822b_mac, x);
static const u32 rtw8822b_agc[] = {
	0x81C, 0x00000001,
	0x80000000,	0x00000000,	0x40000000,	0x00000000,
	0x81C, 0x00000002,
	0x90000003,	0x00000000,	0x40000000,	0x00000000,
	0x81C, 0x00000003,
	0xA0000000,	0x00000000,
	0x81C, 0x00000004,
	0xB0000000,	0x00000000,
	0x81C, 0x00000005,
};
static const u32 rtw8822b_bb[] = { 0x800, 0x11223344, 0xFE, 0, 0xfd, 0, 0xfc, 0, 0xfb, 0, 0xfa, 0, 0xf9, 0, 0x1904, 7u };
static const struct pair rtw8822b_bb_other[] = { { 0, 0, 0, 0x00000c20, 0xffffffff, 0x01020304, }, };
static const u32 rtw8822b_rf_a[] = {
	0x83000003,	0x00000000,	0x40000000,	0x00000000,
	0x018, 0x00010001,
	0x93000001,	0x00000000,	0x40000000,	0x00000000,
	0x018, 0x00010002,
	0x90000003,	0x00000000,	0x40000000,	0x00000000,
	0x018, 0x00010003,
	0xA0000000,	0x00000000,
	0x018, 0x00010004,
	0xB0000000,	0x00000000,
	0xFFE, 0x00000000,
	0x0FE, 0x00000000,
	0x0BE, 0x000FFFFF,
};
static const u32 rtw8822b_rf_b[] = { 0x18, 0x5 };
";

    /// Made-up channel constants in the shape of the real source: the center channel modulo 8.
    pub(crate) fn chip_source() -> String {
        let mut text = String::from("/* low_band[1] = { 9 } */\n");
        for (name, first, len) in [("low_band", 36, 15), ("middle_band", 100, 23), ("high_band", 149, 9)] {
            let numbers = (0..len).map(|i| first + 2 * i).map(|c| if matches!(c, 50 | 114 | 130 | 163) { "0xff".into() } else { format!("{:#x}", c % 8) });
            text += &format!("static const u8 {name}[{len}] = {{{}}};\n", numbers.collect::<Vec<_>>().join(", "));
        }
        for (name, first) in [("low_band", 36), ("middle_band", 100), ("high_band", 149)] {
            text += &format!("\tx = {name}[(channel - {first}) >> 1];\n");
        }
        text
    }

    fn compile(tables: &str) -> Result<Compiled> {
        compile_rtw8822b_phy(tables.as_bytes(), chip_source().as_bytes())
    }

    pub(crate) fn test_firmware() -> WifiFirmware {
        WifiFirmware { fw: test_fw(false), phy: compile(TABLES).unwrap().phy }
    }

    /// Kind, path, operation, address and value of what one board gets at the start, in order.
    fn applied(phy: &[u8], cut: u8, rfe: u8) -> Vec<(u8, u8, u8, u16, u32)> {
        let (mut out, mut at) = (Vec::new(), HEADER_LEN);
        while at < phy.len() {
            let s = &phy[at..][..SECTION_LEN];
            let len = le32(s, 12) as usize * RECORD_LEN;
            if s[0] <= 4 && le16(s, 2) & 1 << cut != 0 && le32(s, 4) & 1 << rfe != 0 {
                out.extend(phy[at + SECTION_LEN..][..len].chunks(RECORD_LEN).map(|r| (s[0], s[1], r[0], le16(r, 2), le32(r, 8))));
            }
            at += SECTION_LEN + len;
        }
        out
    }

    #[test]
    fn firmware_is_accepted_exactly_when_the_driver_accepts_it() {
        let good = test_fw(true);
        let info = validate_rtw8822b_fw(&good).unwrap();
        assert_eq!((info.version, info.subversion, info.sections.as_slice()), (3, 7, &[(0x20_0000, 32), (0, 48), (0x10_0000, 24)][..]));
        assert_eq!(info.sections, Firmware::parse(&good).unwrap().sections.iter().map(|s| (s.address, s.bytes.len())).collect::<Vec<_>>());
        validate_rtw8822b_fw(&test_fw(false)).unwrap();
        let changed = |at: usize, value: u32| {
            let mut file = good.clone();
            crate::put_le32(&mut file, at, value);
            file
        };
        let html = b"<!DOCTYPE html><html><body>".repeat(20);
        let bad = [Vec::new(), good[..63].to_vec(), good[..good.len() - 1].to_vec(), [&good[..], &[0]].concat(), html, changed(0x24, 0),
            changed(0x24, u32::MAX), changed(0x30, 41), changed(0x18, 0), changed(0x20, 0x7fff_fff0), changed(0x3c, 0x7fff_ffff)];
        for file in bad {
            assert_eq!(validate_rtw8822b_fw(&file).is_ok(), Firmware::parse(&file).is_ok(), "{} bytes", file.len());
        }
        assert!(validate_rtw8822b_fw(&changed(0x30, 41)).unwrap_err().contains("not an RTL8822B firmware image"));
    }

    #[test]
    fn tables_compile_to_the_values_of_each_board_in_order() {
        let Compiled { phy, skipped } = compile(TABLES).unwrap();
        assert_eq!(skipped, [("rtw8822b_mac", 0x10), ("rtw8822b_mac", 0xffff)]);
        let agc = |v| [(3, 0xff, 1, 0x81c, 1), (3, 0xff, 1, 0x81c, v), (3, 0xff, 1, 0x81c, 5)];
        let start = [(1, 0xff, 1, 0x404, 0x55), (2, 0xff, 1, 0x800, 0x1122_3344), (2, 0xff, 3, 0, 50_000), (2, 0xff, 3, 0, 5_000),
            (2, 0xff, 3, 0, 1_000), (2, 0xff, 3, 0, 50), (2, 0xff, 3, 0, 5), (2, 0xff, 3, 0, 1), (2, 0xff, 1, 0x1904, 7)];
        let end = [(4, 0, 3, 0, 50_000), (4, 0, 3, 0, 100), (4, 0, 2, 0xbe, 0xfffff), (4, 1, 2, 0x18, 5)];
        // Cut D is 3. A cut's own arm comes before the arm for any cut.
        for (cut, rfe, agc_value, rf) in [(3, 3, 3, 1), (3, 1, 4, 2), (2, 3, 3, 3), (2, 1, 4, 4), (3, 0, 2, 4), (0, 31, 4, 4)] {
            let want = [&start[..], &agc(agc_value), &[(4, 0, 2, 0x18, 0x10000 + rf)], &end].concat();
            assert_eq!(applied(&phy, cut, rfe), want, "cut {cut}, type {rfe}");
        }
        let info = validate_rtw8822b_phy(&phy).unwrap();
        assert_eq!((info.boards, info.five_ghz, info.kinds[0], info.kinds[1], info.kinds[4]), (EVERY_BOARD, 43, (1, 1), (1, 8), (43, 43)));
        assert!(info.to_string().contains("32 RFE types; 2.4 GHz and 5 GHz (43 center channels)"), "{info}");
        for cut in 0..16 {
            for rfe in 0..32 {
                PhyProfile::parse(&phy, cut, rfe).unwrap();
            }
        }
        assert_eq!(PhyProfile::parse(&phy, 3, 32), Err(PhyError::NoMatch));
    }

    /// The sections, header and records, for center channels.
    fn channel_sections(phy: &[u8]) -> Vec<(&[u8], &[u8])> {
        let (mut out, mut at) = (Vec::new(), HEADER_LEN);
        while at < phy.len() {
            let (s, rest) = phy[at..].split_at(SECTION_LEN);
            let records = &rest[..le32(s, 12) as usize * RECORD_LEN];
            if s[0] == 5 {
                out.push((s, records));
            }
            at += SECTION_LEN + records.len();
        }
        out
    }

    #[test]
    fn every_channel_the_driver_tunes_to_has_its_own_synthesizer_constant() {
        let phy = compile(TABLES).unwrap().phy;
        let sections = channel_sections(&phy);
        let mut centers = std::collections::BTreeSet::new();
        for (bit, width) in [Width::Mhz20, Width::Mhz40, Width::Mhz80].into_iter().enumerate() {
            for (center, primary) in (0..=255).flat_map(|center| (0..=255).map(move |primary| (center, primary))) {
                let Some(channel) = Channel::new(center, primary, width) else { continue };
                // The sections the driver applies on this channel.
                let fit = sections.iter().filter(|(s, _)| {
                    s[8] & if channel.five_ghz() { 2 } else { 1 } != 0 && s[9] & 1 << bit != 0 && (s[10]..=s[11]).contains(&center)
                });
                let got: Vec<_> = fit.map(|(s, records)| (s[1], le16(s, 2), le32(s, 4), records.to_vec())).collect();
                if channel.five_ghz() {
                    let constant = record(2, 0, 0xbe, 0x38000, u32::from(center % 8) << 15).to_vec();
                    assert_eq!(got, [(0, 0xffff, u32::MAX, constant)], "channel {center}");
                    centers.insert((center, 1 << bit));
                } else {
                    assert!(got.is_empty(), "channel {center}");
                }
            }
        }
        assert_eq!(centers, centers_5g().collect());

        // A profile without one of them says so.
        let mut less = phy.clone();
        let last = less.len() - RECORD_LEN;
        less[last + 2] = 0xbd;
        less[20..24].fill(0);
        let crc = crc32_ieee(&less);
        less[20..24].copy_from_slice(&crc.to_le_bytes());
        let info = validate_rtw8822b_phy(&less).unwrap();
        assert!(info.to_string().ends_with("2.4 GHz and 42 of 43 5 GHz center channels"), "{info}");
    }

    #[test]
    fn channel_constants_that_are_not_understood_make_no_profile() {
        let chip = chip_source();
        let cases = [
            ("static const u8 low_band", "static const u8 other", "no array low_band"),
            ("u8 high_band[9]", "u8 low_band[9]", "twice"),
            ("low_band[15]", "low_band[16]", "has 15 numbers, not 16"),
            ("{0x4,", "{0x8,", "0x8 for channel 36 is no synthesizer constant"),
            ("{0x4,", "{0xff,", "no synthesizer constant for channel 36"),
            ("{0x4,", "{X,", "not a number"),
            ("- 100)", "- 102)", "no synthesizer constant for channel 100"),
            ("- 100)", "- 60)", "for channel 60 is no"),
            ("- 149)", "- 249)", "for channel 257 is no"),
            ("- 149)", "+ 149)", "first channel is not clear"),
            ("- 149) >> 1", "- 149) >> 2", "first channel is not clear"),
            ("\tx = low_band[(channel - 36) >> 1];\n", "", "first channel is not clear"),
            ("x = middle_band[(channel - 100) >> 1];", "x = middle_band[(channel - 100) >> 1]; y = middle_band[(channel - 102) >> 1];", "first channel is not clear"),
            ("/*", "/* /*", ""),
            ("*/", "", "a comment does not end"),
        ];
        for (from, to, want) in cases {
            let source = chip.replacen(from, to, 1);
            assert_ne!(source, chip);
            let made = compile_rtw8822b_phy(TABLES.as_bytes(), source.as_bytes());
            match want {
                "" => assert!(made.is_ok()),
                _ => assert!(made.as_ref().is_err_and(|e| e.contains(want)), "{to:?}: {:?}", made.err()),
            }
        }
        for source in [&b"<html></html>"[..], &[0xff, 0xfe], b""] {
            assert!(compile_rtw8822b_phy(TABLES.as_bytes(), source).is_err());
        }
    }

    #[test]
    fn sources_that_are_not_understood_make_no_profile() {
        let cases = [
            ("rtw8822b_mac[]", "other[]", "no array rtw8822b_mac"),
            ("rtw8822b_rf_b[] = {", "rtw8822b_rf_a[] = {", "twice"),
            ("0x404, 0x00000055", "0x404", "no list of pairs"),
            ("0x404, 0x00000055", "0x404, X(1)", "not a number"),
            ("0x404, 0x00000055", "0x404, 0x+1", "not a number"),
            ("0x404, 0x00000055", "0x404, 010", "not a number"),
            ("0x404, 0x00000055", "0x404, 0x100", "does not fit"),
            ("0x404, 0x00000055", "0x10000, 0x55", "does not fit"),
            ("0x800, 0x11223344", "0x802, 0x11223344", "does not fit"),
            ("0x0BE, 0x000FFFFF", "0x0BE, 0x00100000", "does not fit"),
            ("0x0BE, 0x000FFFFF", "0x100, 0x00000000", "does not fit"),
            ("0x90000003", "0x90000103", "more than the cut"),
            ("0x90000003", "0x90000020", "unknown form"),
            ("0x90000003,	0x00000000,	0x40000000", "0x90000003,	0x00000000,	0x81C", "unknown form"),
            ("0x80000000", "0x90000000", "out of place"),
            ("0x90000003", "0x80000003", "out of place"),
            ("0x81C, 0x00000004,", "0x81C, 0x00000004, 0x90000004, 0, 0x40000000, 0,", "out of place"),
            ("0x81C, 0x00000004,", "0x81C, 0x00000004, 0xA0000000, 0,", "out of place"),
            ("	0xB0000000,	0x00000000,\n	0x81C, 0x00000005,\n", "", "does not end"),
        ];
        for (from, to, want) in cases {
            let source = TABLES.replacen(from, to, if from.contains("mac[]") { 2 } else { 1 });
            assert_ne!(source, TABLES);
            let err = compile(&source).unwrap_err();
            assert!(err.contains(want), "{to:?}: {err}");
        }
        assert!(compile("<html></html>").unwrap_err().contains("not the RTL8822B source"));
        // A profile that was changed or cut short is refused, as the driver refuses it.
        let phy = test_firmware().phy;
        for (at, to) in [(0, b'X'), (16, 0), (20, phy[20] ^ 1), (HEADER_LEN, 9), (phy.len() - 1, 1)] {
            let mut bad = phy.clone();
            bad[at] = to;
            if at >= HEADER_LEN {
                bad[20..24].fill(0);
                let crc = crc32_ieee(&bad);
                bad[20..24].copy_from_slice(&crc.to_le_bytes());
            }
            assert!(validate_rtw8822b_phy(&bad).is_err() && PhyProfile::parse(&bad, 3, 3).is_err(), "byte {at}");
        }
        assert!(validate_rtw8822b_phy(&phy[..phy.len() - 1]).is_err());
    }

    #[test]
    fn local_files_become_a_checked_folder_and_addresses_stay_https() {
        let dir = std::env::temp_dir().join(format!("dho900-wifi-fw-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = |name: &str| dir.join(name).to_string_lossy().into_owned();
        std::fs::write(path("fw"), test_fw(false)).unwrap();
        std::fs::write(path("table.c"), TABLES).unwrap();
        std::fs::write(path("chip.c"), chip_source()).unwrap();
        let args = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let (fw, table, chip, made) = (path("fw"), path("table.c"), path("chip.c"), path("made"));
        let mut out = Vec::new();
        run(&args(&["fetch", "--out-dir", &made, "--fw-file", &fw, "--table-file", &table, "--chip-file", &chip]), &mut out).unwrap();
        let said = String::from_utf8(out).unwrap();
        assert!(said.contains("version 3.7") && said.contains("register 0x10") && !said.contains("Downloading"), "{said}");
        let [phy, image] = Source::Dir(Path::new(&made)).load(&mut std::io::sink()).unwrap().files();
        assert_eq!((phy.0, image.0, image.1), (PHY_KEY, FW_KEY, test_fw(false)));
        assert_eq!(phy.1, test_firmware().phy);
        let refused = [
            (vec!["fetch"], "--out-dir is required"),
            (vec!["fetch", "--out-dir", "x", "--fw-file", &fw, "--fw-url", "https://example.com/"], "not both"),
            (vec!["fetch", "--out-dir", "x", "--fw-url", "http://example.com/"], "only https://"),
            (vec!["fetch", "--out-dir", "x", "--fw-file", &table], "not an RTL8822B firmware image"),
            (vec!["fetch", "--out-dir", "x", "--fw-file", &fw, "--table-file", &table, "--chip-file", &table], "no array low_band"),
            (vec!["fetch", "--out-dir", "x", "--fw-file", &fw, "--table-file", &table, "--chip-file", &chip, "--chip-url", "https://example.com/"], "not both"),
            (vec!["fetch", "--out-dir", "x", "--fw-file", &fw, "--table-file", &table, "--chip-url", "http://example.com/"], "only https://"),
            (vec!["put"], "expected wifi-fw fetch"),
        ];
        for (list, want) in refused {
            let err = run(&args(&list), &mut std::io::sink()).unwrap_err();
            assert!(err.contains(want), "{list:?}: {err}");
        }
        std::fs::write(dir.join("made").join(FW_NAME), b"<html>").unwrap();
        assert!(Source::Dir(Path::new(&made)).load(&mut std::io::sink()).is_err(), "a folder is checked again");
        assert!(bounded(std::io::repeat(0)).unwrap_err().contains("8 MiB"));
        for url in [FW_URL, TABLE_URL, CHIP_URL] {
            assert!(url.starts_with("https://git.kernel.org/"));
            let args = curl_args(url).unwrap();
            assert!(args[0] == "-q" && args.ends_with(&["--url".to_string(), url.to_string()]) && args.windows(2).any(|w| w == ["--proto", "=https"]));
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
