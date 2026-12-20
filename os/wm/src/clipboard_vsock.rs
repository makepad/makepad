//! Linux-VM `vsock:5002` clipboard synchronization state machine and zero-dependency wire codec.
//!
//! Wire format is byte-for-byte identical to `libs/agent_vm_proto/src/clipboard.rs` (`MKPC` v1,
//! 36-byte fixed header, hard 16 MiB + 4 KiB frame limit) while keeping `makepad-os-wm` strictly
//! zero-dependency so it compiles on-device under Relax JIT.
#![forbid(unsafe_code)]

#[cfg(all(feature = "no_std", not(test)))]
use alloc::{string::{String, ToString}, vec::Vec};
use crate::clipboard::{
    ClipboardEntry, ClipboardError, ClipboardMime, ClipboardOrigin, ClipboardService,
    ClipboardSlot, MAX_CLIPBOARD_BYTES, MAX_MIME_ENTRIES, MAX_MIME_NAME_BYTES,
};

pub const VSOCK_CLIPBOARD_PORT: u32 = 5002;
pub const CLIP_WIRE_MAGIC: [u8; 4] = *b"MKPC";
pub const CLIP_WIRE_VERSION: u16 = 1;
pub const CLIP_WIRE_HEADER_BYTES: usize = 36;
pub const CLIP_MAX_FRAME_BYTES: usize = 16 * 1024 * 1024 + 4096;
pub const CLIP_FLAG_PRIMARY: u8 = 1;

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClipWireTag {
    Announce = 1,
    RequestData = 2,
    Data = 3,
    Clear = 4,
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
    pub flags: u8,
    pub generation: u64,
    pub content_hash: u64,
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
    Clipboard(ClipboardError),
}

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

/// Encode one `ClipWireMsg` into a length-prefixed `MKPC` v1 wire frame.
pub fn encode_clip_frame(msg: &ClipWireMsg) -> Result<Vec<u8>, ClipWireError> {
    let mut payload = Vec::new();
    let hdr = msg.header();
    match msg {
        ClipWireMsg::Announce { mimes, .. } => {
            if mimes.len() > MAX_MIME_ENTRIES {
                return Err(ClipWireError::TooManyEntries(mimes.len()));
            }
            put_u32(&mut payload, mimes.len() as u32);
            for m in mimes {
                put_bytes(&mut payload, m.as_bytes())?;
            }
        }
        ClipWireMsg::RequestData { wanted_mimes, .. } => {
            if wanted_mimes.len() > MAX_MIME_ENTRIES {
                return Err(ClipWireError::TooManyEntries(wanted_mimes.len()));
            }
            put_u32(&mut payload, wanted_mimes.len() as u32);
            for m in wanted_mimes {
                put_bytes(&mut payload, m.as_bytes())?;
            }
        }
        ClipWireMsg::Data { entries, .. } => {
            if entries.len() > MAX_MIME_ENTRIES {
                return Err(ClipWireError::TooManyEntries(entries.len()));
            }
            put_u32(&mut payload, entries.len() as u32);
            let mut data_sum = 0usize;
            for (mime, bytes) in entries {
                data_sum = data_sum.checked_add(bytes.len()).ok_or(
                    ClipWireError::FrameTooLarge {
                        size: usize::MAX,
                        max: MAX_CLIPBOARD_BYTES,
                    },
                )?;
                if data_sum > MAX_CLIPBOARD_BYTES {
                    return Err(ClipWireError::FrameTooLarge {
                        size: data_sum,
                        max: MAX_CLIPBOARD_BYTES,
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

    let frame_len = CLIP_WIRE_HEADER_BYTES
        .checked_add(payload.len())
        .ok_or(ClipWireError::FrameTooLarge {
            size: usize::MAX,
            max: CLIP_MAX_FRAME_BYTES,
        })?;
    if frame_len > CLIP_MAX_FRAME_BYTES {
        return Err(ClipWireError::FrameTooLarge {
            size: frame_len,
            max: CLIP_MAX_FRAME_BYTES,
        });
    }

    let mut out = Vec::with_capacity(frame_len);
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

struct SliceReader<'a> {
    buf: &'a [u8],
}

impl<'a> SliceReader<'a> {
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

fn parse_header(raw: &[u8], max_frame_bytes: usize) -> Result<(ClipWireHeader, usize), ClipWireError> {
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
    let generation = u64::from_le_bytes(raw[8..16].try_into().unwrap());
    let content_hash = u64::from_le_bytes(raw[16..24].try_into().unwrap());
    let origin_nonce = u64::from_le_bytes(raw[24..32].try_into().unwrap());
    let payload_len = u32::from_le_bytes(raw[32..36].try_into().unwrap()) as usize;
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

/// Streaming incremental decoder safe against arbitrary `vsock`/TCP chunk fragmentation.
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

    /// Append bytes from the transport and validate the pending header eagerly so oversized
    /// frames fail immediately before buffering untrusted payloads.
    pub fn push(&mut self, chunk: &[u8]) -> Result<(), ClipWireError> {
        let new_len = self.buf.len().checked_add(chunk.len()).ok_or(
            ClipWireError::FrameTooLarge {
                size: usize::MAX,
                max: self.max_frame_bytes,
            },
        )?;
        let cap_limit = self.max_frame_bytes.saturating_mul(2);
        if new_len > cap_limit {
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

    /// Decode the next complete frame if buffered, leaving any remainder for subsequent calls.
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

        let mut r = SliceReader {
            buf: &self.buf[CLIP_WIRE_HEADER_BYTES..total],
        };
        let msg = match hdr.tag {
            ClipWireTag::Announce => {
                let count = r.u32()? as usize;
                if count > MAX_MIME_ENTRIES {
                    return Err(ClipWireError::TooManyEntries(count));
                }
                let mut mimes = Vec::with_capacity(count);
                for _ in 0..count {
                    mimes.push(r.string(MAX_MIME_NAME_BYTES)?);
                }
                r.finish()?;
                ClipWireMsg::Announce { hdr, mimes }
            }
            ClipWireTag::RequestData => {
                let count = r.u32()? as usize;
                if count > MAX_MIME_ENTRIES {
                    return Err(ClipWireError::TooManyEntries(count));
                }
                let mut wanted_mimes = Vec::with_capacity(count);
                for _ in 0..count {
                    wanted_mimes.push(r.string(MAX_MIME_NAME_BYTES)?);
                }
                r.finish()?;
                ClipWireMsg::RequestData { hdr, wanted_mimes }
            }
            ClipWireTag::Data => {
                let count = r.u32()? as usize;
                if count > MAX_MIME_ENTRIES {
                    return Err(ClipWireError::TooManyEntries(count));
                }
                let mut entries = Vec::with_capacity(count);
                let mut total_data = 0usize;
                for _ in 0..count {
                    let mime = r.string(MAX_MIME_NAME_BYTES)?;
                    let bytes = r.bytes()?;
                    total_data = total_data.checked_add(bytes.len()).ok_or(
                        ClipWireError::FrameTooLarge {
                            size: usize::MAX,
                            max: MAX_CLIPBOARD_BYTES,
                        },
                    )?;
                    if total_data > MAX_CLIPBOARD_BYTES {
                        return Err(ClipWireError::FrameTooLarge {
                            size: total_data,
                            max: MAX_CLIPBOARD_BYTES,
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

/// Host <-> Linux-VM `vsock:5002` anti-echo clipboard synchronizer.
#[derive(Clone, Debug)]
pub struct ClipboardVsockSync {
    local_nonce: u64,
    sync_enabled: bool,
    last_synced_hash: [u64; 2],
    decoder: ClipFrameDecoder,
}

impl ClipboardVsockSync {
    pub fn new(local_nonce: u64) -> Self {
        Self {
            local_nonce,
            sync_enabled: true,
            last_synced_hash: [0, 0],
            decoder: ClipFrameDecoder::new(),
        }
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        self.sync_enabled = enabled;
    }

    pub fn local_nonce(&self) -> u64 {
        self.local_nonce
    }

    fn slot_idx(slot: ClipboardSlot) -> usize {
        match slot {
            ClipboardSlot::Clipboard => 0,
            ClipboardSlot::PrimarySelection => 1,
        }
    }

    fn slot_flags(slot: ClipboardSlot) -> u8 {
        match slot {
            ClipboardSlot::Clipboard => 0,
            ClipboardSlot::PrimarySelection => CLIP_FLAG_PRIMARY,
        }
    }

    fn flags_to_slot(flags: u8) -> ClipboardSlot {
        if flags & CLIP_FLAG_PRIMARY != 0 {
            ClipboardSlot::PrimarySelection
        } else {
            ClipboardSlot::Clipboard
        }
    }

    /// Emit `Announce` (or `Clear`) to the VM after a local clipboard change.
    /// Suppresses echoes from `LinuxVmVsock` origin or matching `last_synced_hash`.
    pub fn on_local_change(
        &mut self,
        service: &ClipboardService,
        slot: ClipboardSlot,
    ) -> Option<ClipWireMsg> {
        if !self.sync_enabled {
            return None;
        }
        let snap = service
            .get(slot, ClipboardOrigin::WmSystem, None, true)
            .ok()?;
        if snap.origin == ClipboardOrigin::LinuxVmVsock {
            return None;
        }
        let idx = Self::slot_idx(slot);
        if snap.content_hash == self.last_synced_hash[idx] {
            return None;
        }
        self.last_synced_hash[idx] = snap.content_hash;
        let flags = Self::slot_flags(slot);
        if snap.entries.is_empty() {
            Some(ClipWireMsg::Clear {
                hdr: ClipWireHeader {
                    tag: ClipWireTag::Clear,
                    flags,
                    generation: snap.generation,
                    content_hash: snap.content_hash,
                    origin_nonce: self.local_nonce,
                },
            })
        } else {
            Some(ClipWireMsg::Announce {
                hdr: ClipWireHeader {
                    tag: ClipWireTag::Announce,
                    flags,
                    generation: snap.generation,
                    content_hash: snap.content_hash,
                    origin_nonce: self.local_nonce,
                },
                mimes: snap.entries.iter().map(|e| e.mime.as_str().to_string()).collect(),
            })
        }
    }

    /// Build a `Data` message for a slot, optionally filtered by `wanted_mimes` (empty = all).
    pub fn build_data_msg(
        &self,
        service: &ClipboardService,
        slot: ClipboardSlot,
        wanted_mimes: &[String],
    ) -> Option<ClipWireMsg> {
        let snap = service
            .get(slot, ClipboardOrigin::WmSystem, None, true)
            .ok()?;
        let entries: Vec<(String, Vec<u8>)> = snap
            .entries
            .iter()
            .filter(|e| {
                wanted_mimes.is_empty() || wanted_mimes.iter().any(|w| w == e.mime.as_str())
            })
            .map(|e| (e.mime.as_str().to_string(), e.bytes.clone()))
            .collect();
        Some(ClipWireMsg::Data {
            hdr: ClipWireHeader {
                tag: ClipWireTag::Data,
                flags: Self::slot_flags(slot),
                generation: snap.generation,
                content_hash: snap.content_hash,
                origin_nonce: self.local_nonce,
            },
            entries,
        })
    }

    /// Apply one decoded `ClipWireMsg` from the remote VM peer. Returns an optional reply message.
    /// Guarantees `O(1)` echo suppression via `origin_nonce` and `content_hash`.
    pub fn on_remote_msg(
        &mut self,
        service: &mut ClipboardService,
        msg: ClipWireMsg,
    ) -> Result<Option<ClipWireMsg>, ClipWireError> {
        if !self.sync_enabled {
            return Ok(None);
        }
        let hdr = msg.header().clone();
        if hdr.origin_nonce == self.local_nonce {
            return Ok(None);
        }
        let slot = Self::flags_to_slot(hdr.flags);
        let idx = Self::slot_idx(slot);

        match msg {
            ClipWireMsg::Announce { hdr, mimes } => {
                if hdr.content_hash == self.last_synced_hash[idx] || mimes.is_empty() {
                    return Ok(None);
                }
                Ok(Some(ClipWireMsg::RequestData {
                    hdr: ClipWireHeader {
                        tag: ClipWireTag::RequestData,
                        flags: hdr.flags,
                        generation: hdr.generation,
                        content_hash: hdr.content_hash,
                        origin_nonce: self.local_nonce,
                    },
                    wanted_mimes: Vec::new(),
                }))
            }
            ClipWireMsg::RequestData { wanted_mimes, .. } => {
                Ok(self.build_data_msg(service, slot, &wanted_mimes))
            }
            ClipWireMsg::Data { hdr, entries } => {
                if hdr.content_hash == self.last_synced_hash[idx] {
                    return Ok(None);
                }
                let mut parsed = Vec::with_capacity(entries.len());
                for (mime_str, bytes) in entries {
                    let mime = ClipboardMime::parse(&mime_str).map_err(ClipWireError::Clipboard)?;
                    parsed.push(ClipboardEntry { mime, bytes });
                }
                service
                    .set(slot, ClipboardOrigin::LinuxVmVsock, parsed)
                    .map_err(ClipWireError::Clipboard)?;
                let committed_hash = service
                    .get(slot, ClipboardOrigin::WmSystem, None, true)
                    .map(|s| s.content_hash)
                    .unwrap_or(hdr.content_hash);
                self.last_synced_hash[idx] = committed_hash;
                Ok(None)
            }
            ClipWireMsg::Clear { hdr } => {
                if hdr.content_hash == self.last_synced_hash[idx]
                    && service.total_bytes(slot) == 0
                {
                    return Ok(None);
                }
                service.clear(slot, ClipboardOrigin::LinuxVmVsock);
                if let Ok(snap) = service.get(slot, ClipboardOrigin::WmSystem, None, true) {
                    self.last_synced_hash[idx] = snap.content_hash;
                }
                Ok(None)
            }
            ClipWireMsg::Reject { .. } => Ok(None),
        }
    }

    /// Feed raw bytes from `vsock:5002`, apply any complete frames, and return encoded replies.
    pub fn feed_bytes(
        &mut self,
        service: &mut ClipboardService,
        chunk: &[u8],
    ) -> Result<Vec<Vec<u8>>, ClipWireError> {
        self.decoder.push(chunk)?;
        let mut replies = Vec::new();
        while let Some(msg) = self.decoder.next_frame()? {
            if let Some(reply) = self.on_remote_msg(service, msg)? {
                replies.push(encode_clip_frame(&reply)?);
            }
        }
        Ok(replies)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipboard_vsock_5002_framing_fragmentation_and_anti_echo() {
        let mut host_svc = ClipboardService::new();
        let mut vm_svc = ClipboardService::new();
        let mut host_sync = ClipboardVsockSync::new(0x1111_2222_3333_4444);
        let mut vm_sync = ClipboardVsockSync::new(0xAAAA_BBBB_CCCC_DDDD);

        // 1. Local app writes on Host -> Host emits Announce
        host_svc
            .set(
                ClipboardSlot::Clipboard,
                ClipboardOrigin::LocalDomain(1),
                vec![ClipboardEntry {
                    mime: ClipboardMime::TextPlainUtf8,
                    bytes: b"sync across vsock 5002".to_vec(),
                }],
            )
            .unwrap();
        let announce = host_sync
            .on_local_change(&host_svc, ClipboardSlot::Clipboard)
            .expect("host must announce local change");
        let announce_bytes = encode_clip_frame(&announce).unwrap();

        // 2. Fragment Announce into 1-byte chunks -> VM receives and requests Data
        let mut vm_replies = Vec::new();
        for b in announce_bytes.chunks(1) {
            vm_replies.extend(vm_sync.feed_bytes(&mut vm_svc, b).unwrap());
        }
        assert_eq!(vm_replies.len(), 1);

        // 3. Fragment RequestData into 7-byte chunks -> Host responds with Data
        let mut host_replies = Vec::new();
        for chunk in vm_replies[0].chunks(7) {
            host_replies.extend(host_sync.feed_bytes(&mut host_svc, chunk).unwrap());
        }
        assert_eq!(host_replies.len(), 1);

        // 4. Fragment Data into 7-byte chunks -> VM commits payload and emits 0 replies
        let mut vm_after_data = Vec::new();
        for chunk in host_replies[0].chunks(7) {
            vm_after_data.extend(vm_sync.feed_bytes(&mut vm_svc, chunk).unwrap());
        }
        assert!(vm_after_data.is_empty());
        let vm_snap = vm_svc
            .get(ClipboardSlot::Clipboard, ClipboardOrigin::WmSystem, None, true)
            .unwrap();
        assert_eq!(
            vm_snap.entry(&ClipboardMime::TextPlainUtf8),
            Some(b"sync across vsock 5002".as_slice())
        );

        // 5. Anti-echo: VM's on_local_change emits NOTHING (origin == LinuxVmVsock)
        assert!(vm_sync
            .on_local_change(&vm_svc, ClipboardSlot::Clipboard)
            .is_none());

        // 6. Anti-echo: even if peer echoes back a Data frame with matching origin_nonce OR matching content_hash, Host emits 0 frames!
        let echoed_same_nonce = encode_clip_frame(&ClipWireMsg::Data {
            hdr: ClipWireHeader {
                tag: ClipWireTag::Data,
                flags: 0,
                generation: 99,
                content_hash: 0xDEAD_BEEF,
                origin_nonce: host_sync.local_nonce(),
            },
            entries: vec![("text/plain;charset=utf-8".into(), b"echo".to_vec())],
        })
        .unwrap();
        assert!(host_sync
            .feed_bytes(&mut host_svc, &echoed_same_nonce)
            .unwrap()
            .is_empty());

        let echoed_same_hash = encode_clip_frame(&ClipWireMsg::Data {
            hdr: ClipWireHeader {
                tag: ClipWireTag::Data,
                flags: 0,
                generation: 100,
                content_hash: vm_snap.content_hash,
                origin_nonce: vm_sync.local_nonce(),
            },
            entries: vec![(
                "text/plain;charset=utf-8".into(),
                b"sync across vsock 5002".to_vec(),
            )],
        })
        .unwrap();
        assert!(host_sync
            .feed_bytes(&mut host_svc, &echoed_same_hash)
            .unwrap()
            .is_empty());

        // 7. Oversized frame (> 16 MiB + 4 KiB) errors immediately upon header push
        let mut oversized_hdr = Vec::with_capacity(CLIP_WIRE_HEADER_BYTES);
        oversized_hdr.extend_from_slice(&CLIP_WIRE_MAGIC);
        oversized_hdr.extend_from_slice(&CLIP_WIRE_VERSION.to_le_bytes());
        oversized_hdr.push(ClipWireTag::Data as u8);
        oversized_hdr.push(0);
        oversized_hdr.extend_from_slice(&1u64.to_le_bytes());
        oversized_hdr.extend_from_slice(&2u64.to_le_bytes());
        oversized_hdr.extend_from_slice(&3u64.to_le_bytes());
        oversized_hdr.extend_from_slice(&((CLIP_MAX_FRAME_BYTES as u32) + 1).to_le_bytes());
        let mut dec = ClipFrameDecoder::new();
        assert!(matches!(
            dec.push(&oversized_hdr),
            Err(ClipWireError::FrameTooLarge { .. })
        ));
    }
}
