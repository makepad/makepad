//! The networks the robot may join: `/boot/wifi.pmk` in slot A, the `MKPW` format, version 2.
//!
//! The file has 4096 bytes. All numbers are little endian, and what is reserved is zero.
//!
//! | Bytes | Header |
//! |---|---|
//! | 0..4 | `MKPW` |
//! | 4 | the version, 2 |
//! | 5 | flags, 0 |
//! | 6 | the number of entries, 1 to 56 |
//! | 7, 8..12 | reserved |
//! | 12..16 | CRC-32 (IEEE) of the header's first 12 bytes and of all entries |
//!
//! | Bytes | Each of the entries, which follow at once |
//! |---|---|
//! | 0 | the priority: the highest of the networks in sight wins |
//! | 1 | [`FLAG_TETHER`], [`FLAG_HIDDEN`] |
//! | 2 | the length of the name, 1 to 32 |
//! | 3 | reserved |
//! | 4..36 | the name, with zeros behind it |
//! | 36..68 | the pairwise master key |
//! | 68..72 | reserved |
//!
//! Names tell where the robot is, and the keys open its networks. `Debug` shows neither.
#![forbid(unsafe_code)]

use core::{cmp::Reverse, fmt};
use makepad_os_core::crc32::crc32_ieee;
use wireless::sdio::wq9201s::gate3::{Band, ScanEntry};

pub const PATH: &str = "/boot/wifi.pmk";
pub const FILE_BYTES: usize = 4096;
/// As many as the file holds.
pub const MAX_NETWORKS: usize = (FILE_BYTES - HEADER) / ENTRY;
/// A phone's hotspot.
pub const FLAG_TETHER: u8 = 1 << 0;
/// It keeps its name to itself until somebody asks for it.
pub const FLAG_HIDDEN: u8 = 1 << 1;

const MAGIC: [u8; 4] = *b"MKPW";
const VERSION: u8 = 2;
const HEADER: usize = 16;
const ENTRY: usize = 72;
const SSID: usize = 32;
/// The bytes of the header that the checksum covers.
const SUMMED: usize = 12;
const _: () = assert!(MAX_NETWORKS == 56);

/// Why a file or an entry is no good.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ListFault {
    /// The file is shorter than its entries, or than a header.
    Short(usize),
    Magic,
    Version(u8),
    /// None, or more than [`MAX_NETWORKS`].
    Count(usize),
    Checksum,
    /// Something reserved is not zero, in the header or in this entry.
    Reserved(Option<usize>),
    /// The name has no byte or more than 32.
    NameLength(usize),
    /// This entry has bytes behind its name.
    Padding(usize),
}

/// A saved network.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct WifiProfile {
    pub priority: u8,
    pub flags: u8,
    ssid_len: u8,
    ssid: [u8; SSID],
    pmk: [u8; 32],
}

const _: () = assert!(size_of::<WifiProfile>() <= ENTRY && !core::mem::needs_drop::<WifiProfile>());

impl WifiProfile {
    const EMPTY: Self = Self { priority: 0, flags: 0, ssid_len: 0, ssid: [0; SSID], pmk: [0; 32] };

    pub fn new(priority: u8, flags: u8, name: &[u8], pmk: [u8; 32]) -> Result<Self, ListFault> {
        if flags & !(FLAG_TETHER | FLAG_HIDDEN) != 0 { return Err(ListFault::Reserved(None)); }
        let mut ssid = [0; SSID];
        match ssid.get_mut(..name.len()) {
            Some(room) if !name.is_empty() => room.copy_from_slice(name),
            _ => return Err(ListFault::NameLength(name.len())),
        }
        Ok(Self { priority, flags, ssid_len: name.len() as u8, ssid, pmk })
    }

    pub fn ssid(&self) -> &[u8] { &self.ssid[..usize::from(self.ssid_len)] }
    pub fn pmk(&self) -> &[u8; 32] { &self.pmk }
    pub fn is_hidden(&self) -> bool { self.flags & FLAG_HIDDEN != 0 }

    /// Entry `n` of a file.
    fn parse(n: usize, raw: &[u8; ENTRY]) -> Result<Self, ListFault> {
        let [priority, flags, len, reserved, ..] = *raw;
        if reserved != 0 || flags & !(FLAG_TETHER | FLAG_HIDDEN) != 0 || raw[68..] != [0; 4] { return Err(ListFault::Reserved(Some(n))); }
        let len = usize::from(len);
        if !(1..=SSID).contains(&len) { return Err(ListFault::NameLength(len)); }
        if raw[4 + len..36].iter().any(|&b| b != 0) { return Err(ListFault::Padding(n)); }
        let mut profile = Self { priority, flags, ssid_len: len as u8, ..Self::EMPTY };
        profile.ssid.copy_from_slice(&raw[4..36]);
        profile.pmk.copy_from_slice(&raw[36..68]);
        Ok(profile)
    }

    fn write(&self, raw: &mut [u8; ENTRY]) {
        raw.fill(0);
        raw[..3].copy_from_slice(&[self.priority, self.flags, self.ssid_len]);
        raw[4..36].copy_from_slice(&self.ssid);
        raw[36..68].copy_from_slice(&self.pmk);
    }
}

impl fmt::Debug for WifiProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WifiProfile").field("priority", &self.priority).field("flags", &self.flags).field("ssid", &"<redacted>").field("pmk", &"<redacted>").finish()
    }
}

/// The saved networks, in the file's order.
#[derive(Clone, PartialEq, Eq)]
pub struct WifiProfileList {
    profiles: [WifiProfile; MAX_NETWORKS],
    count: usize,
}

impl Default for WifiProfileList {
    fn default() -> Self { Self::new() }
}

impl WifiProfileList {
    pub const fn new() -> Self { Self { profiles: [WifiProfile::EMPTY; MAX_NETWORKS], count: 0 } }

    /// Replaces the list with the one in `file`. After an error the list is empty.
    pub fn read(&mut self, file: &[u8]) -> Result<(), ListFault> {
        self.count = 0;
        let (header, rest) = file.split_first_chunk::<HEADER>().ok_or(ListFault::Short(file.len()))?;
        if header[..4] != MAGIC { return Err(ListFault::Magic); }
        if header[4] != VERSION { return Err(ListFault::Version(header[4])); }
        let count = usize::from(header[6]);
        if !(1..=MAX_NETWORKS).contains(&count) { return Err(ListFault::Count(count)); }
        let entries = rest.get(..count * ENTRY).ok_or(ListFault::Short(file.len()))?;
        if header[SUMMED..] != checksum(header, entries) { return Err(ListFault::Checksum); }
        if header[5] != 0 || header[7..SUMMED] != [0; 5] { return Err(ListFault::Reserved(None)); }
        for (n, (raw, profile)) in entries.as_chunks().0.iter().zip(&mut self.profiles).enumerate() { *profile = WifiProfile::parse(n, raw)?; }
        self.count = count;
        Ok(())
    }

    /// The whole file. An empty list has none: nothing is written then.
    pub fn serialize(&self, file: &mut [u8; FILE_BYTES]) -> Result<(), ListFault> {
        if self.count == 0 { return Err(ListFault::Count(0)); }
        file.fill(0);
        let (header, rest) = file.split_at_mut(HEADER);
        header[..4].copy_from_slice(&MAGIC);
        (header[4], header[6]) = (VERSION, self.count as u8);
        for (raw, profile) in rest.as_chunks_mut().0.iter_mut().zip(self.profiles()) { profile.write(raw); }
        let sum = checksum(header, &rest[..self.count * ENTRY]);
        header[SUMMED..].copy_from_slice(&sum);
        Ok(())
    }

    pub fn profiles(&self) -> &[WifiProfile] { &self.profiles[..self.count] }
    pub fn len(&self) -> usize { self.count }
    pub fn is_empty(&self) -> bool { self.count == 0 }

    /// Takes the place of the network with the same name, or comes last. An error if the list is full.
    pub fn upsert(&mut self, profile: WifiProfile) -> Result<(), ListFault> {
        let at = self.profiles().iter().position(|known| known.ssid() == profile.ssid()).unwrap_or(self.count);
        *self.profiles.get_mut(at).ok_or(ListFault::Count(at + 1))? = profile;
        self.count = self.count.max(at + 1);
        Ok(())
    }

    /// Forgets every network with this name. False if there is none.
    pub fn remove(&mut self, ssid: &[u8]) -> bool {
        let before = self.count;
        self.count = 0;
        for n in 0..before {
            if self.profiles[n].ssid() == ssid { continue; }
            self.profiles[self.count] = self.profiles[n];
            self.count += 1;
        }
        // Their keys do not stay in memory.
        self.profiles[self.count..before].fill(WifiProfile::EMPTY);
        self.count != before
    }
}

impl fmt::Debug for WifiProfileList {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.debug_list().entries(self.profiles()).finish() }
}

fn checksum(header: &[u8], entries: &[u8]) -> [u8; 4] {
    let mut summed = [0; SUMMED + MAX_NETWORKS * ENTRY];
    let (front, back) = summed.split_at_mut(SUMMED);
    front.copy_from_slice(&header[..SUMMED]);
    back[..entries.len()].copy_from_slice(entries);
    crc32_ieee(&summed[..SUMMED + entries.len()]).to_le_bytes()
}

/// A saved network that is in sight, at one of its access points.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Candidate {
    /// Its place in the list.
    pub profile: u8,
    pub priority: u8,
    pub ap: ScanEntry,
}

impl Candidate {
    /// The channel to join it on. At 2.4 GHz an access point is also heard from the channels beside its own,
    /// so the one it names itself counts.
    pub fn freq(&self) -> u16 {
        match (self.ap.band, self.ap.ds_channel) {
            (Band::Ghz2, n @ 1..=13) => 2407 + 5 * u16::from(n),
            (Band::Ghz2, 14) => 2484,
            _ => self.ap.freq,
        }
    }

    fn rank(&self) -> Reverse<(u8, i8)> { Reverse((self.priority, self.ap.rssi)) }
}

/// The best access points of saved networks, the one to try first ahead.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Candidates {
    ranked: [Candidate; Self::MOST],
    count: usize,
}

impl Candidates {
    /// More than a trial has time to try. Of more the worst are left out.
    pub const MOST: usize = 16;

    pub fn as_slice(&self) -> &[Candidate] { &self.ranked[..self.count] }

    /// Takes in what another scan heard.
    pub fn add(&mut self, scan: &[ScanEntry], list: &WifiProfileList) {
        for ap in scan.iter().filter(|ap| ap.has_rsn) {
            for (n, profile) in list.profiles().iter().enumerate().filter(|(_, profile)| profile.ssid() == ap.ssid()) {
                self.insert(Candidate { profile: n as u8, priority: profile.priority, ap: *ap });
            }
        }
    }

    fn insert(&mut self, new: Candidate) {
        if let Some(at) = self.as_slice().iter().position(|known| (known.profile, known.ap.bssid) == (new.profile, new.ap.bssid)) {
            if self.ranked[at].ap.rssi >= new.ap.rssi { return; }
            self.ranked.copy_within(at + 1..self.count, at);
            self.count -= 1;
        }
        let at = self.as_slice().partition_point(|known| known.rank() <= new.rank());
        if at == Self::MOST { return; }
        let kept = self.count.min(Self::MOST - 1);
        self.ranked.copy_within(at..kept, at + 1);
        self.ranked[at] = new;
        self.count = kept + 1;
    }
}

/// The saved networks that `scan` heard with protection: by priority, and then by signal strength.
pub fn select_candidates(scan: &[ScanEntry], list: &WifiProfileList) -> Candidates {
    let mut candidates = Candidates::default();
    candidates.add(scan, list);
    candidates
}
