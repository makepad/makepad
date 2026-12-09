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

    fn compress(state: &mut [u32; 8], block: &[u8; 64]) {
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
    }

    pub fn update(&mut self, mut data: &[u8]) {
        self.total_len += data.len() as u64;
        if self.block_len > 0 {
            let take = (64 - self.block_len).min(data.len());
            self.block[self.block_len..self.block_len + take].copy_from_slice(&data[..take]);
            self.block_len += take;
            data = &data[take..];
            if self.block_len < 64 {
                return;
            }
            let block = self.block;
            Self::compress(&mut self.state, &block);
            self.block_len = 0;
        }
        let mut chunks = data.chunks_exact(64);
        for chunk in &mut chunks {
            let mut block = [0u8; 64];
            block.copy_from_slice(chunk);
            Self::compress(&mut self.state, &block);
        }
        let rest = chunks.remainder();
        self.block[..rest.len()].copy_from_slice(rest);
        self.block_len = rest.len();
    }

    pub fn finalize(mut self) -> [u8; 32] {
        let bit_len = self.total_len * 8;
        let mut pad = [0u8; 72];
        pad[0] = 0x80;
        let pad_len = if self.block_len < 56 { 56 - self.block_len } else { 120 - self.block_len };
        pad[pad_len..pad_len + 8].copy_from_slice(&bit_len.to_be_bytes());
        self.update(&pad[..pad_len + 8]);
        let mut out = [0u8; 32];
        for (i, s) in self.state.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&s.to_be_bytes());
        }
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
}

pub const REBOOT_STOCK_PAYLOAD: &[u8] = b"REVERT_STOCK_RIGOL\0";

impl PushKind {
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

/// A whole frame in one buffer (a UDP datagram, or a reassembled chunk stream): checks magic,
/// version, header CRC-32, the payload length and its SHA-256, and returns header and payload.
pub fn verify_frame(frame: &[u8]) -> Result<(OtaHeader, &[u8]), OtaStatus> {
    let Some((head, payload)) = frame.split_first_chunk::<OTA_HEADER_LEN>() else { return Err(OtaStatus::BadMagicOrVersion) };
    let header = OtaHeader::from_bytes(head);
    if header.magic != OTA_MAGIC || header.version != OTA_VERSION {
        return Err(OtaStatus::BadMagicOrVersion);
    }
    if header.header_crc32 != header.compute_crc32() {
        return Err(OtaStatus::BadHeaderCrc);
    }
    if header.payload_len as usize != payload.len() {
        return Err(OtaStatus::BadMagicOrVersion);
    }
    if Sha256::digest(payload) != header.sha256 {
        return Err(OtaStatus::BadDigest);
    }
    Ok((header, payload))
}

/// The payload of a `PushKind::JitSourcePatch`: `path_len: u16`, the path, then the source.
pub fn split_patch_payload(payload: &[u8]) -> Option<(&[u8], &[u8])> {
    let (len, rest) = payload.split_first_chunk::<2>()?;
    let path_len = usize::from(u16::from_le_bytes(*len));
    (path_len != 0 && path_len <= rest.len()).then(|| rest.split_at(path_len))
}

pub const DEFAULT_JIT_KEY: &str = "/sys/makepad-jit.elf";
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

/// What the safe-mode responder hands the patch service with each source patch, ahead of the
/// payload bytes: who to answer, and with which sequence number.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OtaPatchMeta {
    pub seq: u32,
    pub peer_ip: [u8; 4],
    pub peer_mac: [u8; 6],
    pub peer_port: u16,
}

impl OtaPatchMeta {
    pub const LEN: usize = 16;

    pub fn to_bytes(&self) -> [u8; Self::LEN] {
        let mut b = [0u8; Self::LEN];
        b[0..4].copy_from_slice(&self.seq.to_le_bytes());
        b[4..8].copy_from_slice(&self.peer_ip);
        b[8..14].copy_from_slice(&self.peer_mac);
        b[14..16].copy_from_slice(&self.peer_port.to_le_bytes());
        b
    }

    pub fn from_bytes(b: &[u8; Self::LEN]) -> Self {
        Self {
            seq: u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
            peer_ip: [b[4], b[5], b[6], b[7]],
            peer_mac: [b[8], b[9], b[10], b[11], b[12], b[13]],
            peer_port: u16::from_le_bytes([b[14], b[15]]),
        }
    }
}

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

#[cfg(test)]
mod tests {
    use super::*;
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
        assert_eq!(PushKind::from_u16(12), None);
        assert_eq!(split_store_put(b"\x02\0\0\0/k\xff"), Some(("/k", &b"\xff"[..])));
        assert_eq!(split_store_put(b"\x02\0\0\0/k"), Some(("/k", &[][..])));
        for invalid in [&b"\x01\0"[..], b"\0\0\0\0x", b"\x03\0\0\0/x", b"\x01\0\0\0\xff"] {
            assert!(split_store_put(invalid).is_none());
        }
        for kind in [PushKind::StorePut, PushKind::StartJit, PushKind::CommitSlot, PushKind::KernelSlotStage, PushKind::RebootStock] {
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
        assert_eq!(OtaStatus::from_u16(OtaStatus::ChunkAck as u16), OtaStatus::ChunkAck);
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
}
