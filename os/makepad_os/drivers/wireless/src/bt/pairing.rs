//! Paired Bluetooth devices across boots: their keys, identities and names, and the schedule
//! that reconnects them.
//!
//! The OS keeps the list in its Vault at `/secrets/bt/paired.bin`, authenticated and encrypted
//! at rest (`makepad_os_core::store_crypto`): the driver only sees the [`PairingStore`] seam,
//! so link keys never touch plaintext storage. The bytes are this module's codec
//! ([`encode_paired_db`], [`decode_paired_db`]): a header (`MKPBT001`, version, count), fixed
//! [`RECORD_LEN`]-byte records and a trailing CRC-32; a truncated, oversized or corrupted blob
//! is refused whole, never half-read.
//!
//! [`ReconnectQueue`] brings `auto_connect` devices back at boot one at a time: an attempt, then
//! retries after 1 s, 2 s and 4 s, then it stops until the user wakes the machine, so a keyboard
//! that is switched off never stalls boot. A device that pages us first needs no attempt.
#![forbid(unsafe_code)]

use super::hci::BdAddr;
use super::transport::{HciTransport, TransportError};
use super::{BtController, BtUiEvent};
use alloc::boxed::Box;
use alloc::vec::Vec;
use makepad_os_core::abi::crc32_ieee;

pub const PAIRED_DB_MAGIC: [u8; 8] = *b"MKPBT001";
pub const PAIRED_DB_VERSION: u16 = 1;
pub const MAX_PAIRED_DEVICES: usize = 32;
/// Where the OS keeps the encoded list (in the Vault, encrypted at rest).
pub const PAIRED_DB_PATH: &str = "/secrets/bt/paired.bin";
/// addr 6, identity 8, class 3, flags 1, bond 27, name length 1, name 32.
pub const RECORD_LEN: usize = 78;
const HEADER_LEN: usize = 12;
/// Retries after the first reconnect attempt, and the wait before each.
pub const RECONNECT_RETRY_MS: [u32; 3] = [1_000, 2_000, 4_000];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DeviceIdentity {
    pub vendor_source: u16, // 0x0001 = BT SIG (0x004C), 0x0002 = USB IF (0x05AC)
    pub vendor_id: u16,
    pub product_id: u16,
    pub version: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BondTransport {
    BrEdr { link_key: [u8; 16], key_type: u8 },
    Ble { addr_type: u8, ltk: [u8; 16], ediv: u16, rand: u64 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PairedDevice {
    pub addr: BdAddr,
    pub identity: DeviceIdentity,
    pub cod: u32,
    pub bond: BondTransport,
    pub name: [u8; 32],
    pub name_len: u8,
    pub auto_connect: bool,
}

impl PairedDevice {
    pub fn new(addr: BdAddr, bond: BondTransport) -> Self {
        Self { addr, identity: DeviceIdentity::default(), cod: 0, bond, name: [0; 32], name_len: 0, auto_connect: true }
    }

    /// The name, cut to 32 bytes at a character boundary.
    pub fn set_name(&mut self, name: &str) {
        (self.name, self.name_len) = name32(name);
    }

    pub fn name(&self) -> &str {
        name_str(&self.name, self.name_len)
    }

    pub fn is_ble(&self) -> bool {
        matches!(self.bond, BondTransport::Ble { .. })
    }
}

/// A name as a fixed 32-byte field and its length, cut at a character boundary.
pub fn name32(name: &str) -> ([u8; 32], u8) {
    let mut n = name.len().min(32);
    while !name.is_char_boundary(n) {
        n -= 1;
    }
    let mut out = [0; 32];
    out[..n].copy_from_slice(&name.as_bytes()[..n]);
    (out, n as u8)
}

pub fn name_str(name: &[u8; 32], len: u8) -> &str {
    core::str::from_utf8(&name[..usize::from(len.min(32))]).unwrap_or("")
}

pub trait PairingStore {
    /// Reads authenticated/decrypted bytes from Vault (`/secrets/bt/paired.bin`).
    fn load_paired_blob(&self) -> Option<Vec<u8>>;
    /// Encrypts & atomically writes bytes to Vault (`/secrets/bt/paired.bin`).
    fn save_paired_blob(&mut self, bytes: &[u8]) -> Result<(), TransportError>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PairingDbError {
    /// Shorter than its header and CRC, or not as long as its count says.
    Truncated,
    BadMagic,
    BadVersion(u16),
    TooMany(usize),
    BadCrc,
    /// A record with an unknown bond kind or a name longer than 32 bytes.
    BadRecord(usize),
}

fn put16(out: &mut Vec<u8>, v: u16) {
    out.extend_from_slice(&v.to_le_bytes());
}

/// The list as stored; at most [`MAX_PAIRED_DEVICES`] (the first ones) are kept.
pub fn encode_paired_db(devices: &[PairedDevice]) -> Vec<u8> {
    let devices = &devices[..devices.len().min(MAX_PAIRED_DEVICES)];
    let mut out = Vec::with_capacity(HEADER_LEN + devices.len() * RECORD_LEN + 4);
    out.extend_from_slice(&PAIRED_DB_MAGIC);
    put16(&mut out, PAIRED_DB_VERSION);
    put16(&mut out, devices.len() as u16);
    for d in devices {
        out.extend_from_slice(&d.addr);
        for v in [d.identity.vendor_source, d.identity.vendor_id, d.identity.product_id, d.identity.version] {
            put16(&mut out, v);
        }
        out.extend_from_slice(&d.cod.to_le_bytes()[..3]);
        let mut bond = [0u8; 27];
        let kind = match d.bond {
            BondTransport::BrEdr { link_key, key_type } => {
                bond[..16].copy_from_slice(&link_key);
                bond[16] = key_type;
                0
            }
            BondTransport::Ble { addr_type, ltk, ediv, rand } => {
                bond[0] = addr_type;
                bond[1..17].copy_from_slice(&ltk);
                bond[17..19].copy_from_slice(&ediv.to_le_bytes());
                bond[19..27].copy_from_slice(&rand.to_le_bytes());
                1
            }
        };
        out.push(kind | u8::from(d.auto_connect) << 1);
        out.extend_from_slice(&bond);
        out.push(d.name_len.min(32));
        out.extend_from_slice(&d.name);
    }
    let crc = crc32_ieee(&out);
    out.extend_from_slice(&crc.to_le_bytes());
    out
}

pub fn decode_paired_db(b: &[u8]) -> Result<Vec<PairedDevice>, PairingDbError> {
    if b.len() < HEADER_LEN + 4 {
        return Err(PairingDbError::Truncated);
    }
    if b[..8] != PAIRED_DB_MAGIC {
        return Err(PairingDbError::BadMagic);
    }
    let w = |at: usize| u16::from_le_bytes([b[at], b[at + 1]]);
    if w(8) != PAIRED_DB_VERSION {
        return Err(PairingDbError::BadVersion(w(8)));
    }
    let count = usize::from(w(10));
    if count > MAX_PAIRED_DEVICES {
        return Err(PairingDbError::TooMany(count));
    }
    let body = HEADER_LEN + count * RECORD_LEN;
    if b.len() != body + 4 {
        return Err(PairingDbError::Truncated);
    }
    if crc32_ieee(&b[..body]) != u32::from_le_bytes([b[body], b[body + 1], b[body + 2], b[body + 3]]) {
        return Err(PairingDbError::BadCrc);
    }
    let mut devices = Vec::with_capacity(count);
    for (i, r) in b[HEADER_LEN..body].chunks_exact(RECORD_LEN).enumerate() {
        let w = |at: usize| u16::from_le_bytes([r[at], r[at + 1]]);
        let bond = &r[18..45];
        let bond = match r[17] & 1 {
            0 => BondTransport::BrEdr { link_key: bond[..16].try_into().unwrap(), key_type: bond[16] },
            _ => BondTransport::Ble { addr_type: bond[0], ltk: bond[1..17].try_into().unwrap(), ediv: u16::from_le_bytes([bond[17], bond[18]]), rand: u64::from_le_bytes(bond[19..27].try_into().unwrap()) },
        };
        if r[17] & !3 != 0 || r[45] > 32 {
            return Err(PairingDbError::BadRecord(i));
        }
        devices.push(PairedDevice {
            addr: r[..6].try_into().unwrap(),
            identity: DeviceIdentity { vendor_source: w(6), vendor_id: w(8), product_id: w(10), version: w(12) },
            cod: u32::from_le_bytes([r[14], r[15], r[16], 0]),
            bond,
            name_len: r[45],
            name: r[46..78].try_into().unwrap(),
            auto_connect: r[17] & 2 != 0,
        });
    }
    Ok(devices)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Pending {
    addr: BdAddr,
    /// Attempts made so far.
    attempts: u8,
    due_ms: u32,
}

/// Host-initiated reconnects of paired devices: one in flight at a time, bounded backoff.
#[derive(Clone, Debug, Default)]
pub struct ReconnectQueue {
    pending: Vec<Pending>,
    /// Devices that used up their retries, waiting for [`ReconnectQueue::wake`].
    stopped: Vec<BdAddr>,
    in_flight: Option<BdAddr>,
}

/// `a` is at or after `b` on the wrapping millisecond clock.
fn reached(a: u32, b: u32) -> bool {
    a.wrapping_sub(b) < 1 << 31
}

impl ReconnectQueue {
    pub const fn new() -> Self {
        Self { pending: Vec::new(), stopped: Vec::new(), in_flight: None }
    }

    /// Tries `addr` from `now_ms` on (again, with fresh retries, when it was already queued).
    pub fn schedule(&mut self, addr: BdAddr, now_ms: u32) {
        self.forget(addr);
        self.pending.push(Pending { addr, attempts: 0, due_ms: now_ms });
    }

    /// The device to connect now, if none is in flight and one is due; it counts as an attempt.
    pub fn next_due(&mut self, now_ms: u32) -> Option<BdAddr> {
        if self.in_flight.is_some() {
            return None;
        }
        let p = self.pending.iter_mut().find(|p| reached(now_ms, p.due_ms))?;
        p.attempts += 1;
        self.in_flight = Some(p.addr);
        Some(p.addr)
    }

    /// The outcome of the attempt in flight for `addr`: done when connected; otherwise retried
    /// after the next wait, or stopped once the retries are used up.
    pub fn on_result(&mut self, addr: BdAddr, connected: bool, now_ms: u32) {
        if self.in_flight == Some(addr) {
            self.in_flight = None;
        }
        let Some(at) = self.pending.iter().position(|p| p.addr == addr) else { return };
        if connected {
            self.pending.remove(at);
            return;
        }
        let p = &mut self.pending[at];
        match RECONNECT_RETRY_MS.get(usize::from(p.attempts) - 1) {
            Some(wait) => p.due_ms = now_ms.wrapping_add(*wait),
            None => {
                self.pending.remove(at);
                self.stopped.push(addr);
            }
        }
    }

    /// The device connected by itself (it paged us): nothing more to try.
    pub fn connected(&mut self, addr: BdAddr) {
        self.forget(addr);
    }

    /// The user woke the machine: stopped devices get a fresh set of attempts.
    pub fn wake(&mut self, now_ms: u32) {
        for addr in core::mem::take(&mut self.stopped) {
            self.pending.push(Pending { addr, attempts: 0, due_ms: now_ms });
        }
    }

    fn forget(&mut self, addr: BdAddr) {
        self.pending.retain(|p| p.addr != addr);
        self.stopped.retain(|a| *a != addr);
        if self.in_flight == Some(addr) {
            self.in_flight = None;
        }
    }

    pub fn is_idle(&self) -> bool {
        self.pending.is_empty() && self.in_flight.is_none()
    }

    pub fn in_flight(&self) -> Option<BdAddr> {
        self.in_flight
    }
}

/// The controller's paired list: loaded at boot, saved on every change.
impl<T: HciTransport> BtController<T> {
    /// Takes the OS's paired-device store and loads it: keys for reconnects, identities for the
    /// decoders, and a reconnect attempt for each `auto_connect` Classic device. A blob that
    /// does not decode is reported and leaves the list empty; the next pairing overwrites it.
    pub fn load_paired(&mut self, store: Box<dyn PairingStore>) -> Result<usize, PairingDbError> {
        let devices = match store.load_paired_blob() {
            Some(blob) => decode_paired_db(&blob),
            None => Ok(Vec::new()),
        };
        self.store = Some(store);
        let devices = devices?;
        for d in &devices {
            if let BondTransport::BrEdr { link_key, .. } = d.bond {
                self.add_link_key(d.addr, link_key);
                if d.auto_connect {
                    self.reconnect.schedule(d.addr, self.now_ms);
                }
            }
        }
        self.paired = devices;
        Ok(self.paired.len())
    }

    /// Writes the paired list to the store; a refusal is reported to the user, not fatal.
    pub(super) fn save_paired(&mut self) {
        let blob = encode_paired_db(&self.paired);
        if let Some(Err(e)) = self.store.as_mut().map(|s| s.save_paired_blob(&blob)) {
            self.ui.push_back(BtUiEvent::StoreFailed(e));
        }
    }

    pub(super) fn upsert_paired(&mut self, addr: BdAddr, bond: BondTransport) {
        let mut d = self.paired.iter().find(|p| p.addr == addr).copied().unwrap_or(PairedDevice::new(addr, bond));
        d.bond = bond;
        if let Some(found) = self.discovered.iter().find(|f| f.addr == addr) {
            d.identity = found.identity.unwrap_or(d.identity);
            d.cod = if found.cod != 0 { found.cod } else { d.cod };
            if found.name_len > 0 {
                (d.name, d.name_len) = (found.name, found.name_len);
            }
        }
        self.paired.retain(|p| p.addr != addr);
        self.paired.push(d);
        self.save_paired();
    }

    /// The user woke the machine: paired devices that ran out of reconnect attempts try again.
    pub fn user_wake(&mut self) {
        self.reconnect.wake(self.now_ms);
    }

}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairing_db_roundtrip_crc_and_reconnect_backoff() {
        let mut tp = PairedDevice::new([1, 2, 3, 4, 5, 6], BondTransport::BrEdr { link_key: [0x5A; 16], key_type: 4 });
        tp.identity = DeviceIdentity { vendor_source: 1, vendor_id: 0x004C, product_id: 0x0265, version: 0x0160 };
        tp.cod = 0x002580;
        tp.set_name("Magic Trackpad");
        let mut kb = PairedDevice::new([9, 8, 7, 6, 5, 4], BondTransport::Ble { addr_type: 1, ltk: [0xC3; 16], ediv: 0xBEEF, rand: 0x0123_4567_89AB_CDEF });
        kb.auto_connect = false;
        kb.set_name("Clavier sans fil, disposition 日本語"); // byte 32 falls inside 日
        assert_eq!((kb.name_len, kb.name()), (30, "Clavier sans fil, disposition "), "cut at a character boundary");
        let blob = encode_paired_db(&[tp, kb]);
        assert_eq!(blob.len(), 12 + 2 * RECORD_LEN + 4);
        assert_eq!(&blob[..12], b"MKPBT001\x01\x00\x02\x00");
        assert_eq!(decode_paired_db(&blob), Ok(alloc::vec![tp, kb]));
        assert_eq!(decode_paired_db(&encode_paired_db(&[])), Ok(Vec::new()));

        // Every single-bit flip is refused: header checks or the CRC, never a wrong record.
        for bit in 0..blob.len() * 8 {
            let mut bad = blob.clone();
            bad[bit / 8] ^= 1 << (bit % 8);
            assert!(decode_paired_db(&bad).is_err(), "bit {bit}");
        }
        for cut in 0..blob.len() {
            assert!(decode_paired_db(&blob[..cut]).is_err(), "truncated to {cut}");
        }
        let mut many = blob.clone();
        many[10] = 33;
        assert_eq!(decode_paired_db(&many), Err(PairingDbError::TooMany(33)));
        let mut odd_flags = blob.clone();
        odd_flags[12 + 17] |= 0x80;
        let body = odd_flags.len() - 4;
        let crc = crc32_ieee(&odd_flags[..body]).to_le_bytes();
        odd_flags[body..].copy_from_slice(&crc);
        assert_eq!(decode_paired_db(&odd_flags), Err(PairingDbError::BadRecord(0)), "a valid CRC does not make an unknown flag valid");
        assert_eq!(encode_paired_db(&[tp; 40]).len(), 12 + MAX_PAIRED_DEVICES * RECORD_LEN + 4, "never more than 32 stored");

        // Reconnect: one in flight; attempt, then retries 1 s, 2 s, 4 s later; then it stops.
        let (a, b) = (tp.addr, [7; 6]);
        let mut q = ReconnectQueue::new();
        q.schedule(a, 0);
        q.schedule(b, 0);
        assert_eq!(q.next_due(0), Some(a));
        assert_eq!(q.next_due(0), None, "one at a time");
        let mut tries = alloc::vec![0u32];
        let mut now = 0;
        q.on_result(a, false, now);
        assert_eq!(q.next_due(now), Some(b), "the other device's turn while a waits");
        q.on_result(b, true, now);
        loop {
            match q.next_due(now) {
                Some(x) => {
                    assert_eq!(x, a);
                    tries.push(now);
                    q.on_result(a, false, now);
                }
                None if q.is_idle() => break,
                None => now += 250,
            }
        }
        assert_eq!(tries, [0, 1_000, 3_000, 7_000], "one attempt and three retries with doubling waits");
        assert_eq!(q.next_due(now + 60_000), None, "stopped: boot is never held up");
        q.wake(100_000);
        assert_eq!(q.next_due(100_000), Some(a), "a user wake starts over");
        q.connected(a);
        assert!(q.is_idle() && q.in_flight().is_none(), "a device that paged us is done");
        q.schedule(a, u32::MAX - 10);
        assert_eq!(q.next_due(u32::MAX - 20), None);
        q.next_due(5).unwrap();
        q.on_result(a, false, 5);
        assert_eq!(q.next_due(1_004), None, "the wait spans the clock's wrap");
        assert_eq!(q.next_due(1_005), Some(a));
    }
}
