//! Paired Bluetooth devices across boots: their keys, identities and names, and the schedule
//! that reconnects them.
//!
//! The OS keeps pre-unlock boot pairings at `/etc/bt/paired.bin` (matching `/etc/fleet/` so
//! Bluetooth keyboards and trackpads reconnect before user vault unlock, with read fallback to
//! `/secrets/bt/paired.bin`). The driver only sees the [`PairingStore`] seam. The bytes are this
//! module's codec ([`encode_paired_db`], [`decode_paired_db`]): a header (`MKPBT001`, version,
//! count), fixed [`RECORD_LEN`]-byte records and a trailing CRC-32; a truncated, oversized or
//! corrupted blob is refused whole, never half-read.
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
use makepad_os_core::{abi::crc32_ieee, hal::HalError, store::{BlockDevice, Store}};

pub const PAIRED_DB_MAGIC: [u8; 8] = *b"MKPBT001";
pub const PAIRED_DB_VERSION: u16 = 1;
pub const MAX_PAIRED_DEVICES: usize = 32;
/// Where the OS keeps the encoded paired-device list so Bluetooth reconnects before vault unlock.
pub const PAIRED_DB_PATH: &str = "/etc/bt/paired.bin";
/// Legacy vault path checked as a read fallback when `/etc/bt/paired.bin` is absent.
pub const LEGACY_VAULT_PAIRED_DB_PATH: &str = "/secrets/bt/paired.bin";
pub const BT_BD_ADDR_PATH: &[u8] = b"/etc/bt/bd_addr";
pub const LEGACY_BT_BD_ADDR_PATH: &[u8] = b"/secrets/bt/bd_addr";
/// addr 6, identity 8, class 3, flags 1, bond 27, name length 1, name 32.
pub const RECORD_LEN: usize = 78;
const HEADER_LEN: usize = 12;

/// Stages the target's paired devices and controller address into `incoming`, the full
/// replacement of its store (for `makepad_os_core::store_update::preserve_device_state`),
/// and returns how many bonds it kept. A supplied database (including an intentionally
/// empty one) wins, and so does a supplied address. A database the target emptied on
/// purpose travels too. Never combine an incoming controller address with a different
/// controller's keys. A database the codec refuses, or an address that is not 6 bytes,
/// refuses the replacement.
pub fn stage_bonds(current: &mut Store<'_, impl BlockDevice>, incoming: &mut Store<'_, impl BlockDevice>) -> Result<usize, HalError> {
    let keys = [PAIRED_DB_PATH.as_bytes(), LEGACY_VAULT_PAIRED_DB_PATH.as_bytes()];
    let addr_keys = [BT_BD_ADDR_PATH, LEGACY_BT_BD_ADDR_PATH];
    for key in keys {
        if incoming.stat_kv(key)?.is_some() { return Ok(0); }
    }
    let mut read = |paths: [&[u8]; 2], out: &mut [u8]| -> Result<Option<usize>, HalError> {
        for path in paths {
            match current.get_kv(path, out) {
                Ok(n) => return Ok(Some(n)),
                Err(HalError::NotFound) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(None)
    };
    let mut buf = [0; HEADER_LEN + RECORD_LEN * MAX_PAIRED_DEVICES + 4];
    let db = read(keys, &mut buf)?;
    let count = match db {
        Some(n) => decode_paired_db(&buf[..n]).map_err(|_| HalError::Corrupt)?.len(),
        None => 0,
    };
    let mut addr = [0; 6];
    let addr = match read(addr_keys, &mut addr)? {
        None => None,
        Some(6) => Some(addr),
        Some(_) => return Err(HalError::Corrupt),
    };
    let mut supplied = false;
    for key in addr_keys {
        if incoming.stat_kv(key)?.is_none() { continue; }
        supplied = true;
        // Carried bonds belong to the current controller: a supplied address must be its own.
        let mut theirs = [0; 6];
        if count != 0 && (addr.is_none() || incoming.get_kv(key, &mut theirs)? != 6 || Some(theirs) != addr) {
            return Err(HalError::InvalidArg);
        }
        break;
    }
    if let (Some(addr), false) = (addr, supplied) { incoming.stage_put_kv(BT_BD_ADDR_PATH, &addr)?; }
    if let Some(n) = db { incoming.stage_put_kv(keys[0], &buf[..n])?; }
    Ok(count)
}

/// Checks a value restored into the store from outside, such as pairings exported from
/// macOS: `None` unless `key` is the paired-device database or the controller address,
/// else whether the value is a database [`decode_paired_db`] accepts or a 6-byte address.
pub fn check_restored_key(key: &[u8], value: &[u8]) -> Option<Result<(), &'static str>> {
    if key == PAIRED_DB_PATH.as_bytes() {
        Some(decode_paired_db(value).map(|_| ()).map_err(|_| "not a valid MKPBT001 paired-device database"))
    } else if key == BT_BD_ADDR_PATH {
        Some(if value.len() == 6 { Ok(()) } else { Err("a controller address is exactly 6 bytes") })
    } else {
        None
    }
}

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

/// A peer explicitly selected for pairing. Text uses the address printed on the device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HidPairRequest {
    Classic(BdAddr),
    Le { addr: BdAddr, random: bool },
}

impl HidPairRequest {
    pub fn parse(bytes: &[u8]) -> Option<Self> {
        let mut words = core::str::from_utf8(bytes).ok()?.split_ascii_whitespace();
        let kind = words.next()?;
        let mut octets = words.next()?.split(':');
        let mut addr = [0; 6];
        for byte in addr.iter_mut().rev() {
            let hex = octets.next()?;
            if hex.len() != 2 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) { return None; }
            *byte = u8::from_str_radix(hex, 16).ok()?;
        }
        if words.next().is_some() || octets.next().is_some() { return None; }
        match kind {
            "classic" => Some(Self::Classic(addr)),
            "le-public" | "le-random" => Some(Self::Le { addr, random: kind == "le-random" }),
            _ => None,
        }
    }

    pub fn address(self) -> BdAddr {
        match self { Self::Classic(addr) | Self::Le { addr, .. } => addr }
    }
}

pub trait PairingStore {
    /// Reads the encoded paired-device blob (`/etc/bt/paired.bin`, fallback `/secrets/bt/paired.bin`).
    fn load_paired_blob(&self) -> Result<Option<Vec<u8>>, PairingDbError>;
    /// Atomically writes the encoded paired-device blob (`/etc/bt/paired.bin`).
    fn save_paired_blob(&mut self, bytes: &[u8]) -> Result<(), TransportError>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PairingDbError {
    ReadFailed,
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
        self.next_due_if(now_ms, |_| true)
    }

    /// Leave deferred devices queued without consuming an attempt or delaying other devices.
    pub(super) fn next_due_if(&mut self, now_ms: u32, eligible: impl Fn(BdAddr) -> bool) -> Option<BdAddr> {
        if self.in_flight.is_some() {
            return None;
        }
        let p = self.pending.iter_mut().find(|p| reached(now_ms, p.due_ms) && eligible(p.addr))?;
        p.attempts += 1;
        self.in_flight = Some(p.addr);
        Some(p.addr)
    }

    /// The outcome of the attempt in flight for `addr`: done when connected; otherwise retried
    /// after the next wait, or stopped once the retries are used up.
    pub fn on_result(&mut self, addr: BdAddr, connected: bool, now_ms: u32) {
        if self.in_flight == Some(addr) {
            self.in_flight = None;
        } else if !connected {
            return; // A manual page failed. The queued automatic attempt has not run.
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
    /// decoders, and a reconnect attempt for each auto-connect device. Only adopt
    /// a readable store so a new pairing cannot overwrite an unreadable database.
    pub fn load_paired(&mut self, store: Box<dyn PairingStore>) -> Result<usize, PairingDbError> {
        let devices = match store.load_paired_blob()? {
            Some(blob) => decode_paired_db(&blob),
            None => Ok(Vec::new()),
        };
        let devices = devices?;
        self.store = Some(store);
        for d in &devices {
            match d.bond {
                BondTransport::BrEdr { link_key, .. } => {
                    self.add_link_key(d.addr, link_key);
                    if d.auto_connect {
                        self.reconnect.schedule(d.addr, self.now_ms);
                    }
                }
                BondTransport::Ble { .. } => {
                    if d.auto_connect {
                        self.le_reconnect.schedule(d.addr, self.now_ms);
                    }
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
        self.le_reconnect.wake(self.now_ms);
    }

}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selected_hid_address_uses_controller_octet_order() {
        let addr = [0xab, 0x89, 0x67, 0x45, 0x23, 0x01];
        assert_eq!(HidPairRequest::parse(b"classic 01:23:45:67:89:ab"), Some(HidPairRequest::Classic(addr)));
        assert_eq!(HidPairRequest::parse(b"le-random 01:23:45:67:89:ab\n"), Some(HidPairRequest::Le { addr, random: true }));
        assert_eq!(HidPairRequest::parse(b"le-public 01:23:45:67:89:ab"), Some(HidPairRequest::Le { addr, random: false }));
        for bad in [&b"classic 11:22"[..], b"le 01:23:45:67:89:ab", b"classic 01:23:45:67:89:ab:cd"] {
            assert_eq!(HidPairRequest::parse(bad), None);
        }
    }

    use makepad_os_core::store::{workspace_len, STORE_BLOCK_SIZE};
    use makepad_os_core::store_update::{preserve_device_state, Preserved};

    /// A formatted store image and the workspace to mount it.
    fn store(blocks: usize) -> (Vec<u8>, Vec<u8>) {
        let mut bytes = alloc::vec![0; blocks * STORE_BLOCK_SIZE];
        let mut ws = alloc::vec![0; workspace_len(blocks as u64)];
        Store::format(&mut bytes[..], &mut ws).unwrap();
        (bytes, ws)
    }

    fn get(store: &mut Store<'_, &mut [u8]>, key: &[u8]) -> Vec<u8> {
        let mut out = alloc::vec![0; store.stat_kv(key).unwrap().unwrap().byte_len as usize];
        assert_eq!(store.get_kv(key, &mut out), Ok(out.len()));
        out
    }

    #[test]
    fn replacement_store_preserves_only_valid_target_bonds() {
        let (mut disk, mut ws) = store(64);
        let (mut image, mut scratch) = store(64);
        let mut current = Store::mount(&mut disk[..], &mut ws).unwrap();
        let blank = image.clone();
        assert_eq!(preserve_device_state(&mut current, &mut image, stage_bonds), Ok(Preserved::default()));
        assert_eq!(image, blank);
        let peer = PairedDevice::new([1, 2, 3, 4, 5, 6], BondTransport::BrEdr { link_key: [7; 16], key_type: 4 });
        let blob = encode_paired_db(&[peer]);
        current.put_kv(LEGACY_VAULT_PAIRED_DB_PATH.as_bytes(), &blob).unwrap();
        current.put_kv(BT_BD_ADDR_PATH, &[8; 6]).unwrap();
        let one = Ok(Preserved { bonds: 1, keys: 0 });
        assert_eq!(preserve_device_state(&mut current, &mut image, stage_bonds), one);
        {
            let mut updated = Store::mount(&mut image[..], &mut scratch).unwrap();
            assert_eq!(get(&mut updated, PAIRED_DB_PATH.as_bytes()), blob);
            assert_eq!(get(&mut updated, BT_BD_ADDR_PATH), [8; 6]);
            updated.put_kv(PAIRED_DB_PATH.as_bytes(), &encode_paired_db(&[])).unwrap();
        }
        let supplied = image.clone();
        assert_eq!(preserve_device_state(&mut current, &mut image, stage_bonds), Ok(Preserved::default()));
        assert_eq!(image, supplied);
        // The image names another controller: its address and these bonds never mix.
        image.copy_from_slice(&blank);
        Store::mount(&mut image[..], &mut scratch).unwrap().put_kv(LEGACY_BT_BD_ADDR_PATH, &[9; 6]).unwrap();
        assert_eq!(preserve_device_state(&mut current, &mut image, stage_bonds), Err(HalError::InvalidArg));
        Store::mount(&mut image[..], &mut scratch).unwrap().put_kv(LEGACY_BT_BD_ADDR_PATH, &[8; 6]).unwrap();
        assert_eq!(preserve_device_state(&mut current, &mut image, stage_bonds), one);
        {
            let mut updated = Store::mount(&mut image[..], &mut scratch).unwrap();
            assert_eq!(get(&mut updated, PAIRED_DB_PATH.as_bytes()), blob);
            assert_eq!(updated.stat_kv(BT_BD_ADDR_PATH), Ok(None), "the supplied address stays the image's");
        }
        current.put_kv(PAIRED_DB_PATH.as_bytes(), b"broken").unwrap();
        image.copy_from_slice(&blank);
        assert_eq!(preserve_device_state(&mut current, &mut image, stage_bonds), Err(HalError::Corrupt));
        assert_eq!(image, blank);
    }

    #[test]
    fn an_emptied_database_and_a_lone_address_travel_unless_the_image_brings_bonds() {
        let (mut disk, mut ws) = store(64);
        let (mut image, mut scratch) = store(64);
        let mut current = Store::mount(&mut disk[..], &mut ws).unwrap();
        let blank = image.clone();
        current.put_kv(BT_BD_ADDR_PATH, &[8; 6]).unwrap();
        assert_eq!(preserve_device_state(&mut current, &mut image, stage_bonds), Ok(Preserved::default()));
        {
            let mut updated = Store::mount(&mut image[..], &mut scratch).unwrap();
            assert_eq!(get(&mut updated, BT_BD_ADDR_PATH), [8; 6]);
            assert_eq!(updated.stat_kv(PAIRED_DB_PATH.as_bytes()), Ok(None));
        }
        // An installer cache must not bring back devices the user removed.
        let empty = encode_paired_db(&[]);
        current.put_kv(PAIRED_DB_PATH.as_bytes(), &empty).unwrap();
        image.copy_from_slice(&blank);
        assert_eq!(preserve_device_state(&mut current, &mut image, stage_bonds), Ok(Preserved::default()));
        assert_eq!(get(&mut Store::mount(&mut image[..], &mut scratch).unwrap(), PAIRED_DB_PATH.as_bytes()), empty);
        let peer = PairedDevice::new([1, 2, 3, 4, 5, 6], BondTransport::Ble { addr_type: 1, ltk: [9; 16], ediv: 3, rand: 4 });
        let theirs = encode_paired_db(&[peer]);
        image.copy_from_slice(&blank);
        Store::mount(&mut image[..], &mut scratch).unwrap().put_kv(LEGACY_VAULT_PAIRED_DB_PATH.as_bytes(), &theirs).unwrap();
        assert_eq!(preserve_device_state(&mut current, &mut image, stage_bonds), Ok(Preserved::default()));
        {
            let mut updated = Store::mount(&mut image[..], &mut scratch).unwrap();
            assert_eq!(get(&mut updated, LEGACY_VAULT_PAIRED_DB_PATH.as_bytes()), theirs);
            for key in [PAIRED_DB_PATH.as_bytes(), BT_BD_ADDR_PATH] { assert_eq!(updated.stat_kv(key), Ok(None)); }
        }
        current.put_kv(BT_BD_ADDR_PATH, &[8; 5]).unwrap();
        image.copy_from_slice(&blank);
        assert_eq!(preserve_device_state(&mut current, &mut image, stage_bonds), Err(HalError::Corrupt));
        assert_eq!(image, blank);
    }

    #[test]
    fn bonds_firmware_and_fleet_identity_survive_a_full_store_flash() {
        let (mut disk, mut ws) = store(256);
        let (mut image, mut scratch) = store(256);
        let mut current = Store::mount(&mut disk[..], &mut ws).unwrap();
        let keyboard = PairedDevice::new([1, 2, 3, 4, 5, 6], BondTransport::BrEdr { link_key: [7; 16], key_type: 4 });
        let mouse = PairedDevice::new([6, 5, 4, 3, 2, 1], BondTransport::Ble { addr_type: 1, ltk: [9; 16], ediv: 3, rand: 4 });
        let bonds = encode_paired_db(&[keyboard, mouse]);
        let firmware: Vec<u8> = (0..300_000u32).map(|i| (i * 7) as u8).collect();
        let device: [(&[u8], &[u8]); 10] = [
            (PAIRED_DB_PATH.as_bytes(), &bonds), (BT_BD_ADDR_PATH, &[8; 6]),
            (b"/firmware/brcm/brcmbt4388c2-sakhalin-amkor.bin", &firmware), (b"/firmware/brcm/brcmbt4388c2-sakhalin.ptb", b"ptb"),
            (b"/firmware/brcm/SHA256SUMS", b"sums"), (b"/etc/fleet/root.pub", b"root"), (b"/etc/fleet/id.key", b"key"),
            (b"/etc/fleet/id.cred", b"cred"), (b"/etc/hostname", b"test-node\n"), (b"/etc/desk-link.conf", b"enabled = on\n"),
        ];
        for (key, value) in device { current.stage_put_kv(key, value).unwrap(); }
        current.commit().unwrap();
        Store::mount(&mut image[..], &mut scratch).unwrap().put_kv(b"/sys/makepad-jit.elf", b"new jit").unwrap();
        let kept = preserve_device_state(&mut current, &mut image, stage_bonds);
        assert_eq!(kept, Ok(Preserved { bonds: 2, keys: device.len() - 2 }));
        {
            let mut flashed = Store::mount(&mut image[..], &mut scratch).unwrap();
            for (key, value) in device { assert_eq!(get(&mut flashed, key), value); }
            assert_eq!(get(&mut flashed, b"/sys/makepad-jit.elf"), b"new jit");
        }
        // That image now supplies every key: flashing it again changes nothing.
        let carried = image.clone();
        assert_eq!(preserve_device_state(&mut current, &mut image, stage_bonds), Ok(Preserved::default()));
        assert_eq!(image, carried);
    }

    #[test]
    fn restored_bluetooth_keys_must_decode() {
        let peer = PairedDevice::new([1, 2, 3, 4, 5, 6], BondTransport::BrEdr { link_key: [7; 16], key_type: 4 });
        let blob = encode_paired_db(&[peer]);
        for good in [&blob[..], &encode_paired_db(&[])[..]] {
            assert_eq!(check_restored_key(PAIRED_DB_PATH.as_bytes(), good), Some(Ok(())));
        }
        for bad in [&blob[1..], &blob[..blob.len() - 1], b"MKPBT001"] {
            assert!(matches!(check_restored_key(PAIRED_DB_PATH.as_bytes(), bad), Some(Err(_))));
        }
        assert_eq!(check_restored_key(BT_BD_ADDR_PATH, &[8; 6]), Some(Ok(())));
        for bad in [&[8; 5][..], &[8; 7], b""] {
            assert!(matches!(check_restored_key(BT_BD_ADDR_PATH, bad), Some(Err(_))));
        }
        for other in [LEGACY_VAULT_PAIRED_DB_PATH.as_bytes(), LEGACY_BT_BD_ADDR_PATH, b"/firmware/brcm/a.bin", b"/etc/fleet/id.key"] {
            assert_eq!(check_restored_key(other, &blob), None);
        }
    }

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
