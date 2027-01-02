#![forbid(unsafe_code)]
//! Framed over-the-air push protocol, the same over a UART, Ethernet or USB CDC:
//! a 120-byte `OtaHeader` (CRC-32 protected, carrying the payload's SHA-256), the payload, and a
//! 24-byte `OtaAck` back. The parser is a zero-allocation state machine that resynchronises on
//! the magic, so line noise before a frame is harmless.

use crate::abi::crc32_ieee;
pub use crate::abi::{OTA_ACK_MAGIC, OTA_CHUNK_MAGIC, OTA_MAGIC};

// ---------------------------------------------------------------------------------------------
// SHA-256 (FIPS 180-4), streaming
// ---------------------------------------------------------------------------------------------

const K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be,
    0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa,
    0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85,
    0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3,
    0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f,
    0x682e6ff3, 0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

#[derive(Clone)]
pub struct Sha256 {
    state: [u32; 8],
    block: [u8; 64],
    block_len: usize,
    total_len: u64,
}

impl Sha256 {
    pub const fn new() -> Self {
        Self {
            state: [0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19],
            block: [0; 64],
            block_len: 0,
            total_len: 0,
        }
    }

    fn compress<const SECRET: bool>(state: &mut [u32; 8], block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for (i, chunk) in block.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let t1 = h.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (s, v) in state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *s = s.wrapping_add(v);
        }
        if SECRET {
            crate::aead::wipe_words(&mut w);
        }
    }

    pub fn update(&mut self, data: &[u8]) {
        self.update_inner::<false>(data);
    }

    fn update_inner<const SECRET: bool>(&mut self, mut data: &[u8]) {
        self.total_len += data.len() as u64;
        if self.block_len > 0 {
            let take = (64 - self.block_len).min(data.len());
            self.block[self.block_len..self.block_len + take].copy_from_slice(&data[..take]);
            self.block_len += take;
            data = &data[take..];
            if self.block_len < 64 {
                return;
            }
            Self::compress::<SECRET>(&mut self.state, &self.block);
            self.block_len = 0;
        }
        let (chunks, rest) = data.as_chunks::<64>();
        for block in chunks {
            Self::compress::<SECRET>(&mut self.state, block);
        }
        self.block[..rest.len()].copy_from_slice(rest);
        self.block_len = rest.len();
    }

    pub fn finalize(mut self) -> [u8; 32] {
        self.finalize_inner::<false>()
    }

    fn finalize_inner<const SECRET: bool>(&mut self) -> [u8; 32] {
        let bit_len = self.total_len * 8;
        let mut pad = [0u8; 72];
        pad[0] = 0x80;
        let pad_len = if self.block_len < 56 { 56 - self.block_len } else { 120 - self.block_len };
        pad[pad_len..pad_len + 8].copy_from_slice(&bit_len.to_be_bytes());
        self.update_inner::<SECRET>(&pad[..pad_len + 8]);
        let mut out = [0u8; 32];
        for (i, s) in self.state.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&s.to_be_bytes());
        }
        out
    }

    /// Hash secret material in place so the partial block, schedule and
    /// chaining state can be cleared without slowing down bulk image hashing.
    pub(crate) fn digest_secret(parts: &[&[u8]]) -> [u8; 32] {
        let mut h = Self::new();
        for part in parts {
            h.update_inner::<true>(part);
        }
        let out = h.finalize_inner::<true>();
        crate::aead::wipe_bytes(&mut h.block);
        crate::aead::wipe_words(&mut h.state);
        out
    }

    pub fn digest(data: &[u8]) -> [u8; 32] {
        let mut h = Self::new();
        h.update(data);
        h.finalize()
    }
}

impl Default for Sha256 {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------------------------------------
// Wire format
// ---------------------------------------------------------------------------------------------

pub const OTA_VERSION: u16 = 1;
pub const OTA_FLAG_SIGNED: u16 = 1 << 0;
pub const OTA_FLAG_EXPECT_ACK: u16 = 1 << 1;
pub const OTA_FLAG_DRY_RUN: u16 = 1 << 2;
pub const OTA_HEADER_LEN: usize = 120;
/// A UDP challenge request and the prefix of its reply, followed by a fresh 32-byte nonce.
pub const OTA_CHALLENGE: &[u8; 4] = b"MKPQ";

/// Bind the existing HMAC profile to one request. The responder rotates its nonce only
/// after authenticating the whole message, before any side effects. Retries of individual
/// chunks do not consume it. A new boot starts with a new random nonce.
pub fn challenge_key(key: &[u8; 32], nonce: &[u8; 32]) -> [u8; 32] {
    let mut message = [0; 36];
    message[..4].copy_from_slice(OTA_CHALLENGE);
    message[4..].copy_from_slice(nonce);
    crate::arm64::hmac_sha256(key, &message)
}

pub struct Maintenance {
    key: [u8; 32],
    nonce: [u8; 32],
}

impl Maintenance {
    pub fn new(key: [u8; 32], nonce: [u8; 32]) -> Self {
        Self { key, nonce }
    }

    pub fn challenge(&self) -> [u8; 36] {
        let mut reply = [0; 36];
        reply[..4].copy_from_slice(OTA_CHALLENGE);
        reply[4..].copy_from_slice(&self.nonce);
        reply
    }

    pub fn check(&self, header: &OtaHeader) -> Result<(), OtaStatus> {
        if header.flags & OTA_FLAG_SIGNED == 0 {
            return Err(OtaStatus::BadSignature);
        }
        crate::arm64::authorize_ota_header(Some(&challenge_key(&self.key, &self.nonce)), header)
    }

    /// Call after verify_frame, once per complete command.
    pub fn accept(&mut self, header: &OtaHeader) -> Result<(), OtaStatus> {
        self.check(header)?;
        self.nonce = crate::arm64::hmac_sha256(&self.key, &self.nonce);
        Ok(())
    }
}
pub const OTA_ACK_LEN: usize = 24;

#[repr(u16)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PushKind {
    Ping = 1,
    KernelKexec = 2,
    KernelSlotStage = 3,
    JitSourcePatch = 4,
    SnapshotFb = 5,
    Reboot = 6,
    /// Promotes the booted A/B slot. The only way `BootSlotConfig::confirm_boot_healthy` is
    /// ever reached: a kernel that cannot receive this cannot bless itself.
    CommitSlot = 7,
    /// Asks for the crash-log ring: the answer is an ack whose `detail` is the text length,
    /// followed by the text in `MKPU` chunks.
    ReadPstore = 8,
    /// A little-endian u32 key length, a UTF-8 store key and the value bytes.
    StorePut = 9,
    /// An empty payload selects the default JIT image. Otherwise the payload is a UTF-8 key.
    StartJit = 10,
    RebootStock = 11,
    /// Authenticated empty request. Flush removal of /cache/ before accepting a new pack.
    CacheClear = 12,
    /// Authenticated empty request. Flush removal of the `/src` edits and deletion marks under
    /// `store::OVERLAY_SOURCE_PREFIXES`; caches, user files, secrets and system records stay.
    ClearOverlaySrc = 13,
    /// Asks the resident image's edit service about its app (`ota_patch::AppControl`), over the
    /// source patches' queue and with their answer.
    AppControl = 14,
    /// Reads a recorded startup cohort, or their listing (`split_store_read`), and no other store
    /// key. Answered like `ReadPstore`: the ack's `detail` is the length of the bytes after it.
    StoreRead = 15,
    /// Synchronous binary RPC for bare-metal probes and EL2 hypervisor watchpoint/trace control.
    ProbeRpc = 0x20,
    /// Single-stream SHA-256-verified bulk upload into EL2's guest DRAM arena.
    GuestBlob = 0x21,
    /// Replace the verified MakepadOS-Store partition over USB, then reboot.
    FlashStore = 0x22,
    /// Refresh only the system pack, runtime and inactive boot slot on a mounted store.
    RefreshSystem = 0x23,
}

pub use makepad_os_abi::ota::REBOOT_STOCK_PAYLOAD;

impl PushKind {
    /// An authenticated reboot may use a hardware reset when selecting or preparing
    /// its slot image runs out of memory. A direct kexec must report the failure.
    pub fn kexec_or_reset<T>(self, step: Result<T, OtaStatus>) -> Result<Option<T>, OtaStatus> {
        match (self, step) {
            (Self::Reboot, Err(OtaStatus::OutOfMemory)) => Ok(None),
            (_, result) => result.map(Some),
        }
    }

    pub const fn from_u16(v: u16) -> Option<Self> {
        Some(match v {
            1 => Self::Ping,
            2 => Self::KernelKexec,
            3 => Self::KernelSlotStage,
            4 => Self::JitSourcePatch,
            5 => Self::SnapshotFb,
            6 => Self::Reboot,
            7 => Self::CommitSlot,
            8 => Self::ReadPstore,
            9 => Self::StorePut,
            10 => Self::StartJit,
            11 => Self::RebootStock,
            12 => Self::CacheClear,
            13 => Self::ClearOverlaySrc,
            14 => Self::AppControl,
            15 => Self::StoreRead,
            0x20 => Self::ProbeRpc,
            0x21 => Self::GuestBlob,
            0x22 => Self::FlashStore,
            0x23 => Self::RefreshSystem,
            _ => return None,
        })
    }
}

#[repr(u16)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OtaStatus {
    Ok = 0,
    BadMagicOrVersion = 1,
    BadHeaderCrc = 2,
    BadDigest = 3,
    BadSignature = 4,
    PayloadTooLarge = 5,
    BadElf = 6,
    UnsupportedKind = 7,
    OutOfMemory = 8,
    InternalError = 9,
    /// Not a verdict on a frame: one `MKPU` chunk arrived, `detail` bytes of the stream are in.
    ChunkAck = 10,
    /// The frame is intact, and its payload is not what its kind takes.
    BadPayload = 11,
    Protected = 12,
    Stale = 13,
    /// Selector durability is unknown. Remount before another publication.
    Indeterminate = 14,
    /// A source patch that does not compile: the running app and the stored sources stay as
    /// they were. The answer's text has the compiler's diagnostics.
    Refused = 15,
    /// A source patch that compiles, kept for the app's next launch: the running app cannot take
    /// it live, or is not running. The answer's text says which.
    Saved = 16,
}

impl OtaStatus {
    pub const fn from_u16(v: u16) -> Self {
        match v {
            0 => Self::Ok,
            1 => Self::BadMagicOrVersion,
            2 => Self::BadHeaderCrc,
            3 => Self::BadDigest,
            4 => Self::BadSignature,
            5 => Self::PayloadTooLarge,
            6 => Self::BadElf,
            7 => Self::UnsupportedKind,
            8 => Self::OutOfMemory,
            10 => Self::ChunkAck,
            11 => Self::BadPayload,
            12 => Self::Protected,
            13 => Self::Stale,
            14 => Self::Indeterminate,
            15 => Self::Refused,
            16 => Self::Saved,
            _ => Self::InternalError,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OtaHeader {
    pub magic: [u8; 4],      // 0..4    "MKPO"
    pub version: u16,        // 4..6    1
    pub kind: u16,           // 6..8    PushKind
    pub flags: u16,          // 8..10   OTA_FLAG_*
    pub target_slot: u8,     // 10      0=A, 1=B
    pub pending_tries: u8,   // 11      trial boot count
    pub seq: u32,            // 12..16  sequence id
    pub payload_len: u32,    // 16..20  payload bytes following the header
    pub header_crc32: u32,   // 20..24  CRC-32 over the 120-byte header with this field = 0
    pub sha256: [u8; 32],    // 24..56  SHA-256 of the payload
    pub signature: [u8; 64], // 56..120 Ed25519 signature over header[0..56] (0 when unsigned)
}
const _: () = assert!(core::mem::size_of::<OtaHeader>() == OTA_HEADER_LEN);

impl OtaHeader {
    /// An unsigned header for `payload`, CRC already in place.
    pub fn for_payload(kind: PushKind, flags: u16, seq: u32, payload: &[u8]) -> Self {
        let mut h = Self {
            magic: OTA_MAGIC,
            version: OTA_VERSION,
            kind: kind as u16,
            flags,
            target_slot: 0,
            pending_tries: 0,
            seq,
            payload_len: payload.len() as u32,
            header_crc32: 0,
            sha256: Sha256::digest(payload),
            signature: [0; 64],
        };
        h.header_crc32 = h.compute_crc32();
        h
    }

    pub fn to_bytes(&self) -> [u8; OTA_HEADER_LEN] {
        let mut b = [0u8; OTA_HEADER_LEN];
        b[0..4].copy_from_slice(&self.magic);
        b[4..6].copy_from_slice(&self.version.to_le_bytes());
        b[6..8].copy_from_slice(&self.kind.to_le_bytes());
        b[8..10].copy_from_slice(&self.flags.to_le_bytes());
        b[10] = self.target_slot;
        b[11] = self.pending_tries;
        b[12..16].copy_from_slice(&self.seq.to_le_bytes());
        b[16..20].copy_from_slice(&self.payload_len.to_le_bytes());
        b[20..24].copy_from_slice(&self.header_crc32.to_le_bytes());
        b[24..56].copy_from_slice(&self.sha256);
        b[56..120].copy_from_slice(&self.signature);
        b
    }

    pub fn from_bytes(b: &[u8; OTA_HEADER_LEN]) -> Self {
        let mut sha256 = [0u8; 32];
        let mut signature = [0u8; 64];
        sha256.copy_from_slice(&b[24..56]);
        signature.copy_from_slice(&b[56..120]);
        Self {
            magic: [b[0], b[1], b[2], b[3]],
            version: u16::from_le_bytes([b[4], b[5]]),
            kind: u16::from_le_bytes([b[6], b[7]]),
            flags: u16::from_le_bytes([b[8], b[9]]),
            target_slot: b[10],
            pending_tries: b[11],
            seq: u32::from_le_bytes([b[12], b[13], b[14], b[15]]),
            payload_len: u32::from_le_bytes([b[16], b[17], b[18], b[19]]),
            header_crc32: u32::from_le_bytes([b[20], b[21], b[22], b[23]]),
            sha256,
            signature,
        }
    }

    pub fn compute_crc32(&self) -> u32 {
        let mut b = self.to_bytes();
        b[20..24].fill(0);
        crc32_ieee(&b)
    }

    pub fn push_kind(&self) -> Option<PushKind> {
        PushKind::from_u16(self.kind)
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OtaAck {
    pub magic: [u8; 4],  // 0..4   "MKPA"
    pub version: u16,    // 4..6   1
    pub status: u16,     // 6..8   OtaStatus
    pub seq: u32,        // 8..12
    pub boot_epoch: u32, // 12..16
    pub detail: u32,     // 16..20
    pub crc32: u32,      // 20..24 CRC-32 over bytes [0..20]
}
const _: () = assert!(core::mem::size_of::<OtaAck>() == OTA_ACK_LEN);

impl OtaAck {
    pub fn new(status: OtaStatus, seq: u32, boot_epoch: u32, detail: u32) -> Self {
        let mut ack = Self { magic: OTA_ACK_MAGIC, version: OTA_VERSION, status: status as u16, seq, boot_epoch, detail, crc32: 0 };
        ack.crc32 = crc32_ieee(&ack.to_bytes()[..20]);
        ack
    }

    pub fn to_bytes(&self) -> [u8; OTA_ACK_LEN] {
        let mut b = [0u8; OTA_ACK_LEN];
        b[0..4].copy_from_slice(&self.magic);
        b[4..6].copy_from_slice(&self.version.to_le_bytes());
        b[6..8].copy_from_slice(&self.status.to_le_bytes());
        b[8..12].copy_from_slice(&self.seq.to_le_bytes());
        b[12..16].copy_from_slice(&self.boot_epoch.to_le_bytes());
        b[16..20].copy_from_slice(&self.detail.to_le_bytes());
        b[20..24].copy_from_slice(&self.crc32.to_le_bytes());
        b
    }

    /// Decodes and checks magic, version and CRC.
    pub fn from_bytes(b: &[u8; OTA_ACK_LEN]) -> Option<Self> {
        let ack = Self {
            magic: [b[0], b[1], b[2], b[3]],
            version: u16::from_le_bytes([b[4], b[5]]),
            status: u16::from_le_bytes([b[6], b[7]]),
            seq: u32::from_le_bytes([b[8], b[9], b[10], b[11]]),
            boot_epoch: u32::from_le_bytes([b[12], b[13], b[14], b[15]]),
            detail: u32::from_le_bytes([b[16], b[17], b[18], b[19]]),
            crc32: u32::from_le_bytes([b[20], b[21], b[22], b[23]]),
        };
        (ack.magic == OTA_ACK_MAGIC && ack.version == OTA_VERSION && ack.crc32 == crc32_ieee(&b[..20])).then_some(ack)
    }
}

/// Check framing and declared size before reserving a reassembly window.
pub fn verify_prefix(frame: &[u8], total: usize) -> Result<OtaHeader, OtaStatus> {
    let Some(head) = frame.first_chunk::<OTA_HEADER_LEN>() else { return Err(OtaStatus::BadMagicOrVersion) };
    let header = OtaHeader::from_bytes(head);
    if header.magic != OTA_MAGIC || header.version != OTA_VERSION {
        return Err(OtaStatus::BadMagicOrVersion);
    }
    if header.header_crc32 != header.compute_crc32() {
        return Err(OtaStatus::BadHeaderCrc);
    }
    if total.checked_sub(OTA_HEADER_LEN) != Some(header.payload_len as usize) {
        return Err(OtaStatus::BadMagicOrVersion);
    }
    Ok(header)
}

/// Validate the complete datagram or reassembled stream including its payload digest.
pub fn verify_frame(frame: &[u8]) -> Result<(OtaHeader, &[u8]), OtaStatus> {
    let header = verify_prefix(frame, frame.len())?;
    let payload = &frame[OTA_HEADER_LEN..];
    if Sha256::digest(payload) != header.sha256 {
        return Err(OtaStatus::BadDigest);
    }
    Ok((header, payload))
}

/// The payload of a `PushKind::JitSourcePatch`: `path_len: u16`, the path, then the source.
/// A `PushKind::AppControl` has the same form: the control's name, then its arguments.
pub fn split_patch_payload(payload: &[u8]) -> Option<(&[u8], &[u8])> {
    let (len, rest) = payload.split_first_chunk::<2>()?;
    let path_len = usize::from(u16::from_le_bytes(*len));
    (path_len != 0 && path_len <= rest.len()).then(|| rest.split_at(path_len))
}

/// The shared resident's key in a request: the one every kernel takes. The device puts the
/// resident where its store keeps it (`self_update::installed_resident_key`).
pub const RESIDENT_WIRE_KEY: &str = "/sys/makepad-jit.elf";
/// Decoded JIT image limit. The stored container and key must still fit a StorePut.
pub const MAX_JIT_IMAGE_BYTES: u64 = 256 << 20;
pub const STORE_PUT_MAX_BYTES: usize = 128 << 20;

pub fn store_key(bytes: &[u8]) -> Option<&str> {
    if bytes.is_empty() || bytes.len() > crate::store::STORE_MAX_KEY_LEN {
        return None;
    }
    core::str::from_utf8(bytes).ok()
}

pub fn split_store_put(payload: &[u8]) -> Option<(&str, &[u8])> {
    let (length, rest) = payload.split_first_chunk::<4>()?;
    let (key, data) = rest.split_at_checked(u32::from_le_bytes(*length) as usize)?;
    Some((store_key(key)?, data))
}

/// Where the device keeps its startup cohorts. As a `StoreRead` key it asks for their listing, a
/// `<name> <byte length>` line each.
pub const STARTUP_COHORT_DIR: &str = "/cache/startup/";
/// The most of a value one `StoreRead` answers.
pub const STORE_READ_MAX_BYTES: usize = 64 << 10;
pub const STORE_READ_MAX_PAYLOAD: usize = 8 + crate::store::STORE_MAX_KEY_LEN;

/// The keys a `StoreRead` may name: the cohort folder, and the files in it. The device names each
/// cohort by a hex digest of its app key.
pub fn is_allowed_store_read_key(key: &str) -> bool {
    let Some(name) = key.strip_prefix(STARTUP_COHORT_DIR) else { return false };
    name.is_empty() || name.strip_suffix(".order").is_some_and(|stem| !stem.is_empty() && stem.bytes().all(|c| c.is_ascii_hexdigit()))
}

/// A `StoreRead`'s payload: the offset and the most bytes wanted (`u32` LE each), then the key. A
/// listing takes no offset.
pub fn store_read_payload<'a>(out: &'a mut [u8; STORE_READ_MAX_PAYLOAD], key: &str, offset: u32, max_len: u32) -> Option<&'a [u8]> {
    store_key(key.as_bytes())?;
    let out = &mut out[..8 + key.len()];
    out[..4].copy_from_slice(&offset.to_le_bytes());
    out[4..8].copy_from_slice(&max_len.to_le_bytes());
    out[8..].copy_from_slice(key.as_bytes());
    Some(out)
}

/// The key, offset and length of a `StoreRead`. The caller checks the key with
/// `is_allowed_store_read_key`.
pub fn split_store_read(payload: &[u8]) -> Option<(&str, u32, u32)> {
    let (offset, rest) = payload.split_first_chunk::<4>()?;
    let (max_len, key) = rest.split_first_chunk::<4>()?;
    Some((store_key(key)?, u32::from_le_bytes(*offset), u32::from_le_bytes(*max_len)))
}

pub use makepad_os_abi::ota::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParseStep {
    NeedMore,
    HeaderReady(OtaHeader),
    FrameComplete(OtaHeader),
    Error(OtaStatus),
}

/// Feed bytes with `push_header_byte` until `HeaderReady`, then the payload with
/// `push_payload_chunk` until `FrameComplete` or `Error`. After either, `reset` (errors reset by
/// themselves) and the parser hunts for the next magic.
pub struct OtaStreamParser {
    max_payload: usize,
    header: [u8; OTA_HEADER_LEN],
    header_len: usize,
    current: Option<OtaHeader>,
    received: usize,
    sha: Sha256,
}

impl OtaStreamParser {
    pub const fn new(max_payload: usize) -> Self {
        Self { max_payload, header: [0; OTA_HEADER_LEN], header_len: 0, current: None, received: 0, sha: Sha256::new() }
    }

    pub fn reset(&mut self) {
        self.header_len = 0;
        self.current = None;
        self.received = 0;
        self.sha = Sha256::new();
    }

    /// Payload bytes still expected for the current frame.
    pub fn payload_remaining(&self) -> usize {
        self.current.map_or(0, |h| h.payload_len as usize - self.received)
    }

    /// Hunts for `b"MKPO"` past any noise, collects the 120-byte header and validates it.
    /// A frame without payload completes here.
    pub fn push_header_byte(&mut self, b: u8) -> ParseStep {
        if self.current.is_some() {
            return ParseStep::Error(OtaStatus::InternalError);
        }
        if self.header_len < OTA_MAGIC.len() {
            if b == OTA_MAGIC[self.header_len] {
                self.header[self.header_len] = b;
                self.header_len += 1;
            } else {
                // Not the magic: restart the hunt, and let this byte start a new one.
                self.header_len = usize::from(b == OTA_MAGIC[0]);
                self.header[0] = b;
            }
            return ParseStep::NeedMore;
        }
        self.header[self.header_len] = b;
        self.header_len += 1;
        if self.header_len < OTA_HEADER_LEN {
            return ParseStep::NeedMore;
        }
        let header = OtaHeader::from_bytes(&self.header);
        self.header_len = 0;
        if header.header_crc32 != header.compute_crc32() {
            return ParseStep::Error(OtaStatus::BadHeaderCrc);
        }
        if header.version != OTA_VERSION {
            return ParseStep::Error(OtaStatus::BadMagicOrVersion);
        }
        if header.payload_len as usize > self.max_payload {
            return ParseStep::Error(OtaStatus::PayloadTooLarge);
        }
        self.sha = Sha256::new();
        self.received = 0;
        if header.payload_len == 0 {
            return if Sha256::digest(&[]) == header.sha256 { ParseStep::FrameComplete(header) } else { ParseStep::Error(OtaStatus::BadDigest) };
        }
        self.current = Some(header);
        ParseStep::HeaderReady(header)
    }

    /// Copies payload bytes into `dst` (the caller's staging buffer, at least `payload_len`
    /// long) while hashing them; at the last byte the digest decides. Bytes beyond
    /// `payload_remaining` are not consumed.
    pub fn push_payload_chunk(&mut self, chunk: &[u8], dst: &mut [u8]) -> ParseStep {
        let Some(header) = self.current else { return ParseStep::Error(OtaStatus::InternalError) };
        let total = header.payload_len as usize;
        if dst.len() < total {
            self.reset();
            return ParseStep::Error(OtaStatus::PayloadTooLarge);
        }
        let take = chunk.len().min(total - self.received);
        dst[self.received..self.received + take].copy_from_slice(&chunk[..take]);
        self.sha.update(&chunk[..take]);
        self.received += take;
        if self.received < total {
            return ParseStep::NeedMore;
        }
        let digest = core::mem::take(&mut self.sha).finalize();
        self.reset();
        if digest == header.sha256 {
            ParseStep::FrameComplete(header)
        } else {
            ParseStep::Error(OtaStatus::BadDigest)
        }
    }
}

/// An unpacked store image checked against a GPT-verified, writable partition.
pub struct StoreFlashImage<'a>(&'a [u8]);

impl<'a> StoreFlashImage<'a> {
    pub fn validate(image: &'a [u8], window: Option<&crate::gpt::WriteWindow>) -> Result<Self, crate::hal::HalError> {
        use crate::{hal::HalError, store::{StoreSuperblock, STORE_BLOCK_SIZE as B}};
        let capacity = window.ok_or(HalError::Unsupported)?.blocks_4k();
        let blocks = (image.len() / B) as u64;
        if blocks < 2 || image.len() % B != 0 { return Err(HalError::InvalidArg); }
        if blocks > capacity { return Err(HalError::NoSpace); }
        // Decode using the target geometry too: a newer slot that only fits on the
        // larger physical medium would otherwise become mountable after flashing.
        let sb = image[..2 * B].chunks_exact(B).enumerate()
            .filter_map(|(slot, b)| StoreSuperblock::decode(b, slot as u64, capacity))
            .max_by_key(|sb| sb.generation).ok_or(HalError::Corrupt)?;
        if sb.total_blocks > blocks { return Err(HalError::Corrupt); }
        Ok(Self(image))
    }

    /// The caller holds exclusive access to the same partition through physical readback.
    pub fn write_to(self, dev: &mut impl crate::store::BlockDevice, mut kick: impl FnMut()) -> Result<usize, crate::hal::HalError> {
        use crate::{hal::HalError, store::STORE_BLOCK_SIZE as B};
        if self.0.len() as u64 / B as u64 > dev.block_count() { return Err(HalError::NoSpace); }
        let (superblocks, data) = self.0.split_at(2 * B);
        let mut block = [0; B];
        // An interrupted replacement must not leave a mountable mix of old and new data.
        kick();
        dev.write_blocks(0, &block)?;
        dev.write_blocks(1, &block)?;
        dev.flush()?;
        let mut start = 2;
        for chunk in data.chunks(64 * 1024) {
            kick();
            dev.write_blocks(start, chunk)?;
            start += (chunk.len() / B) as u64;
        }
        kick();
        dev.flush()?;
        dev.write_blocks(0, superblocks)?;
        dev.flush()?;
        for (slot, expected) in superblocks.chunks_exact(B).enumerate() {
            dev.read_blocks(slot as u64, &mut block)?;
            if block != expected { return Err(HalError::Io); }
        }
        Ok(self.0.len())
    }
}

/// Pool maintenance uses a separate HMAC-authenticated UDP profile. All
/// integers are little endian. Each reply echoes the request's entire MAC,
/// including its session and u64 offset, so delayed acknowledgements cannot
/// complete a different operation. V1 keeps its own framing and commands.
///
/// Header: MKP2, version, required capability bits, op, zero, token[32],
/// value:u64. The body and a trailing HMAC-SHA256(header || body) follow.
/// Hello carries a client nonce, byte length and digest. Its Ack returns the
/// incumbent generation and a fresh receiver token. Data names that token
/// and the next byte offset. Commit repeats the total and returns the selected
/// generation. Reset names only the token and cannot clear committed files.
#[cfg(any(test, feature = "alloc"))]
pub mod pool {
    use super::{OtaStatus, Sha256, OTA_POOL_CAPS, OTA_POOL_MAGIC, OTA_POOL_VERSION};
    use crate::{
        arm64::hmac_sha256,
        hal::HalError,
        jit_cache_pack::{install, installed, ArchiveError, ArchiveSource, Install, InstallOutcome},
        jit_manifest::PoolTarget,
        net_proto::CHUNK_MAX_DATA,
        pool_wire::{v3::HEAD_LEN, Cancel, SelectorV2, WireError},
        store::{BlockDevice, Store, STORE_BLOCK_SIZE},
    };
    use alloc::vec::Vec;

    const HEADER: usize = 48;
    const TAG: usize = 32;
    pub const DATA: usize = CHUNK_MAX_DATA;
    pub const MAX_PACKET: usize = HEADER + DATA + TAG;
    const _: () = assert!(MAX_PACKET <= crate::net_proto::UDP_MAX_PAYLOAD);

    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    #[repr(u8)]
    pub enum Op { Hello = 1, Data = 2, Commit = 3, Reset = 4, Ack = 5, Refused = 6 }

    #[derive(Clone, Copy, Debug)]
    pub struct Packet<'a> {
        pub op: Op,
        pub token: [u8; TAG],
        pub value: u64,
        pub body: &'a [u8],
        pub tag: [u8; TAG],
    }

    pub fn encode<'a>(out: &'a mut [u8], key: &[u8; 32], op: Op, token: &[u8; TAG], value: u64, body: &[u8]) -> Option<&'a [u8]> {
        if body.len() > DATA { return None; }
        let end = HEADER + body.len();
        let b = out.get_mut(..end + TAG)?;
        b[..4].copy_from_slice(&OTA_POOL_MAGIC);
        b[4..8].copy_from_slice(&[OTA_POOL_VERSION, OTA_POOL_CAPS, op as u8, 0]);
        b[8..40].copy_from_slice(token);
        b[40..HEADER].copy_from_slice(&value.to_le_bytes());
        b[HEADER..end].copy_from_slice(body);
        let tag = hmac_sha256(key, &b[..end]);
        b[end..].copy_from_slice(&tag);
        Some(b)
    }

    pub fn decode<'a>(key: &[u8; 32], bytes: &'a [u8]) -> Option<Packet<'a>> {
        if !(HEADER + TAG..=MAX_PACKET).contains(&bytes.len()) || bytes[..4] != OTA_POOL_MAGIC
            || bytes[4] != OTA_POOL_VERSION || bytes[5] != OTA_POOL_CAPS || bytes[7] != 0 { return None; }
        let (msg, tag) = bytes.split_last_chunk::<TAG>()?;
        let mac = hmac_sha256(key, msg);
        let diff = mac.iter().zip(tag).fold(0, |diff, (a, b)| diff | (a ^ b));
        if core::hint::black_box(diff) != 0 { return None; }
        let op = match msg[6] {
            1 => Op::Hello, 2 => Op::Data, 3 => Op::Commit, 4 => Op::Reset, 5 => Op::Ack, 6 => Op::Refused,
            _ => return None,
        };
        Some(Packet { op, token: msg[8..40].try_into().ok()?, value: u64::from_le_bytes(msg[40..HEADER].try_into().ok()?),
            body: &msg[HEADER..], tag: *tag })
    }

    const TARGET: PoolTarget = PoolTarget::Aarch64LinuxLlsc;

    /// The single maintenance responder supplies a peer-bound channel.
    /// Receive must time out on stalled transfers, including duplicate traffic.
    pub trait Port {
        fn recv(&mut self, out: &mut [u8; MAX_PACKET]) -> Option<usize>;
        fn send(&mut self, bytes: &[u8]);
        fn progress(&mut self);
        /// Reserve the namespace only after all uploaded bytes validate.
        /// Called under the same Store lock as the selector commit.
        fn protect(&mut self) -> Result<(), ArchiveError>;
    }

    fn reply(port: &mut impl Port, key: &[u8; 32], tag: &[u8; TAG], result: Result<u64, OtaStatus>, body: &[u8]) {
        let (op, value) = match result {
            Ok(value) => (Op::Ack, value),
            Err(status) => (Op::Refused, status as u64),
        };
        let mut buf = [0; HEADER + TAG + TAG];
        if let Some(bytes) = encode(&mut buf, key, op, tag, value, body) { port.send(bytes); }
    }

    struct Offer {
        hello: [u8; TAG],
        token: [u8; TAG],
        len: u64,
        digest: [u8; 32],
        expected: Option<SelectorV2>,
        source: u64,
        mount: u64,
    }

    #[derive(Default)]
    pub struct Session {
        offer: Option<Offer>,
        receipt: Option<([u8; TAG], Result<u64, OtaStatus>)>,
        refusal: Option<Refusal>,
    }

    /// Where and why the importer refused an upload, for the responder's console. It names
    /// offsets and wire or store causes only, never key, token or payload bytes.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Refusal {
        /// Upload bytes received when the importer refused.
        pub at: u64,
        /// The upload's announced length.
        pub of: u64,
        pub error: ArchiveError,
    }

    impl core::fmt::Display for Refusal {
        fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            write!(f, "refused at byte {} of {}: {:?}", self.at, self.of, self.error)
        }
    }

    fn status(error: ArchiveError) -> OtaStatus {
        match error {
            ArchiveError::Stale => OtaStatus::Stale,
            ArchiveError::Cancelled => OtaStatus::BadPayload,
            ArchiveError::Store(HalError::AlreadyMapped) => OtaStatus::Protected,
            ArchiveError::Store(HalError::OutOfMemory | HalError::NoSpace) | ArchiveError::Wire(WireError::NoRoom { .. }) => OtaStatus::OutOfMemory,
            ArchiveError::Store(_) | ArchiveError::Io => OtaStatus::InternalError,
            _ => OtaStatus::BadDigest,
        }
    }

    impl Session {
        /// Handle a verified first datagram under STORE. The challenge must
        /// be fresh on every negotiation, including after a reboot. The importer
        /// polls `cancel` between its steps, also while it hashes and stages a
        /// page between two packets, so a responder that feeds a watchdog does so there.
        pub fn handle<D: BlockDevice>(&mut self, store: &mut Store<'_, D>, port: &mut impl Port, key: &[u8; 32],
            packet: Packet<'_>, mount: u64, challenge: [u8; 32], admission: Result<(), OtaStatus>, cancel: &dyn Cancel) {
            if let Some((tag, result)) = self.receipt {
                if tag == packet.tag { return reply(port, key, &tag, result, &[]); }
            }
            if packet.op == Op::Reset && packet.body.is_empty() && packet.value == 0
                && self.offer.as_ref().is_some_and(|o| o.token == packet.token) {
                self.offer = None;
                self.receipt = Some((packet.tag, Ok(0)));
                return reply(port, key, &packet.tag, Ok(0), &[]);
            }
            if let Err(reason) = admission {
                return reply(port, key, &packet.tag, Err(reason), &[]);
            }
            if store.in_transaction() {
                return reply(port, key, &packet.tag, Err(OtaStatus::UnsupportedKind), &[]);
            }
            if packet.op == Op::Hello && packet.body.len() == 32 && (1..=u64::MAX / 8).contains(&packet.value) {
                if self.offer.as_ref().is_none_or(|o| o.hello != packet.tag) {
                    let expected = match installed(store) {
                        Ok(s) => s,
                        Err(e) => return reply(port, key, &packet.tag, Err(status(e)), &[]),
                    };
                    let mut nonce = [0; 64];
                    nonce[..32].copy_from_slice(&packet.tag);
                    nonce[32..].copy_from_slice(&challenge);
                    self.offer = Some(Offer { hello: packet.tag, token: hmac_sha256(key, &nonce), len: packet.value,
                        digest: packet.body.try_into().unwrap(), expected, source: store.source_generation(), mount });
                    self.receipt = None;
                }
                if let Some(o) = &self.offer {
                    reply(port, key, &packet.tag, Ok(o.expected.map_or(0, |s| s.current.generation)), &o.token);
                }
                return;
            }
            if packet.op != Op::Data || packet.value != 0 || self.offer.as_ref().is_none_or(|o| o.token != packet.token) {
                return reply(port, key, &packet.tag, Err(OtaStatus::BadPayload), &[]);
            }
            let Some(offer) = self.offer.take() else { return };
            let mut stream = Stream { port, key, offer, offset: 0, sha: Sha256::new(), tag: packet.tag,
                data: [0; DATA], at: 0, end: 0, reset: false, commit: false };
            let result = match stream.import(store, packet, mount, cancel) {
                Ok(InstallOutcome::Committed { selector, .. } | InstallOutcome::AlreadySelected { selector, .. }) => Ok(selector.current.generation),
                Ok(InstallOutcome::Unknown) => Err(OtaStatus::Indeterminate),
                Err(e) => {
                    self.refusal = (!stream.reset).then_some(Refusal { at: stream.offset, of: stream.offer.len, error: e });
                    Err(status(e))
                }
            };
            // A reset is acknowledged only after the importer has unwound
            // and aborted its private Store transaction.
            let result = if stream.reset { Ok(0) } else { result };
            self.receipt = Some((stream.tag, result));
            reply(stream.port, key, &stream.tag, result, &[]);
        }

        /// The last upload's refusal, once.
        pub fn take_refusal(&mut self) -> Option<Refusal> {
            self.refusal.take()
        }
    }

    struct Stream<'a, P> {
        port: &'a mut P,
        key: &'a [u8; 32],
        offer: Offer,
        offset: u64,
        sha: Sha256,
        tag: [u8; TAG],
        data: [u8; DATA],
        at: usize,
        end: usize,
        reset: bool,
        commit: bool,
    }

    impl<P: Port> Stream<'_, P> {
        fn import<D: BlockDevice>(&mut self, store: &mut Store<'_, D>, first: Packet<'_>, mount: u64, cancel: &dyn Cancel) -> Result<InstallOutcome, ArchiveError> {
            if mount != self.offer.mount || store.source_generation() != self.offer.source || installed(store)? != self.offer.expected {
                return Err(ArchiveError::Stale);
            }
            self.push(first)?;
            let mut buf = Vec::new();
            let size = 16 * STORE_BLOCK_SIZE;
            buf.try_reserve_exact(size).map_err(|_| HalError::OutOfMemory)?;
            buf.resize(size, 0);
            // The archive states its own length, so a Commit comes after all of it.
            if self.offer.len < HEAD_LEN as u64 { return Err(ArchiveError::Truncated); }
            let how = Install { len: Some(self.offer.len), ..Install::new(TARGET) };
            install(store, &mut *self, how, &mut buf, cancel)
        }

        fn push(&mut self, packet: Packet<'_>) -> Result<(), ArchiveError> {
            self.tag = packet.tag;
            if packet.token != self.offer.token { return Err(ArchiveError::Stale); }
            if packet.op == Op::Reset && packet.body.is_empty() && packet.value == 0 {
                self.reset = true;
                return Err(ArchiveError::Cancelled);
            }
            if packet.value != self.offset { return Err(ArchiveError::Stale); }
            if packet.op == Op::Commit && packet.body.is_empty() && self.offset == self.offer.len {
                if core::mem::take(&mut self.sha).finalize() != self.offer.digest { return Err(ArchiveError::Digest("upload")); }
                self.commit = true;
                return Ok(());
            }
            let n = packet.body.len();
            if packet.op != Op::Data || n == 0 || n as u64 > self.offer.len - self.offset { return Err(ArchiveError::Trailing); }
            self.data[..n].copy_from_slice(packet.body);
            self.at = 0;
            self.end = n;
            self.offset += n as u64;
            self.sha.update(packet.body);
            self.port.progress();
            Ok(())
        }
    }

    impl<P: Port> ArchiveSource for Stream<'_, P> {
        fn read(&mut self, out: &mut [u8]) -> Result<usize, ArchiveError> {
            // The installer sees the end, and commits, only after the authenticated Commit and
            // the full upload hash.
            // The host's silence counts from here: the importer's own work
            // since the last packet is no stall, but repeated packets are.
            if self.at == self.end && !self.commit { self.port.progress(); }
            while self.at == self.end && !self.commit {
                reply(self.port, self.key, &self.tag, Ok(self.offset), &[]);
                let mut buf = [0; MAX_PACKET];
                let n = self.port.recv(&mut buf).ok_or(ArchiveError::Cancelled)?;
                let packet = decode(self.key, buf.get(..n).ok_or(ArchiveError::Io)?).ok_or(ArchiveError::Digest("packet"))?;
                if packet.tag == self.tag { continue; }
                self.push(packet)?;
            }
            if self.commit {
                self.port.protect()?;
                return Ok(0);
            }
            let n = out.len().min(self.end - self.at);
            out[..n].copy_from_slice(&self.data[self.at..self.at + n]);
            self.at += n;
            Ok(n)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maintenance_admission_is_repeatable_but_execution_is_single_use() {
        let key = [7; 32];
        let nonce = [3; 32];
        let mut auth = Maintenance::new(key, nonce);
        assert_eq!(&auth.challenge()[4..], &nonce);
        let mut h = OtaHeader::for_payload(PushKind::Ping, OTA_FLAG_EXPECT_ACK, 1, &[]);
        assert_eq!(auth.accept(&h), Err(OtaStatus::BadSignature));
        h = OtaHeader::for_payload(PushKind::JitSourcePatch, OTA_FLAG_EXPECT_ACK, 2, b"src");
        crate::arm64::sign_ota_header(&challenge_key(&key, &nonce), &mut h);
        let head = h.to_bytes();
        assert_eq!(verify_prefix(&head, head.len() + 4), Err(OtaStatus::BadMagicOrVersion));
        assert_eq!(verify_prefix(&head, head.len() + 3), Ok(h));
        assert_eq!(auth.check(&h), Ok(()));
        let mut changed = h;
        changed.kind = PushKind::Reboot as u16;
        changed.header_crc32 = changed.compute_crc32();
        assert_eq!(auth.accept(&changed), Err(OtaStatus::BadSignature));
        let mut frame = head.to_vec();
        frame.extend_from_slice(b"bad");
        assert_eq!(verify_frame(&frame), Err(OtaStatus::BadDigest));
        frame[head.len()..].copy_from_slice(b"src");
        assert_eq!(auth.accept(&verify_frame(&frame).unwrap().0), Ok(()));
        assert_ne!(&auth.challenge()[4..], &nonce);
        assert_eq!(auth.accept(&h), Err(OtaStatus::BadSignature));
        assert_eq!(Maintenance::new(key, [4; 32]).accept(&h), Err(OtaStatus::BadSignature));
    }
    use std::vec;
    use std::vec::Vec;

    fn hex(digest: [u8; 32]) -> std::string::String {
        digest.iter().map(|b| std::format!("{b:02x}")).collect()
    }

    /// Feeds a byte stream as the kernel does: header bytes one by one, payload in `chunk`-byte
    /// pieces. Returns the last non-`NeedMore` step and the staged payload.
    fn feed(parser: &mut OtaStreamParser, stream: &[u8], chunk: usize) -> (Vec<ParseStep>, Vec<u8>) {
        let mut steps = Vec::new();
        let mut staging = vec![0u8; 4096];
        let mut i = 0;
        while i < stream.len() {
            let remaining = parser.payload_remaining();
            let step = if remaining > 0 {
                let n = chunk.min(remaining).min(stream.len() - i);
                let s = parser.push_payload_chunk(&stream[i..i + n], &mut staging);
                i += n;
                s
            } else {
                i += 1;
                parser.push_header_byte(stream[i - 1])
            };
            if step != ParseStep::NeedMore {
                steps.push(step);
            }
        }
        (steps, staging)
    }

    #[test]
    fn only_reboot_falls_back_to_reset_on_kexec_oom() {
        let reboot = PushKind::Reboot;
        assert_eq!(reboot.kexec_or_reset(Ok(7)), Ok(Some(7)));
        assert_eq!(reboot.kexec_or_reset::<()>(Err(OtaStatus::OutOfMemory)), Ok(None));
        for error in [OtaStatus::BadDigest, OtaStatus::BadSignature, OtaStatus::InternalError] {
            assert_eq!(reboot.kexec_or_reset::<()>(Err(error)), Err(error));
        }
        let oom = Err(OtaStatus::OutOfMemory);
        assert_eq!(PushKind::KernelKexec.kexec_or_reset::<()>(oom), Err(OtaStatus::OutOfMemory));
    }

    #[test]
    fn store_clears_require_a_valid_hmac_and_round_trip_without_payload() {
        let key = [0x42; 32];
        for (kind, wire) in [(PushKind::CacheClear, 12), (PushKind::ClearOverlaySrc, 13)] {
            let mut header = OtaHeader::for_payload(kind, OTA_FLAG_EXPECT_ACK, 23, &[]);
            assert!(crate::arm64::authorize_ota_header(Some(&key), &header).is_err());
            crate::arm64::sign_ota_header(&key, &mut header);
            let frame = header.to_bytes();
            let (decoded, payload) = verify_frame(&frame).unwrap();
            assert_eq!(decoded.kind, wire);
            assert_eq!(decoded.push_kind(), Some(kind));
            assert!(payload.is_empty());
            assert_eq!(crate::arm64::authorize_ota_header(Some(&key), &decoded), Ok(()));
            assert_eq!(crate::arm64::authorize_ota_header(Some(&[0; 32]), &decoded), Err(OtaStatus::BadSignature));
            assert_eq!(crate::arm64::authorize_ota_header(None, &decoded), Err(OtaStatus::BadSignature));
        }
    }

    #[test]
    fn store_reads_are_signed_and_reach_startup_cohorts_only() {
        for key in ["/cache/startup/", "/cache/startup/0123456789abcdef.order", "/cache/startup/F.order"] {
            assert!(is_allowed_store_read_key(key), "{key}");
        }
        for key in ["", "/", "/cache/startup", "/cache/", "/secrets/ota.key", "/etc/bt/paired.bin", "/etc/ota.key",
            "/cache/startup/../secrets/ota.key", "/cache/startup/../../secrets/ab.order", "/cache/startup/foo/bar.order",
            "/cache/startup/ab/cd.order", "/cache/startup//ab.order", "/cache/startup/ab\\cd.order", "/cache/startup/ab\0.order",
            "/cache/startup/..order", "/cache/startup/.order", "/cache/startup/notes.order", "/cache/startup/ab.order.tmp",
            "/cache/startup/ab", "/cache/startup/ab.ORDER", " /cache/startup/ab.order", "cache/startup/ab.order"] {
            assert!(!is_allowed_store_read_key(key), "{key:?}");
        }

        let mut buf = [0; STORE_READ_MAX_PAYLOAD];
        let key = "/cache/startup/0123456789abcdef.order";
        let payload = store_read_payload(&mut buf, key, 0x0001_0000, 0xffff_fffe).unwrap();
        assert_eq!(payload[..8], [0, 0, 1, 0, 0xfe, 0xff, 0xff, 0xff]);
        assert_eq!(split_store_read(payload), Some((key, 0x0001_0000, 0xffff_fffe)));
        for short in [0, 4, 7, 8] { assert_eq!(split_store_read(&payload[..short]), None); }
        assert_eq!(split_store_read(b"\0\0\0\0\0\0\0\0\xff"), None);
        let longest = [b'a'; crate::store::STORE_MAX_KEY_LEN + 1];
        let longest = core::str::from_utf8(&longest).unwrap();
        assert!(store_read_payload(&mut [0; STORE_READ_MAX_PAYLOAD], longest, 0, 0).is_none());
        assert!(store_read_payload(&mut [0; STORE_READ_MAX_PAYLOAD], &longest[1..], 0, 0).is_some());

        let secret = [0x42; 32];
        let mut header = OtaHeader::for_payload(PushKind::StoreRead, OTA_FLAG_EXPECT_ACK, 23, payload);
        for key in [None, Some(&secret)] {
            assert_eq!(crate::arm64::authorize_ota_header(key, &header), Err(OtaStatus::BadSignature));
        }
        crate::arm64::sign_ota_header(&secret, &mut header);
        assert_eq!(crate::arm64::authorize_ota_header(Some(&secret), &header), Ok(()));
        assert_eq!(crate::arm64::authorize_ota_header(Some(&[0; 32]), &header), Err(OtaStatus::BadSignature));
    }

    #[test]
    fn flash_store_wire_kind_and_payload_round_trip() {
        let data = b"store image";
        let header = OtaHeader::for_payload(PushKind::FlashStore, OTA_FLAG_EXPECT_ACK, 17, data);
        assert_eq!(header.kind, 0x22);
        let frame = [&header.to_bytes()[..], data].concat();
        let (decoded, payload) = verify_frame(&frame).unwrap();
        assert_eq!(decoded.push_kind(), Some(PushKind::FlashStore));
        assert_eq!(payload, data);
    }

    #[test]
    fn refresh_system_is_distinct_from_destructive_store_replacement() {
        let data = b"system package";
        let header = OtaHeader::for_payload(PushKind::RefreshSystem, OTA_FLAG_EXPECT_ACK, 18, data);
        assert_eq!(header.kind, 0x23);
        let frame = [&header.to_bytes()[..], data].concat();
        let (decoded, payload) = verify_frame(&frame).unwrap();
        assert_eq!(decoded.push_kind(), Some(PushKind::RefreshSystem));
        assert_eq!(payload, data);
    }

    #[test]
    fn bounded_store_frames_decode_linked_blocks_and_verify_checksums() {
        let expected = b"abcdabcdabcd12345";
        for sized in [true, false] {
            let mut frame = lz4_frame::MAGIC.to_vec();
            if sized {
                frame.extend([0x5c, 0x40]);
                frame.extend(17u64.to_le_bytes());
                frame.push(0x6e);
            } else {
                frame.extend([0x54, 0x40, 0xae]);
            }
            frame.extend(0x8000_0004u32.to_le_bytes());
            frame.extend(b"abcd");
            frame.extend(0xa364_3705u32.to_le_bytes());
            frame.extend(9u32.to_le_bytes());
            frame.extend(b"\x04\x04\0\x5012345");
            frame.extend(0x66fd_6806u32.to_le_bytes());
            frame.extend(0u32.to_le_bytes());
            frame.extend(0x50c3_e666u32.to_le_bytes());
            let decode = |frame: &[u8], limit| lz4_frame::decode(frame, limit, crate::lz4_boot::decompress_lz4_block, || {});
            assert_eq!(decode(&frame, expected.len()).unwrap(), expected);
            assert!(decode(&frame, expected.len() - 1).is_err());
            for end in 0..frame.len() { assert!(decode(&frame[..end], 100).is_err()); }
            for at in [6, frame.len() - 10, frame.len() - 1] {
                frame[at] ^= 1;
                assert!(decode(&frame, 100).is_err());
                frame[at] ^= 1;
            }
        }
        let independent = b"\x04\x22\x4d\x18\x60\x40\x82\x04\0\0\0\x30abc\0\0\0\0";
        assert_eq!(lz4_frame::decode(independent, 3, crate::lz4_boot::decompress_lz4_block, || {}).unwrap(), b"abc");
    }

    #[test]
    fn flash_validates_before_io_and_checks_both_superblocks_after_flush() {
        use crate::gpt::{self, testdisk::*};
        use crate::hal::HalError;
        use crate::store::{workspace_len, BlockDevice, Store, STORE_BLOCK_SIZE as B};

        struct Disk { bytes: Vec<u8>, writes: usize, flushed: bool, bad_readback: bool, fail_at: Option<u64> }
        impl BlockDevice for Disk {
            fn block_count(&self) -> u64 { (self.bytes.len() / B) as u64 }
            fn read_blocks(&mut self, start: u64, out: &mut [u8]) -> Result<(), HalError> {
                assert!(self.flushed);
                out.copy_from_slice(&self.bytes[start as usize * B..][..out.len()]);
                if self.bad_readback && start == 1 { out[B - 1] ^= 1; }
                Ok(())
            }
            fn write_blocks(&mut self, start: u64, data: &[u8]) -> Result<(), HalError> {
                if self.fail_at == Some(start) { return Err(HalError::Io); }
                self.bytes[start as usize * B..][..data.len()].copy_from_slice(data);
                self.writes += 1;
                self.flushed = false;
                Ok(())
            }
            fn flush(&mut self) -> Result<(), HalError> { self.flushed = true; Ok(()) }
        }
        let mut gpt = disk_with(256, 12, &[entry(gpt::MAKEPADOS_STORE_TYPE_GUID, 1, 64, 127)]);
        let window = examine_disk(&mut gpt).unwrap();
        let mut dev = Disk { bytes: vec![0; 32 * B], writes: 0, flushed: true, bad_readback: false, fail_at: None };
        Store::format(&mut dev, &mut vec![0; workspace_len(32)]).unwrap();
        let image = dev.bytes.clone();
        dev.bytes = vec![0xcc; 64 * B];
        dev.writes = 0;
        let mut flash = |data: &[u8], window: Option<&gpt::WriteWindow>| {
            StoreFlashImage::validate(data, window)?.write_to(&mut dev, || {})
        };
        assert_eq!(flash(&image, None), Err(HalError::Unsupported));
        assert_eq!(flash(&[], Some(&window)), Err(HalError::InvalidArg));
        assert_eq!(flash(&vec![0; image.len()], Some(&window)), Err(HalError::Corrupt));
        assert_eq!(flash(&image[..image.len()-1], Some(&window)), Err(HalError::InvalidArg));
        assert_eq!(flash(&image[..image.len()-B], Some(&window)), Err(HalError::Corrupt));
        assert_eq!(flash(&vec![0; 65 * B], Some(&window)), Err(HalError::NoSpace));
        assert_eq!(dev.writes, 0);
        dev.fail_at = Some(2);
        assert_eq!(StoreFlashImage::validate(&image, Some(&window)).unwrap()
            .write_to(&mut dev, || {}), Err(HalError::Io));
        assert!(dev.flushed);
        assert!(dev.bytes[..2 * B].iter().all(|&b| b == 0));
        dev.fail_at = None;
        let mut kicks = 0;
        assert_eq!(StoreFlashImage::validate(&image, Some(&window)).unwrap()
            .write_to(&mut dev, || kicks += 1), Ok(image.len()));
        assert!(kicks >= 2);
        assert_eq!(&dev.bytes[..image.len()], &image);
        assert!(dev.bytes[image.len()..].iter().all(|&b| b == 0xcc));
        dev.bad_readback = true;
        assert_eq!(StoreFlashImage::validate(&image, Some(&window)).unwrap()
            .write_to(&mut dev, || {}), Err(HalError::Io));
    }

    #[test]
    fn ota_stream_parser_resync_sha256_and_ack() {
        // NIST vectors: "abc", the empty string, a two-block message, and a split update.
        assert_eq!(hex(Sha256::digest(b"abc")), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        assert_eq!(hex(Sha256::digest(b"")), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
        assert_eq!(
            hex(Sha256::digest(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq")),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        let long: Vec<u8> = (0..1000u32).map(|i| (i * 7) as u8).collect();
        let mut split = Sha256::new();
        for piece in long.chunks(37) {
            split.update(piece);
        }
        assert_eq!(split.finalize(), Sha256::digest(&long), "streaming equals one-shot");

        // A valid frame behind line noise (including a false start of the magic).
        let payload: Vec<u8> = (0..700u32).map(|i| (i ^ (i >> 3)) as u8).collect();
        let header = OtaHeader::for_payload(PushKind::KernelKexec, OTA_FLAG_EXPECT_ACK, 42, &payload);
        assert_eq!(OtaHeader::from_bytes(&header.to_bytes()), header, "the header survives its wire form");
        assert_eq!(header.push_kind(), Some(PushKind::KernelKexec));
        assert_eq!(PushKind::from_u16(7), Some(PushKind::CommitSlot));
        assert_eq!(PushKind::from_u16(8), Some(PushKind::ReadPstore));
        assert_eq!(PushKind::from_u16(9), Some(PushKind::StorePut));
        assert_eq!(PushKind::from_u16(10), Some(PushKind::StartJit));
        assert_eq!(PushKind::from_u16(11), Some(PushKind::RebootStock));
        assert_eq!(PushKind::from_u16(12), Some(PushKind::CacheClear));
        assert_eq!(PushKind::from_u16(13), Some(PushKind::ClearOverlaySrc));
        assert_eq!(PushKind::from_u16(14), Some(PushKind::AppControl));
        assert_eq!(PushKind::from_u16(15), Some(PushKind::StoreRead));
        assert_eq!(PushKind::from_u16(16), None);
        assert_eq!(split_store_put(b"\x02\0\0\0/k\xff"), Some(("/k", &b"\xff"[..])));
        assert_eq!(split_store_put(b"\x02\0\0\0/k"), Some(("/k", &[][..])));
        for invalid in [&b"\x01\0"[..], b"\0\0\0\0x", b"\x03\0\0\0/x", b"\x01\0\0\0\xff"] {
            assert!(split_store_put(invalid).is_none());
        }
        for kind in [PushKind::StorePut, PushKind::StartJit, PushKind::CommitSlot, PushKind::KernelSlotStage, PushKind::RebootStock, PushKind::CacheClear, PushKind::ClearOverlaySrc] {
            for flags in [OTA_FLAG_EXPECT_ACK, OTA_FLAG_DRY_RUN] {
                let unsigned = OtaHeader::for_payload(kind, flags, 1, &[]);
                assert!(crate::arm64::authorize_ota_header(None, &unsigned).is_err(), "unsigned {kind:?}");
            }
        }
        let key = [0x2a; 32];
        let mut stock = OtaHeader::for_payload(PushKind::RebootStock, OTA_FLAG_EXPECT_ACK, 7, REBOOT_STOCK_PAYLOAD);
        crate::arm64::sign_ota_header(&key, &mut stock);
        let wire = [&stock.to_bytes()[..], REBOOT_STOCK_PAYLOAD].concat();
        let (stock, confirm) = verify_frame(&wire).unwrap();
        assert_eq!(stock.push_kind(), Some(PushKind::RebootStock));
        assert_eq!(confirm, b"REVERT_STOCK_RIGOL\0");
        assert_eq!(crate::arm64::authorize_ota_header(Some(&key), &stock), Ok(()));
        assert_eq!(crate::arm64::authorize_ota_header(Some(&[0; 32]), &stock), Err(OtaStatus::BadSignature));
        for status in [OtaStatus::ChunkAck, OtaStatus::Indeterminate, OtaStatus::Refused, OtaStatus::Saved] {
            assert_eq!(OtaStatus::from_u16(status as u16), status);
        }
        assert_eq!(OtaStatus::from_u16(17), OtaStatus::InternalError);
        let mut stream = b"\x00garbage MKP MMKPboot noise\n".to_vec();
        stream.extend_from_slice(&header.to_bytes());
        stream.extend_from_slice(&payload);

        let mut parser = OtaStreamParser::new(4096);
        for chunk in [1, 64, 700] {
            let (steps, staging) = feed(&mut parser, &stream, chunk);
            assert_eq!(steps, [ParseStep::HeaderReady(header), ParseStep::FrameComplete(header)], "chunk size {chunk}");
            assert_eq!(&staging[..payload.len()], &payload[..], "the payload is staged intact");
        }

        // One flipped payload bit fails the digest; the parser then takes the next good frame.
        let mut bad = stream.clone();
        let last = bad.len() - 1;
        bad[last - 100] ^= 0x01;
        bad.extend_from_slice(&stream);
        let (steps, _) = feed(&mut parser, &bad, 64);
        assert_eq!(
            steps,
            [ParseStep::HeaderReady(header), ParseStep::Error(OtaStatus::BadDigest), ParseStep::HeaderReady(header), ParseStep::FrameComplete(header)]
        );

        // One flipped header bit fails the header CRC, before any payload is accepted.
        let header_at = stream.len() - payload.len() - OTA_HEADER_LEN;
        let mut bad = stream[..header_at + OTA_HEADER_LEN].to_vec();
        bad[header_at + 13] ^= 0x40;
        let (steps, _) = feed(&mut parser, &bad, 64);
        assert_eq!(steps, [ParseStep::Error(OtaStatus::BadHeaderCrc)]);
        assert_eq!(parser.payload_remaining(), 0);

        // A payload larger than the receiver allows is refused at the header.
        let mut small = OtaStreamParser::new(100);
        let (steps, _) = feed(&mut small, &stream[..header_at + OTA_HEADER_LEN], 64);
        assert_eq!(steps, [ParseStep::Error(OtaStatus::PayloadTooLarge)]);

        // A frame without payload (a ping) completes at its header.
        let ping = OtaHeader::for_payload(PushKind::Ping, 0, 7, &[]);
        let (steps, _) = feed(&mut parser, &ping.to_bytes(), 64);
        assert_eq!(steps, [ParseStep::FrameComplete(ping)]);

        // The ack round-trips, and a corrupted ack is refused.
        let ack = OtaAck::new(OtaStatus::Ok, 42, 1, 0xDEAD_BEEF);
        let wire = ack.to_bytes();
        assert_eq!(&wire[0..4], b"MKPA");
        assert_eq!(OtaAck::from_bytes(&wire), Some(ack));
        assert_eq!(OtaStatus::from_u16(ack.status), OtaStatus::Ok);
        let mut bad = wire;
        bad[9] ^= 0x80;
        assert_eq!(OtaAck::from_bytes(&bad), None, "a corrupted ack fails its CRC");
    }

    #[test]
    fn an_uploaded_archive_commits_only_when_all_of_it_checks_out() {
        use crate::jit_cache_pack::{fixture, inspect_archive, installed, ArchiveError};
        use crate::jit_manifest::{pool_fixture::{inputs, seal}, PoolTarget};
        use crate::pool_wire::{NeverCancel, WireError};
        use crate::store::{workspace_len, Store, STORE_BLOCK_SIZE};
        use pool::{decode, encode, Op, Port, Session, DATA, MAX_PACKET};
        use crate::pool_wire::v3::HEAD_LEN;

        const KEY: [u8; 32] = [9; 32];
        struct Wire<'a> {
            archive: &'a [u8],
            token: [u8; 32],
            offset: usize,
            last: Vec<u8>,
            protected: bool,
        }
        impl Port for Wire<'_> {
            fn recv(&mut self, out: &mut [u8; MAX_PACKET]) -> Option<usize> {
                let at = self.offset;
                let end = (at + DATA).min(self.archive.len());
                let op = if at == end { Op::Commit } else { Op::Data };
                self.offset = end;
                Some(encode(out, &KEY, op, &self.token, at as u64, &self.archive[at..end])?.len())
            }
            fn send(&mut self, bytes: &[u8]) { self.last = bytes.to_vec(); }
            fn progress(&mut self) {}
            fn protect(&mut self) -> Result<(), ArchiveError> {
                assert_eq!(self.offset, self.archive.len());
                self.protected = true;
                Ok(())
            }
        }
        let mut disk = vec![0; 1024 * STORE_BLOCK_SIZE];
        let mut work = vec![0; workspace_len(1024)];
        let mut store = Store::format(&mut disk[..], &mut work).unwrap();
        let archive = |target: PoolTarget, revision| fixture::archive(target.arch(), &[seal(&inputs("wm", target))], revision);
        let valid = archive(PoolTarget::Aarch64LinuxLlsc, 1);
        let changed = |at: usize| {
            let mut bytes = valid.clone();
            bytes[at] ^= 1;
            bytes
        };
        let corrupt = ArchiveError::Wire(WireError::CorruptBlock);
        // A changed block, stored hash and root; another CPU's code; a length the archive does not have.
        let bad = [(changed(valid.len() / 2), corrupt), (changed(valid.len() - 1), corrupt), (changed(HEAD_LEN - 1), corrupt),
            (archive(PoolTarget::Aarch64LinuxLse, 1), ArchiveError::AppRefused(seal(&inputs("wm", PoolTarget::Aarch64LinuxLse)).key)),
            (archive(PoolTarget::X86_64Linux, 1), ArchiveError::WrongTarget),
            (valid[..valid.len() - 1].to_vec(), ArchiveError::Digest("announced length")),
            ([&valid[..], &[0]].concat(), ArchiveError::Digest("announced length")), (valid[..HEAD_LEN - 1].to_vec(), ArchiveError::Truncated)];
        let mut upload = |archive: &[u8], refusal: Option<ArchiveError>| {
            let before = installed(&mut store).unwrap();
            let mut session = Session::default();
            let mut wire = Wire { archive, token: [0; 32], offset: 0, last: Vec::new(), protected: false };
            let mut packet = [0; MAX_PACKET];
            let hello = encode(&mut packet, &KEY, Op::Hello, &[1; 32], archive.len() as u64, &Sha256::digest(archive)).unwrap();
            session.handle(&mut store, &mut wire, &KEY, decode(&KEY, hello).unwrap(), 1, [3; 32], Ok(()), &NeverCancel);
            let ack = decode(&KEY, &wire.last).unwrap();
            assert_eq!(ack.op, Op::Ack);
            wire.token = ack.body.try_into().unwrap();
            let n = wire.recv(&mut packet).unwrap();
            session.handle(&mut store, &mut wire, &KEY, decode(&KEY, &packet[..n]).unwrap(), 1, [4; 32], Ok(()), &NeverCancel);
            assert_eq!(session.take_refusal().map(|r| r.error), refusal);
            assert_eq!(wire.protected, refusal.is_none());
            assert!(!store.in_transaction());
            let result = decode(&KEY, &wire.last).unwrap();
            let after = installed(&mut store).unwrap();
            if refusal.is_some() {
                assert_eq!(result.op, Op::Refused);
                assert_eq!(before, after);
            } else {
                assert_eq!((result.op, result.value), (Op::Ack, 1));
                let info = inspect_archive(archive, PoolTarget::Aarch64LinuxLlsc, None, &mut [0; 4096], &NeverCancel).unwrap();
                assert_eq!((after.unwrap().current.generation, after.unwrap().current.root_sha256), (1, info.root()));
                if before.is_some() { assert_eq!(before, after); }
            }
        };
        for (archive, error) in bad { upload(&archive, Some(error)); }
        upload(&valid, None);
        upload(&valid, None);
    }

    #[test]
    fn pool_refusal_names_the_byte_and_the_cause() {
        use crate::jit_cache_pack::ArchiveError;
        use crate::store::{workspace_len, Store, STORE_BLOCK_SIZE};
        use pool::{decode, encode, Op, Port, Session, MAX_PACKET};
        struct Wire(Vec<Vec<u8>>);
        impl Port for Wire {
            fn recv(&mut self, _: &mut [u8; MAX_PACKET]) -> Option<usize> { None }
            fn send(&mut self, bytes: &[u8]) { self.0.push(bytes.to_vec()); }
            fn progress(&mut self) {}
            fn protect(&mut self) -> Result<(), ArchiveError> { Ok(()) }
        }
        let key = [9; 32];
        let mut disk = vec![0; 256 * STORE_BLOCK_SIZE];
        let mut work = vec![0; workspace_len(256)];
        let mut store = Store::format(&mut disk[..], &mut work).unwrap();
        let (mut session, mut wire, mut buf) = (Session::default(), Wire(Vec::new()), [0; MAX_PACKET]);
        let hello = encode(&mut buf, &key, Op::Hello, &[0; 32], 4096, &[5; 32]).unwrap().to_vec();
        session.handle(&mut store, &mut wire, &key, decode(&key, &hello).unwrap(), 1, [3; 32], Ok(()), &crate::pool_wire::NeverCancel);
        let ack = decode(&key, &wire.0[0]).unwrap();
        assert_eq!(ack.op, Op::Ack);
        assert_eq!(session.take_refusal(), None, "an offer is no refusal");
        let token: [u8; 32] = ack.body.try_into().unwrap();
        let data = encode(&mut buf, &key, Op::Data, &token, 0, &[0xa5; 512]).unwrap().to_vec();
        session.handle(&mut store, &mut wire, &key, decode(&key, &data).unwrap(), 1, [4; 32], Ok(()), &crate::pool_wire::NeverCancel);
        let refused = decode(&key, wire.0.last().unwrap()).unwrap();
        assert_eq!((refused.op, refused.value), (Op::Refused, OtaStatus::BadDigest as u64));
        let refusal = session.take_refusal().unwrap();
        assert_eq!((refusal.at, refusal.of), (512, 4096));
        assert!(matches!(refusal.error, ArchiveError::Wire(_)), "{refusal}");
        assert!(std::format!("{refusal}").starts_with("refused at byte 512 of 4096: Wire(BadMagic"), "{refusal}");
        assert_eq!(session.take_refusal(), None, "each refusal is reported once");
    }
}
