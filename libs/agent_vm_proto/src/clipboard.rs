//! Framed binary clipboard synchronization protocol over `virtio-vsock` port `5002`.
//!
//! Wire layout (all integers little-endian, 36-byte fixed header + payload):
//! ```text
//! magic "MKPC" (4) | version u16 | tag u8 | flags u8 |
//! generation u64 | content_hash u64 | origin_nonce u64 | payload_len u32 | payload
//! ```
//!
//! Byte-for-byte identical to `os/makepad_os/wm/src/clipboard_vsock.rs`. Untrusted peers are
//! strictly bounded at [`CLIP_MAX_FRAME_BYTES`] (16 MiB payload + 4 KiB header slack) with
//! immediate header rejection before buffering oversized frames.
#![forbid(unsafe_code)]

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;

pub const VSOCK_CLIPBOARD_PORT: u32 = 5002;
pub const CLIP_WIRE_MAGIC: [u8; 4] = *b"MKPC";
pub const CLIP_WIRE_VERSION: u16 = 1;
pub const CLIP_WIRE_HEADER_BYTES: usize = 36;
pub const CLIP_MAX_PAYLOAD_DATA: usize = 16 * 1024 * 1024;
pub const CLIP_MAX_FRAME_BYTES: usize = CLIP_MAX_PAYLOAD_DATA + 4096;
pub const CLIP_MAX_MIME_ENTRIES: usize = 16;
pub const CLIP_MAX_MIME_NAME_BYTES: usize = 128;

/// `ClipWireHeader::flags` bit 0: 0 = system clipboard, 1 = primary selection.
pub const CLIP_FLAG_PRIMARY: u8 = 1;

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClipWireTag {
    /// Announce new generation + available MIME names + content_hash (lazy transfer).
    Announce = 1,
    /// Request specific MIME representations (or all if empty).
    RequestData = 2,
    /// Full or filtered clipboard payload response / push.
    Data = 3,
    /// Clear clipboard.
    Clear = 4,
    /// Error / rejection (e.g., payload > 16 MiB).
    Reject = 5,
}

impl ClipWireTag {
    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::Announce),
            2 => Some(Self::RequestData),
            3 => Some(Self::Data),
            4 => Some(Self::Clear),
            5 => Some(Self::Reject),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClipWireHeader {
    pub tag: ClipWireTag,
    /// Bit 0: primary selection (`0` = clipboard, `1` = primary).
    pub flags: u8,
    pub generation: u64,
    pub content_hash: u64,
    /// Per-peer random/monotonic nonce preventing Host <-> VM echo loops.
    pub origin_nonce: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClipWireMsg {
    Announce { hdr: ClipWireHeader, mimes: Vec<String> },
    RequestData { hdr: ClipWireHeader, wanted_mimes: Vec<String> },
    Data { hdr: ClipWireHeader, entries: Vec<(String, Vec<u8>)> },
    Clear { hdr: ClipWireHeader },
    Reject { hdr: ClipWireHeader, reason: String },
}

impl ClipWireMsg {
    pub fn header(&self) -> &ClipWireHeader {
        match self {
            Self::Announce { hdr, .. }
            | Self::RequestData { hdr, .. }
            | Self::Data { hdr, .. }
            | Self::Clear { hdr }
            | Self::Reject { hdr, .. } => hdr,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClipWireError {
    BadMagic([u8; 4]),
    BadVersion(u16),
    UnknownTag(u8),
    FrameTooLarge { size: usize, max: usize },
    Truncated,
    TrailingBytes(usize),
    BadUtf8,
    TooManyEntries(usize),
}

impl fmt::Display for ClipWireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadMagic(m) => write!(f, "bad clipboard wire magic {m:02x?}"),
            Self::BadVersion(v) => write!(f, "unsupported clipboard wire version {v}"),
            Self::UnknownTag(t) => write!(f, "unknown clipboard wire tag {t}"),
            Self::FrameTooLarge { size, max } => {
                write!(f, "clipboard frame of {size} bytes exceeds limit {max}")
            }
            Self::Truncated => write!(f, "truncated clipboard frame payload"),
            Self::TrailingBytes(n) => write!(f, "{n} trailing bytes after clipboard message"),
            Self::BadUtf8 => write!(f, "clipboard wire string is not valid UTF-8"),
            Self::TooManyEntries(n) => {
                write!(f, "clipboard message has {n} entries (max {CLIP_MAX_MIME_ENTRIES})")
            }
        }
    }
}

#[cfg(feature = "std")]
impl std::error::Error for ClipWireError {}

fn put_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn put_bytes(out: &mut Vec<u8>, bytes: &[u8]) -> Result<(), ClipWireError> {
    let len = u32::try_from(bytes.len()).map_err(|_| ClipWireError::FrameTooLarge {
        size: bytes.len(),
        max: CLIP_MAX_FRAME_BYTES,
    })?;
    put_u32(out, len);
    out.extend_from_slice(bytes);
    Ok(())
}

/// Encode one [`ClipWireMsg`] into a framed `MKPC` v1 byte vector.
pub fn encode_clip_frame(msg: &ClipWireMsg) -> Result<Vec<u8>, ClipWireError> {
    let mut payload = Vec::new();
    let hdr = msg.header();
    match msg {
        ClipWireMsg::Announce { mimes, .. } => {
            if mimes.len() > CLIP_MAX_MIME_ENTRIES {
                return Err(ClipWireError::TooManyEntries(mimes.len()));
            }
            put_u32(&mut payload, mimes.len() as u32);
            for m in mimes {
                if m.len() > CLIP_MAX_MIME_NAME_BYTES {
                    return Err(ClipWireError::FrameTooLarge {
                        size: m.len(),
                        max: CLIP_MAX_MIME_NAME_BYTES,
                    });
                }
                put_bytes(&mut payload, m.as_bytes())?;
            }
        }
        ClipWireMsg::RequestData { wanted_mimes, .. } => {
            if wanted_mimes.len() > CLIP_MAX_MIME_ENTRIES {
                return Err(ClipWireError::TooManyEntries(wanted_mimes.len()));
            }
            put_u32(&mut payload, wanted_mimes.len() as u32);
            for m in wanted_mimes {
                if m.len() > CLIP_MAX_MIME_NAME_BYTES {
                    return Err(ClipWireError::FrameTooLarge {
                        size: m.len(),
                        max: CLIP_MAX_MIME_NAME_BYTES,
                    });
                }
                put_bytes(&mut payload, m.as_bytes())?;
            }
        }
        ClipWireMsg::Data { entries, .. } => {
            if entries.len() > CLIP_MAX_MIME_ENTRIES {
                return Err(ClipWireError::TooManyEntries(entries.len()));
            }
            put_u32(&mut payload, entries.len() as u32);
            let mut sum = 0usize;
            for (mime, bytes) in entries {
                if mime.len() > CLIP_MAX_MIME_NAME_BYTES {
                    return Err(ClipWireError::FrameTooLarge {
                        size: mime.len(),
                        max: CLIP_MAX_MIME_NAME_BYTES,
                    });
                }
                sum = sum.checked_add(bytes.len()).ok_or(ClipWireError::FrameTooLarge {
                    size: usize::MAX,
                    max: CLIP_MAX_PAYLOAD_DATA,
                })?;
                if sum > CLIP_MAX_PAYLOAD_DATA {
                    return Err(ClipWireError::FrameTooLarge {
                        size: sum,
                        max: CLIP_MAX_PAYLOAD_DATA,
                    });
                }
                put_bytes(&mut payload, mime.as_bytes())?;
                put_bytes(&mut payload, bytes)?;
            }
        }
        ClipWireMsg::Clear { .. } => {}
        ClipWireMsg::Reject { reason, .. } => {
            put_bytes(&mut payload, reason.as_bytes())?;
        }
    }

    let total = CLIP_WIRE_HEADER_BYTES
        .checked_add(payload.len())
        .ok_or(ClipWireError::FrameTooLarge {
            size: usize::MAX,
            max: CLIP_MAX_FRAME_BYTES,
        })?;
    if total > CLIP_MAX_FRAME_BYTES {
        return Err(ClipWireError::FrameTooLarge {
            size: total,
            max: CLIP_MAX_FRAME_BYTES,
        });
    }

    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(&CLIP_WIRE_MAGIC);
    out.extend_from_slice(&CLIP_WIRE_VERSION.to_le_bytes());
    out.push(hdr.tag as u8);
    out.push(hdr.flags);
    out.extend_from_slice(&hdr.generation.to_le_bytes());
    out.extend_from_slice(&hdr.content_hash.to_le_bytes());
    out.extend_from_slice(&hdr.origin_nonce.to_le_bytes());
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(&payload);
    Ok(out)
}

struct PayloadReader<'a> {
    buf: &'a [u8],
}

impl<'a> PayloadReader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], ClipWireError> {
        if self.buf.len() < n {
            return Err(ClipWireError::Truncated);
        }
        let (head, tail) = self.buf.split_at(n);
        self.buf = tail;
        Ok(head)
    }

    fn u32(&mut self) -> Result<u32, ClipWireError> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn bytes(&mut self) -> Result<Vec<u8>, ClipWireError> {
        let len = self.u32()? as usize;
        Ok(self.take(len)?.to_vec())
    }

    fn string(&mut self, max_len: usize) -> Result<String, ClipWireError> {
        let len = self.u32()? as usize;
        if len > max_len {
            return Err(ClipWireError::FrameTooLarge { size: len, max: max_len });
        }
        let raw = self.take(len)?;
        String::from_utf8(raw.to_vec()).map_err(|_| ClipWireError::BadUtf8)
    }

    fn finish(self) -> Result<(), ClipWireError> {
        if self.buf.is_empty() {
            Ok(())
        } else {
            Err(ClipWireError::TrailingBytes(self.buf.len()))
        }
    }
}

fn parse_header(
    raw: &[u8],
    max_frame_bytes: usize,
) -> Result<(ClipWireHeader, usize), ClipWireError> {
    let magic = [raw[0], raw[1], raw[2], raw[3]];
    if magic != CLIP_WIRE_MAGIC {
        return Err(ClipWireError::BadMagic(magic));
    }
    let version = u16::from_le_bytes([raw[4], raw[5]]);
    if version != CLIP_WIRE_VERSION {
        return Err(ClipWireError::BadVersion(version));
    }
    let tag = ClipWireTag::from_u8(raw[6]).ok_or(ClipWireError::UnknownTag(raw[6]))?;
    let flags = raw[7];
    let generation = u64::from_le_bytes([
        raw[8], raw[9], raw[10], raw[11], raw[12], raw[13], raw[14], raw[15],
    ]);
    let content_hash = u64::from_le_bytes([
        raw[16], raw[17], raw[18], raw[19], raw[20], raw[21], raw[22], raw[23],
    ]);
    let origin_nonce = u64::from_le_bytes([
        raw[24], raw[25], raw[26], raw[27], raw[28], raw[29], raw[30], raw[31],
    ]);
    let payload_len = u32::from_le_bytes([raw[32], raw[33], raw[34], raw[35]]) as usize;
    let total = CLIP_WIRE_HEADER_BYTES
        .checked_add(payload_len)
        .ok_or(ClipWireError::FrameTooLarge {
            size: usize::MAX,
            max: max_frame_bytes,
        })?;
    if total > max_frame_bytes {
        return Err(ClipWireError::FrameTooLarge {
            size: total,
            max: max_frame_bytes,
        });
    }
    Ok((
        ClipWireHeader {
            tag,
            flags,
            generation,
            content_hash,
            origin_nonce,
        },
        payload_len,
    ))
}

/// Streaming incremental decoder safe against arbitrary TCP/vsock fragmentation.
#[derive(Clone, Debug)]
pub struct ClipFrameDecoder {
    buf: Vec<u8>,
    max_frame_bytes: usize,
}

impl Default for ClipFrameDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl ClipFrameDecoder {
    pub fn new() -> Self {
        Self {
            buf: Vec::new(),
            max_frame_bytes: CLIP_MAX_FRAME_BYTES,
        }
    }

    pub fn push(&mut self, chunk: &[u8]) -> Result<(), ClipWireError> {
        let new_len = self
            .buf
            .len()
            .checked_add(chunk.len())
            .ok_or(ClipWireError::FrameTooLarge {
                size: usize::MAX,
                max: self.max_frame_bytes,
            })?;
        let hard_cap = self.max_frame_bytes.saturating_mul(2);
        if new_len > hard_cap {
            return Err(ClipWireError::FrameTooLarge {
                size: new_len,
                max: self.max_frame_bytes,
            });
        }
        self.buf.extend_from_slice(chunk);
        if self.buf.len() >= CLIP_WIRE_HEADER_BYTES {
            let _ = parse_header(&self.buf[..CLIP_WIRE_HEADER_BYTES], self.max_frame_bytes)?;
        }
        Ok(())
    }

    pub fn next_frame(&mut self) -> Result<Option<ClipWireMsg>, ClipWireError> {
        if self.buf.len() < CLIP_WIRE_HEADER_BYTES {
            return Ok(None);
        }
        let (hdr, payload_len) =
            parse_header(&self.buf[..CLIP_WIRE_HEADER_BYTES], self.max_frame_bytes)?;
        let total = CLIP_WIRE_HEADER_BYTES + payload_len;
        if self.buf.len() < total {
            return Ok(None);
        }

        let mut r = PayloadReader {
            buf: &self.buf[CLIP_WIRE_HEADER_BYTES..total],
        };
        let msg = match hdr.tag {
            ClipWireTag::Announce => {
                let count = r.u32()? as usize;
                if count > CLIP_MAX_MIME_ENTRIES {
                    return Err(ClipWireError::TooManyEntries(count));
                }
                let mut mimes = Vec::with_capacity(count);
                for _ in 0..count {
                    mimes.push(r.string(CLIP_MAX_MIME_NAME_BYTES)?);
                }
                r.finish()?;
                ClipWireMsg::Announce { hdr, mimes }
            }
            ClipWireTag::RequestData => {
                let count = r.u32()? as usize;
                if count > CLIP_MAX_MIME_ENTRIES {
                    return Err(ClipWireError::TooManyEntries(count));
                }
                let mut wanted_mimes = Vec::with_capacity(count);
                for _ in 0..count {
                    wanted_mimes.push(r.string(CLIP_MAX_MIME_NAME_BYTES)?);
                }
                r.finish()?;
                ClipWireMsg::RequestData { hdr, wanted_mimes }
            }
            ClipWireTag::Data => {
                let count = r.u32()? as usize;
                if count > CLIP_MAX_MIME_ENTRIES {
                    return Err(ClipWireError::TooManyEntries(count));
                }
                let mut entries = Vec::with_capacity(count);
                let mut sum = 0usize;
                for _ in 0..count {
                    let mime = r.string(CLIP_MAX_MIME_NAME_BYTES)?;
                    let bytes = r.bytes()?;
                    sum = sum.checked_add(bytes.len()).ok_or(ClipWireError::FrameTooLarge {
                        size: usize::MAX,
                        max: CLIP_MAX_PAYLOAD_DATA,
                    })?;
                    if sum > CLIP_MAX_PAYLOAD_DATA {
                        return Err(ClipWireError::FrameTooLarge {
                            size: sum,
                            max: CLIP_MAX_PAYLOAD_DATA,
                        });
                    }
                    entries.push((mime, bytes));
                }
                r.finish()?;
                ClipWireMsg::Data { hdr, entries }
            }
            ClipWireTag::Clear => {
                r.finish()?;
                ClipWireMsg::Clear { hdr }
            }
            ClipWireTag::Reject => {
                let reason = r.string(1024)?;
                r.finish()?;
                ClipWireMsg::Reject { hdr, reason }
            }
        };

        self.buf.drain(..total);
        Ok(Some(msg))
    }
}

/// Anti-echo filter helper for Linux-VM guest clipboard daemons speaking `vsock:5002`.
#[derive(Clone, Copy, Debug)]
pub struct ClipEchoGuard {
    local_nonce: u64,
    last_synced_hash: u64,
}

impl ClipEchoGuard {
    pub const fn new(local_nonce: u64) -> Self {
        Self {
            local_nonce,
            last_synced_hash: 0,
        }
    }

    pub const fn local_nonce(&self) -> u64 {
        self.local_nonce
    }

    pub fn should_ignore_remote(&self, hdr: &ClipWireHeader) -> bool {
        hdr.origin_nonce == self.local_nonce || hdr.content_hash == self.last_synced_hash
    }

    pub fn record_synced(&mut self, content_hash: u64) {
        self.last_synced_hash = content_hash;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    #[test]
    fn clipboard_vsock_5002_framing_fragmentation_and_anti_echo() {
        assert_eq!(VSOCK_CLIPBOARD_PORT, 5002);

        let msgs = vec![
            ClipWireMsg::Announce {
                hdr: ClipWireHeader {
                    tag: ClipWireTag::Announce,
                    flags: 0,
                    generation: 1,
                    content_hash: 0x1234_5678_9ABC_DEF0,
                    origin_nonce: 0x1111_2222_3333_4444,
                },
                mimes: vec!["text/plain;charset=utf-8".into(), "text/html".into()],
            },
            ClipWireMsg::RequestData {
                hdr: ClipWireHeader {
                    tag: ClipWireTag::RequestData,
                    flags: 0,
                    generation: 1,
                    content_hash: 0x1234_5678_9ABC_DEF0,
                    origin_nonce: 0xAAAA_BBBB_CCCC_DDDD,
                },
                wanted_mimes: vec!["text/plain;charset=utf-8".into()],
            },
            ClipWireMsg::Data {
                hdr: ClipWireHeader {
                    tag: ClipWireTag::Data,
                    flags: CLIP_FLAG_PRIMARY,
                    generation: 2,
                    content_hash: 0xFEED_FACE_CAFE_BABE,
                    origin_nonce: 0x1111_2222_3333_4444,
                },
                entries: vec![
                    ("text/plain;charset=utf-8".into(), b"hello vm".to_vec()),
                    ("image/png".into(), vec![0x89, b'P', b'N', b'G']),
                ],
            },
            ClipWireMsg::Clear {
                hdr: ClipWireHeader {
                    tag: ClipWireTag::Clear,
                    flags: 0,
                    generation: 3,
                    content_hash: 0,
                    origin_nonce: 0xAAAA_BBBB_CCCC_DDDD,
                },
            },
        ];

        let mut wire = Vec::new();
        for m in &msgs {
            wire.extend_from_slice(&encode_clip_frame(m).unwrap());
        }

        // 1-byte and 7-byte chunked fragmentation reassembly
        for chunk_size in [1usize, 7usize] {
            let mut dec = ClipFrameDecoder::new();
            let mut decoded = Vec::new();
            for chunk in wire.chunks(chunk_size) {
                dec.push(chunk).unwrap();
                while let Some(m) = dec.next_frame().unwrap() {
                    decoded.push(m);
                }
            }
            assert_eq!(decoded, msgs, "mismatch for chunk_size={chunk_size}");
        }

        // Anti-echo guard ignores matching origin_nonce OR matching content_hash
        let mut host_guard = ClipEchoGuard::new(0x1111_2222_3333_4444);
        host_guard.record_synced(0xFEED_FACE_CAFE_BABE);
        assert!(host_guard.should_ignore_remote(msgs[0].header())); // same nonce
        assert!(host_guard.should_ignore_remote(&ClipWireHeader {
            tag: ClipWireTag::Data,
            flags: 0,
            generation: 5,
            content_hash: 0xFEED_FACE_CAFE_BABE,
            origin_nonce: 0x9999_8888_7777_6666,
        })); // same hash
        assert!(!host_guard.should_ignore_remote(&ClipWireHeader {
            tag: ClipWireTag::Data,
            flags: 0,
            generation: 6,
            content_hash: 0x0102_0304_0506_0708,
            origin_nonce: 0x9999_8888_7777_6666,
        }));

        // Oversized frame (> 16 MiB + 4 KiB) errors immediately upon header push
        let mut bad_hdr = Vec::with_capacity(CLIP_WIRE_HEADER_BYTES);
        bad_hdr.extend_from_slice(&CLIP_WIRE_MAGIC);
        bad_hdr.extend_from_slice(&CLIP_WIRE_VERSION.to_le_bytes());
        bad_hdr.push(ClipWireTag::Data as u8);
        bad_hdr.push(0);
        bad_hdr.extend_from_slice(&1u64.to_le_bytes());
        bad_hdr.extend_from_slice(&2u64.to_le_bytes());
        bad_hdr.extend_from_slice(&3u64.to_le_bytes());
        bad_hdr.extend_from_slice(&((CLIP_MAX_FRAME_BYTES as u32) + 1).to_le_bytes());
        let mut dec = ClipFrameDecoder::new();
        assert!(matches!(
            dec.push(&bad_hdr),
            Err(ClipWireError::FrameTooLarge { .. })
        ));
    }
}
