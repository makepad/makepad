//! `MkpPipe v1` binary wire framing, CRC32 integrity verification, MTU chunking,
//! and out-of-order reassembly for pipeline-parallel activation transfers.

use crate::pipeline::fp8::{
    encoded_activation_bytes, pack_activations_into, unpack_activations_into, ActivationDtype,
    DEFAULT_FP8_GROUP_SIZE,
};
use crate::pipeline::planner::PipelineStageRange;
use crate::pipeline::PipelineError;
use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::{Duration, Instant};

/// Magic header bytes identifying `MkpPipe` datagrams.
pub const MKPP_MAGIC: [u8; 4] = *b"MKPP";
/// Current wire protocol version.
pub const MKPP_VERSION: u8 = 1;
/// Fixed little-endian header size in bytes.
pub const MKPP_HEADER_SIZE: usize = 44;

/// Default MTU payload size (`44 B` header + `1400 B` payload = `1444 B` UDP payload,
/// fits cleanly inside a standard `1500 B` Ethernet MTU without IP fragmentation).
pub const DEFAULT_MTU_PAYLOAD: usize = 1400;
/// Optional jumbo-frame MTU payload size (`44 B` + `8900 B` = `8944 B`, fits a full
/// `d = 6144` FP8 activation of `6,240 B` in a single Ethernet jumbo frame).
pub const JUMBO_MTU_PAYLOAD: usize = 8900;

/// Header flag bits.
pub const FLAG_GROUP_SIZE_MASK: u8 = 0x03;
/// Marks the final-stage output returning to stage 0 / coordinator.
pub const FLAG_FINAL_OUTPUT: u8 = 1 << 2;
/// Marks payload as final logits / output projection rather than intermediate hidden states.
pub const FLAG_IS_LOGITS: u8 = 1 << 3;
/// Requests explicit `Ack` confirmation from the receiver.
pub const FLAG_ACK_REQUESTED: u8 = 1 << 4;
/// Marks payload as a structured [`StageHeadOutput`] envelope (sampled token,
/// optional DSpark MTP draft tokens, and optional full vocabulary logits).
pub const FLAG_HEAD_OUTPUT: u8 = 1 << 5;
/// Requests that the head-owning final stage include full vocabulary logits in
/// its [`StageHeadOutput`] return frame (when clear, only the compact sampled
/// token + optional draft tokens are sent over the wire).
pub const FLAG_RETURN_LOGITS: u8 = 1 << 6;
/// Activation rows contain four contiguous mHC streams (`hidden_dim = 4 * d_model`).
pub const FLAG_MHC_4STREAM: u8 = 1 << 7;

/// Encode a supported FP8 group size into header `flags` bits `0..2`.
#[inline]
pub const fn fp8_group_size_to_flag_bits(group_size: usize) -> u8 {
    match group_size {
        64 => 1,
        32 => 2,
        256 => 3,
        _ => 0, // 128 (default)
    }
}

/// Decode the FP8 group size from header `flags` bits `0..2`.
#[inline]
pub const fn flag_bits_to_fp8_group_size(flags: u8) -> usize {
    match flags & FLAG_GROUP_SIZE_MASK {
        1 => 64,
        2 => 32,
        3 => 256,
        _ => DEFAULT_FP8_GROUP_SIZE,
    }
}

/// The six v1 transport dispatch classes. Sidebands use the same reliable
/// chunking and reassembly path as activations.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MsgKind {
    ActivationChunk = 1,
    Ack = 2,
    Nack = 3,
    ResetSession = 4,
    Heartbeat = 5,
    StageConfig = 6,
}

impl MsgKind {
    #[inline]
    pub fn from_u8(raw: u8) -> Result<Self, PipelineError> {
        match raw {
            1 => Ok(Self::ActivationChunk),
            2 => Ok(Self::Ack),
            3 => Ok(Self::Nack),
            4 => Ok(Self::ResetSession),
            5 => Ok(Self::Heartbeat),
            6 => Ok(Self::StageConfig),
            other => Err(PipelineError::FrameMalformed(format!(
                "unknown MkpPipe msg_kind {}",
                other
            ))),
        }
    }
}

pub mod wire {
    /// Additional wire message kinds carried by the chunked data transport.
    #[repr(u8)]
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    pub enum MsgKind {
        CedKvDelta = 7,
        TokenPrefetch = 8,
    }
}

pub use wire::MsgKind as SidebandKind;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WireKind {
    Base(MsgKind),
    Sideband(SidebandKind),
}

impl From<MsgKind> for WireKind {
    fn from(kind: MsgKind) -> Self {
        Self::Base(kind)
    }
}

impl From<SidebandKind> for WireKind {
    fn from(kind: SidebandKind) -> Self {
        Self::Sideband(kind)
    }
}

impl WireKind {
    fn split(self) -> (MsgKind, Option<SidebandKind>) {
        match self {
            Self::Base(kind) => (kind, None),
            Self::Sideband(kind) => (MsgKind::ActivationChunk, Some(kind)),
        }
    }

    pub fn from_u8(raw: u8) -> Result<Self, PipelineError> {
        match raw {
            7 => Ok(Self::Sideband(SidebandKind::CedKvDelta)),
            8 => Ok(Self::Sideband(SidebandKind::TokenPrefetch)),
            _ => MsgKind::from_u8(raw).map(Self::Base),
        }
    }
}

/// Fixed 44-byte little-endian `MkpPipe v1` frame header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MkpPipeHeader {
    pub magic: [u8; 4],
    pub version: u8,
    /// Transport dispatch class. Check `sideband` before unpacking activations.
    pub msg_kind: MsgKind,
    pub sideband: Option<SidebandKind>,
    pub dtype: ActivationDtype,
    pub flags: u8,
    pub session_id: u64,
    pub step_id: u32,
    pub micro_batch_id: u16,
    pub stage_idx: u16,
    pub seq_pos: u32,
    pub seq_len: u16,
    pub hidden_dim: u16,
    pub chunk_idx: u16,
    pub chunk_count: u16,
    pub payload_len: u32,
    pub header_and_payload_crc32: u32,
}

impl MkpPipeHeader {
    /// Construct a new v1 header with zeroed CRC (filled automatically on encode).
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        msg_kind: impl Into<WireKind>,
        dtype: ActivationDtype,
        flags: u8,
        session_id: u64,
        step_id: u32,
        micro_batch_id: u16,
        stage_idx: u16,
        seq_pos: u32,
        seq_len: u16,
        hidden_dim: u16,
    ) -> Self {
        let (msg_kind, sideband) = msg_kind.into().split();
        Self {
            magic: MKPP_MAGIC,
            version: MKPP_VERSION,
            msg_kind,
            sideband,
            dtype,
            flags,
            session_id,
            step_id,
            micro_batch_id,
            stage_idx,
            seq_pos,
            seq_len,
            hidden_dim,
            chunk_idx: 0,
            chunk_count: 1,
            payload_len: 0,
            header_and_payload_crc32: 0,
        }
    }

    /// Base message identity used by the v1 transport.
    #[inline]
    pub fn message_key(&self) -> MessageKey {
        MessageKey {
            session_id: self.session_id,
            step_id: self.step_id,
            micro_batch_id: self.micro_batch_id,
            stage_idx: self.stage_idx,
            msg_kind: self.msg_kind,
        }
    }

    /// Decode the FP8 group size stored in the header's flag bits.
    #[inline]
    pub fn fp8_group_size(&self) -> usize {
        flag_bits_to_fp8_group_size(self.flags)
    }

    #[inline]
    pub fn is_final_output(&self) -> bool {
        (self.flags & FLAG_FINAL_OUTPUT) != 0
    }

    #[inline]
    pub fn ack_requested(&self) -> bool {
        (self.flags & FLAG_ACK_REQUESTED) != 0
    }

    #[inline]
    pub fn is_head_output(&self) -> bool {
        (self.flags & FLAG_HEAD_OUTPUT) != 0
    }

    #[inline]
    pub fn return_logits(&self) -> bool {
        (self.flags & FLAG_RETURN_LOGITS) != 0
    }

    #[inline]
    pub fn is_mhc_4stream(&self) -> bool {
        (self.flags & FLAG_MHC_4STREAM) != 0
    }

    fn validate_streams(&self) -> Result<(), PipelineError> {
        if self.is_mhc_4stream() && (self.sideband.is_some()
            || self.msg_kind != MsgKind::ActivationChunk
            || self.hidden_dim == 0
            || self.hidden_dim % 4 != 0)
        {
            return Err(PipelineError::FrameMalformed("invalid four-stream activation".into()));
        }
        Ok(())
    }
}

/// Unique identity of a logical message across chunks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct MessageKey {
    pub session_id: u64,
    pub step_id: u32,
    pub micro_batch_id: u16,
    pub stage_idx: u16,
    pub msg_kind: MsgKind,
}

/// Build the standard IEEE 802.3 CRC32 lookup table at compile time.
const fn build_crc32_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0u32;
    while i < 256 {
        let mut c = i;
        let mut bit = 0;
        while bit < 8 {
            if (c & 1) != 0 {
                c = 0xedb8_8320 ^ (c >> 1);
            } else {
                c >>= 1;
            }
            bit += 1;
        }
        table[i as usize] = c;
        i += 1;
    }
    table
}

const CRC32_TABLE: [u32; 256] = build_crc32_table();

/// Incremental IEEE 802.3 CRC32 update.
#[inline]
pub fn crc32_update(mut crc: u32, bytes: &[u8]) -> u32 {
    crc = !crc;
    for &b in bytes {
        let idx = ((crc ^ (b as u32)) & 0xff) as usize;
        crc = CRC32_TABLE[idx] ^ (crc >> 8);
    }
    !crc
}

/// Compute CRC32 over header prefix (`0..40`) and payload bytes.
#[inline]
pub fn frame_crc32(header_prefix: &[u8; 40], payload: &[u8]) -> u32 {
    let c = crc32_update(0, header_prefix);
    crc32_update(c, payload)
}

/// Encode a single `MkpPipe v1` frame (44-byte header + payload) into `dst`,
/// computing `payload_len` and `header_and_payload_crc32`. Returns total bytes written.
pub fn encode_frame_into(
    header: &MkpPipeHeader,
    payload: &[u8],
    dst: &mut [u8],
) -> Result<usize, PipelineError> {
    header.validate_streams()?;
    let payload_len = u32::try_from(payload.len())
        .map_err(|_| PipelineError::InvalidPayload("payload exceeds u32::MAX".into()))?;
    let total = MKPP_HEADER_SIZE
        .checked_add(payload.len())
        .ok_or_else(|| PipelineError::InvalidPayload("frame size overflow".into()))?;
    if dst.len() < total {
        return Err(PipelineError::BufferTooSmall {
            needed: total,
            available: dst.len(),
        });
    }

    let mut prefix = [0u8; 40];
    prefix[0..4].copy_from_slice(&MKPP_MAGIC);
    prefix[4] = MKPP_VERSION;
    prefix[5] = match header.sideband {
        None => header.msg_kind as u8,
        Some(kind) if header.msg_kind == MsgKind::ActivationChunk => kind as u8,
        Some(_) => return Err(PipelineError::InvalidPayload("sideband on control frame".into())),
    };
    prefix[6] = header.dtype as u8;
    prefix[7] = header.flags;
    prefix[8..16].copy_from_slice(&header.session_id.to_le_bytes());
    prefix[16..20].copy_from_slice(&header.step_id.to_le_bytes());
    prefix[20..22].copy_from_slice(&header.micro_batch_id.to_le_bytes());
    prefix[22..24].copy_from_slice(&header.stage_idx.to_le_bytes());
    prefix[24..28].copy_from_slice(&header.seq_pos.to_le_bytes());
    prefix[28..30].copy_from_slice(&header.seq_len.to_le_bytes());
    prefix[30..32].copy_from_slice(&header.hidden_dim.to_le_bytes());
    prefix[32..34].copy_from_slice(&header.chunk_idx.to_le_bytes());
    prefix[34..36].copy_from_slice(&header.chunk_count.to_le_bytes());
    prefix[36..40].copy_from_slice(&payload_len.to_le_bytes());

    let crc = frame_crc32(&prefix, payload);
    dst[0..40].copy_from_slice(&prefix);
    dst[40..44].copy_from_slice(&crc.to_le_bytes());
    dst[44..total].copy_from_slice(payload);
    Ok(total)
}

/// Encode a single `MkpPipe v1` frame into a newly allocated `Vec<u8>`.
pub fn encode_frame(header: &MkpPipeHeader, payload: &[u8]) -> Result<Vec<u8>, PipelineError> {
    let mut out = vec![0u8; MKPP_HEADER_SIZE + payload.len()];
    let written = encode_frame_into(header, payload, &mut out)?;
    out.truncate(written);
    Ok(out)
}

/// Validate and decode a `MkpPipe v1` frame zero-copy, verifying magic, version,
/// enum tags, payload length, and CRC32 over header + payload.
pub fn decode_frame(bytes: &[u8]) -> Result<(MkpPipeHeader, &[u8]), PipelineError> {
    if bytes.len() < MKPP_HEADER_SIZE {
        return Err(PipelineError::FrameMalformed(format!(
            "truncated frame: {} bytes < {} header bytes",
            bytes.len(),
            MKPP_HEADER_SIZE
        )));
    }
    let magic = [bytes[0], bytes[1], bytes[2], bytes[3]];
    if magic != MKPP_MAGIC {
        return Err(PipelineError::FrameMalformed(format!(
            "invalid magic {:02x?}",
            magic
        )));
    }
    let version = bytes[4];
    if version != MKPP_VERSION {
        return Err(PipelineError::UnsupportedVersion(version));
    }
    let (msg_kind, sideband) = WireKind::from_u8(bytes[5])?.split();
    let dtype = ActivationDtype::from_u8(bytes[6])?;
    let flags = bytes[7];
    let session_id = u64::from_le_bytes(bytes[8..16].try_into().unwrap());
    let step_id = u32::from_le_bytes(bytes[16..20].try_into().unwrap());
    let micro_batch_id = u16::from_le_bytes(bytes[20..22].try_into().unwrap());
    let stage_idx = u16::from_le_bytes(bytes[22..24].try_into().unwrap());
    let seq_pos = u32::from_le_bytes(bytes[24..28].try_into().unwrap());
    let seq_len = u16::from_le_bytes(bytes[28..30].try_into().unwrap());
    let hidden_dim = u16::from_le_bytes(bytes[30..32].try_into().unwrap());
    let chunk_idx = u16::from_le_bytes(bytes[32..34].try_into().unwrap());
    let chunk_count = u16::from_le_bytes(bytes[34..36].try_into().unwrap());
    let payload_len = u32::from_le_bytes(bytes[36..40].try_into().unwrap());
    let expected_crc = u32::from_le_bytes(bytes[40..44].try_into().unwrap());

    let payload_end = MKPP_HEADER_SIZE
        .checked_add(payload_len as usize)
        .ok_or_else(|| PipelineError::FrameMalformed("payload_len overflow".into()))?;
    if bytes.len() < payload_end {
        return Err(PipelineError::FrameMalformed(format!(
            "truncated payload: frame {} bytes, need {}",
            bytes.len(),
            payload_end
        )));
    }
    let payload = &bytes[MKPP_HEADER_SIZE..payload_end];
    let prefix: &[u8; 40] = bytes[0..40].try_into().unwrap();
    let actual_crc = frame_crc32(prefix, payload);
    if actual_crc != expected_crc {
        return Err(PipelineError::CrcMismatch {
            expected: expected_crc,
            actual: actual_crc,
        });
    }

    if chunk_count > 0 && chunk_idx >= chunk_count {
        return Err(PipelineError::FrameMalformed(format!(
            "chunk_idx {} >= chunk_count {}",
            chunk_idx, chunk_count
        )));
    }

    let header = MkpPipeHeader {
        magic,
        version,
        msg_kind,
        sideband,
        dtype,
        flags,
        session_id,
        step_id,
        micro_batch_id,
        stage_idx,
        seq_pos,
        seq_len,
        hidden_dim,
        chunk_idx,
        chunk_count,
        payload_len,
        header_and_payload_crc32: expected_crc,
    };
    header.validate_streams()?;
    Ok((header, payload))
}

/// Split a logical payload into MTU-sized encoded `MkpPipe v1` datagrams.
pub fn chunk_message(
    template: &MkpPipeHeader,
    payload: &[u8],
    mtu_payload: usize,
) -> Result<Vec<Vec<u8>>, PipelineError> {
    if mtu_payload == 0 {
        return Err(PipelineError::InvalidPayload(
            "mtu_payload must be >= 1".into(),
        ));
    }
    if payload.is_empty() {
        let mut hdr = *template;
        hdr.chunk_idx = 0;
        hdr.chunk_count = 1;
        return Ok(vec![encode_frame(&hdr, &[])?]);
    }
    let chunk_count_usize = payload.len().div_ceil(mtu_payload);
    let chunk_count = u16::try_from(chunk_count_usize).map_err(|_| {
        PipelineError::InvalidPayload(format!(
            "payload of {} bytes at mtu {} requires {} chunks (> u16::MAX)",
            payload.len(),
            mtu_payload,
            chunk_count_usize
        ))
    })?;

    let mut frames = Vec::with_capacity(chunk_count_usize);
    for (idx, slice) in payload.chunks(mtu_payload).enumerate() {
        let mut hdr = *template;
        hdr.chunk_idx = idx as u16;
        hdr.chunk_count = chunk_count;
        frames.push(encode_frame(&hdr, slice)?);
    }
    Ok(frames)
}

/// Encode a `Nack` payload listing missing `chunk_idx` values.
pub fn encode_nack_payload(missing_chunks: &[u16]) -> Vec<u8> {
    let mut out = Vec::with_capacity(missing_chunks.len() * 2);
    for &idx in missing_chunks {
        out.extend_from_slice(&idx.to_le_bytes());
    }
    out
}

/// Decode missing `chunk_idx` values from a `Nack` payload.
pub fn decode_nack_payload(payload: &[u8]) -> Result<Vec<u16>, PipelineError> {
    if payload.len() % 2 != 0 {
        return Err(PipelineError::FrameMalformed(format!(
            "odd nack payload length {}",
            payload.len()
        )));
    }
    let mut out = Vec::with_capacity(payload.len() / 2);
    for chunk in payload.chunks_exact(2) {
        out.push(u16::from_le_bytes([chunk[0], chunk[1]]));
    }
    Ok(out)
}

/// Step-start broadcast. Independent of activation arrival and wire dtype.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TokenPrefetchPayload {
    pub session_id: u64,
    pub step_id: u32,
    pub seq_pos: u32,
    pub token_id: u32,
}

impl TokenPrefetchPayload {
    pub fn encode(&self) -> [u8; 20] {
        let mut bytes = [0; 20];
        bytes[..8].copy_from_slice(&self.session_id.to_le_bytes());
        bytes[8..12].copy_from_slice(&self.step_id.to_le_bytes());
        bytes[12..16].copy_from_slice(&self.seq_pos.to_le_bytes());
        bytes[16..].copy_from_slice(&self.token_id.to_le_bytes());
        bytes
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, PipelineError> {
        if bytes.len() != 20 {
            return Err(PipelineError::FrameMalformed("expected 20 prefetch bytes".into()));
        }
        Ok(Self {
            session_id: u64::from_le_bytes(bytes[..8].try_into().unwrap()),
            step_id: u32::from_le_bytes(bytes[8..12].try_into().unwrap()),
            seq_pos: u32::from_le_bytes(bytes[12..16].try_into().unwrap()),
            token_id: u32::from_le_bytes(bytes[16..].try_into().unwrap()),
        })
    }

    /// Decode a reassembled hint and check the duplicate routing fields.
    pub fn decode_frame(header: &MkpPipeHeader, bytes: &[u8]) -> Result<Self, PipelineError> {
        let hint = Self::decode(bytes)?;
        if header.sideband != Some(SidebandKind::TokenPrefetch)
            || header.seq_len != 1
            || header.session_id != hint.session_id
            || header.step_id != hint.step_id
            || header.seq_pos != hint.seq_pos
        {
            return Err(PipelineError::FrameMalformed("prefetch header mismatch".into()));
        }
        Ok(hint)
    }
}

/// Causal encoder-decoder cache delta. A 12-byte prefix precedes three
/// token-major arrays. Strides include scales and any separate RoPE tail.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CedKvDeltaPayload {
    pub anchor_layer: u16,
    pub flags: u16,
    pub token_count: u16,
    pub kv_stride_bytes: u16,
    pub idx_stride_bytes: u16,
    /// Indices per token, zero when the destination computes its own selection.
    pub topk_count: u16,
    pub fp4_kv_bytes: Vec<u8>,
    pub fp8_k_idx_bytes: Vec<u8>,
    pub topk_indices: Vec<i32>,
}

impl CedKvDeltaPayload {
    fn layout(&self) -> Result<(usize, usize, usize), PipelineError> {
        let n = usize::from(self.token_count);
        if n == 0 || self.kv_stride_bytes == 0 || self.idx_stride_bytes == 0 {
            return Err(PipelineError::InvalidPayload("empty CED delta or stride".into()));
        }
        let kv = n * usize::from(self.kv_stride_bytes);
        let idx = n * usize::from(self.idx_stride_bytes);
        let indices = n * usize::from(self.topk_count);
        let size = u32::try_from(12 + kv as u64 + idx as u64 + 4 * indices as u64)
            .map_err(|_| PipelineError::InvalidPayload("CED delta size overflow".into()))?;
        Ok((kv, idx, size as usize))
    }

    pub fn encode(&self) -> Result<Vec<u8>, PipelineError> {
        let (kv, idx, size) = self.layout()?;
        if self.fp4_kv_bytes.len() != kv
            || self.fp8_k_idx_bytes.len() != idx
            || self.topk_indices.len() != usize::from(self.token_count) * usize::from(self.topk_count)
        {
            return Err(PipelineError::InvalidPayload("inconsistent CED array sizes".into()));
        }
        let mut bytes = Vec::with_capacity(size);
        for field in [
            self.anchor_layer, self.flags, self.token_count,
            self.kv_stride_bytes, self.idx_stride_bytes, self.topk_count,
        ] {
            bytes.extend_from_slice(&field.to_le_bytes());
        }
        bytes.extend_from_slice(&self.fp4_kv_bytes);
        bytes.extend_from_slice(&self.fp8_k_idx_bytes);
        for &idx in &self.topk_indices {
            bytes.extend_from_slice(&idx.to_le_bytes());
        }
        Ok(bytes)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, PipelineError> {
        if bytes.len() < 12 {
            return Err(PipelineError::FrameMalformed("truncated CED prefix".into()));
        }
        let field = |i: usize| u16::from_le_bytes([bytes[i], bytes[i + 1]]);
        let mut delta = Self {
            anchor_layer: field(0),
            flags: field(2),
            token_count: field(4),
            kv_stride_bytes: field(6),
            idx_stride_bytes: field(8),
            topk_count: field(10),
            fp4_kv_bytes: Vec::new(),
            fp8_k_idx_bytes: Vec::new(),
            topk_indices: Vec::new(),
        };
        let (kv, idx, size) = delta.layout()?;
        if bytes.len() != size {
            return Err(PipelineError::FrameMalformed("wrong CED delta length".into()));
        }
        delta.fp4_kv_bytes = bytes[12..12 + kv].to_vec();
        delta.fp8_k_idx_bytes = bytes[12 + kv..12 + kv + idx].to_vec();
        delta.topk_indices = bytes[12 + kv + idx..].chunks_exact(4)
            .map(|v| i32::from_le_bytes(v.try_into().unwrap()))
            .collect();
        Ok(delta)
    }

    /// Decode a reassembled delta for the token range in the enclosing frame.
    pub fn decode_frame(header: &MkpPipeHeader, bytes: &[u8]) -> Result<Self, PipelineError> {
        let delta = Self::decode(bytes)?;
        if header.sideband != Some(SidebandKind::CedKvDelta)
            || header.seq_len != delta.token_count
            || header.seq_pos.checked_add(u32::from(delta.token_count) - 1).is_none()
        {
            return Err(PipelineError::FrameMalformed("CED header mismatch".into()));
        }
        Ok(delta)
    }
}

/// Wire payload for `MsgKind::StageConfig`, allowing a coordinator to configure
/// any pipeline stage worker dynamically.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StageConfigPayload {
    pub range: PipelineStageRange,
    pub wire_dtype: ActivationDtype,
    pub fp8_group_size: u16,
    pub mtu_payload: u16,
    pub next_stage_addr: Option<SocketAddr>,
    pub return_addr: Option<SocketAddr>,
}

fn encode_opt_addr(addr: Option<SocketAddr>, out: &mut Vec<u8>) {
    match addr {
        None => out.push(0),
        Some(SocketAddr::V4(v4)) => {
            out.push(4);
            out.extend_from_slice(&v4.ip().octets());
            out.extend_from_slice(&v4.port().to_le_bytes());
        }
        Some(SocketAddr::V6(v6)) => {
            out.push(6);
            out.extend_from_slice(&v6.ip().octets());
            out.extend_from_slice(&v6.port().to_le_bytes());
        }
    }
}

fn decode_opt_addr(bytes: &[u8], cursor: &mut usize) -> Result<Option<SocketAddr>, PipelineError> {
    if *cursor >= bytes.len() {
        return Err(PipelineError::FrameMalformed(
            "truncated StageConfig address tag".into(),
        ));
    }
    let tag = bytes[*cursor];
    *cursor += 1;
    match tag {
        0 => Ok(None),
        4 => {
            if *cursor + 6 > bytes.len() {
                return Err(PipelineError::FrameMalformed(
                    "truncated StageConfig IPv4 address".into(),
                ));
            }
            let ip = Ipv4Addr::new(
                bytes[*cursor],
                bytes[*cursor + 1],
                bytes[*cursor + 2],
                bytes[*cursor + 3],
            );
            let port = u16::from_le_bytes([bytes[*cursor + 4], bytes[*cursor + 5]]);
            *cursor += 6;
            Ok(Some(SocketAddr::new(IpAddr::V4(ip), port)))
        }
        6 => {
            if *cursor + 18 > bytes.len() {
                return Err(PipelineError::FrameMalformed(
                    "truncated StageConfig IPv6 address".into(),
                ));
            }
            let octets: [u8; 16] = bytes[*cursor..*cursor + 16].try_into().unwrap();
            let ip = Ipv6Addr::from(octets);
            let port = u16::from_le_bytes([bytes[*cursor + 16], bytes[*cursor + 17]]);
            *cursor += 18;
            Ok(Some(SocketAddr::new(IpAddr::V6(ip), port)))
        }
        other => Err(PipelineError::FrameMalformed(format!(
            "invalid StageConfig address tag {}",
            other
        ))),
    }
}

impl StageConfigPayload {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(48);
        out.extend_from_slice(&self.range.stage_idx.to_le_bytes());
        out.extend_from_slice(&self.range.total_stages.to_le_bytes());
        out.extend_from_slice(&self.range.start_layer.to_le_bytes());
        out.extend_from_slice(&self.range.end_layer.to_le_bytes());
        let mut role_flags = 0u8;
        if self.range.has_embed {
            role_flags |= 1 << 0;
        }
        if self.range.has_head {
            role_flags |= 1 << 1;
        }
        out.push(role_flags);
        out.push(self.wire_dtype as u8);
        out.extend_from_slice(&self.fp8_group_size.to_le_bytes());
        out.extend_from_slice(&self.mtu_payload.to_le_bytes());
        encode_opt_addr(self.next_stage_addr, &mut out);
        encode_opt_addr(self.return_addr, &mut out);
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, PipelineError> {
        if bytes.len() < 18 {
            return Err(PipelineError::FrameMalformed(format!(
                "truncated StageConfig payload: {} bytes",
                bytes.len()
            )));
        }
        let stage_idx = u16::from_le_bytes([bytes[0], bytes[1]]);
        let total_stages = u16::from_le_bytes([bytes[2], bytes[3]]);
        let start_layer = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
        let end_layer = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
        let role_flags = bytes[12];
        let wire_dtype = ActivationDtype::from_u8(bytes[13])?;
        let fp8_group_size = u16::from_le_bytes([bytes[14], bytes[15]]);
        let mtu_payload = u16::from_le_bytes([bytes[16], bytes[17]]);
        let mut cursor = 18;
        let next_stage_addr = decode_opt_addr(bytes, &mut cursor)?;
        let return_addr = decode_opt_addr(bytes, &mut cursor)?;
        Ok(Self {
            range: PipelineStageRange {
                stage_idx,
                total_stages,
                start_layer,
                end_layer,
                has_embed: (role_flags & 1) != 0,
                has_head: (role_flags & 2) != 0,
            },
            wire_dtype,
            fp8_group_size,
            mtu_payload,
            next_stage_addr,
            return_addr,
        })
    }
}

/// Fixed header prefix size for [`StageHeadOutput`] wire framing.
const HEAD_OUTPUT_PREFIX_BYTES: usize = 12;

/// Structured final-stage head output (`output_norm` -> `lm_head` -> greedy
/// sampling + optional DSpark MTP speculative draft tokens) returned to Stage 0
/// when [`FLAG_HEAD_OUTPUT`] is set.
#[derive(Clone, Debug, PartialEq)]
pub struct StageHeadOutput {
    pub vocab_size: u32,
    pub seq_len: u16,
    /// Wire dtype for `logits` (`None` when compact token-only return is used).
    pub logits_dtype: Option<ActivationDtype>,
    /// Greedy argmax token sampled from the final token position (`seq_len - 1`).
    pub sampled_token: u32,
    /// Optional DSpark MTP speculative draft tokens produced on the head stage.
    pub draft_tokens: Vec<u32>,
    /// Optional vocabulary logits `[seq_len * vocab_size]` when requested.
    pub logits: Vec<f32>,
}

impl StageHeadOutput {
    /// Slice of logits for the last token position (`seq_len - 1`), when logits are present.
    pub fn last_token_logits(&self) -> Option<&[f32]> {
        let vocab = self.vocab_size as usize;
        let seq = self.seq_len as usize;
        if vocab == 0 || seq == 0 || self.logits.len() != seq * vocab {
            return None;
        }
        Some(&self.logits[(seq - 1) * vocab..seq * vocab])
    }

    /// Encode this head output into `dst` (resizing `dst` if needed, zero extra
    /// heap churn once `dst` capacity is warmed). Returns bytes written.
    pub fn encode_into(
        &self,
        fp8_group_size: usize,
        dst: &mut Vec<u8>,
    ) -> Result<usize, PipelineError> {
        let draft_count = u8::try_from(self.draft_tokens.len()).map_err(|_| {
            PipelineError::InvalidPayload(format!(
                "draft_tokens length {} exceeds u8::MAX",
                self.draft_tokens.len()
            ))
        })?;
        let prefix_len = HEAD_OUTPUT_PREFIX_BYTES + self.draft_tokens.len() * 4;
        let (dtype_tag, logits_bytes) = match self.logits_dtype {
            None => (0u8, 0usize),
            Some(dt) => {
                let expected = (self.seq_len as usize)
                    .checked_mul(self.vocab_size as usize)
                    .ok_or_else(|| {
                        PipelineError::InvalidPayload("head output logits element count overflow".into())
                    })?;
                if self.logits.len() != expected {
                    return Err(PipelineError::InvalidPayload(format!(
                        "head output logits len {} != seq_len({}) * vocab_size({})",
                        self.logits.len(),
                        self.seq_len,
                        self.vocab_size
                    )));
                }
                let nb = encoded_activation_bytes(dt, expected, fp8_group_size)?;
                (dt as u8, nb)
            }
        };

        let total = prefix_len
            .checked_add(logits_bytes)
            .ok_or_else(|| PipelineError::InvalidPayload("head output byte length overflow".into()))?;
        if dst.len() < total {
            dst.resize(total, 0);
        }

        dst[0..4].copy_from_slice(&self.vocab_size.to_le_bytes());
        dst[4..6].copy_from_slice(&self.seq_len.to_le_bytes());
        dst[6] = dtype_tag;
        dst[7] = draft_count;
        dst[8..12].copy_from_slice(&self.sampled_token.to_le_bytes());
        for (i, &tok) in self.draft_tokens.iter().enumerate() {
            let off = HEAD_OUTPUT_PREFIX_BYTES + i * 4;
            dst[off..off + 4].copy_from_slice(&tok.to_le_bytes());
        }

        if let Some(dt) = self.logits_dtype {
            let written = pack_activations_into(
                dt,
                fp8_group_size,
                &self.logits,
                &mut dst[prefix_len..total],
            )?;
            debug_assert_eq!(written, logits_bytes);
        }

        Ok(total)
    }

    pub fn encode(&self, fp8_group_size: usize) -> Result<Vec<u8>, PipelineError> {
        let mut out = Vec::new();
        let n = self.encode_into(fp8_group_size, &mut out)?;
        out.truncate(n);
        Ok(out)
    }

    pub fn decode(bytes: &[u8], fp8_group_size: usize) -> Result<Self, PipelineError> {
        if bytes.len() < HEAD_OUTPUT_PREFIX_BYTES {
            return Err(PipelineError::FrameMalformed(format!(
                "truncated StageHeadOutput payload: {} bytes < {}",
                bytes.len(),
                HEAD_OUTPUT_PREFIX_BYTES
            )));
        }
        let vocab_size = u32::from_le_bytes(bytes[0..4].try_into().unwrap());
        let seq_len = u16::from_le_bytes([bytes[4], bytes[5]]);
        let dtype_tag = bytes[6];
        let draft_count = bytes[7] as usize;
        let sampled_token = u32::from_le_bytes(bytes[8..12].try_into().unwrap());

        let prefix_len = HEAD_OUTPUT_PREFIX_BYTES + draft_count * 4;
        if bytes.len() < prefix_len {
            return Err(PipelineError::FrameMalformed(format!(
                "truncated StageHeadOutput draft tokens: {} bytes < {}",
                bytes.len(),
                prefix_len
            )));
        }

        let mut draft_tokens = Vec::with_capacity(draft_count);
        for i in 0..draft_count {
            let off = HEAD_OUTPUT_PREFIX_BYTES + i * 4;
            draft_tokens.push(u32::from_le_bytes(bytes[off..off + 4].try_into().unwrap()));
        }

        let tail = &bytes[prefix_len..];
        let (logits_dtype, logits) = if dtype_tag == 0 {
            if !tail.is_empty() {
                return Err(PipelineError::FrameMalformed(format!(
                    "unexpected {} trailing bytes on token-only StageHeadOutput",
                    tail.len()
                )));
            }
            (None, Vec::new())
        } else {
            let dt = ActivationDtype::from_u8(dtype_tag)?;
            let elem_count = (seq_len as usize)
                .checked_mul(vocab_size as usize)
                .ok_or_else(|| {
                    PipelineError::FrameMalformed("StageHeadOutput logits count overflow".into())
                })?;
            let mut decoded_logits = vec![0.0f32; elem_count];
            unpack_activations_into(dt, fp8_group_size, elem_count, tail, &mut decoded_logits)?;
            (Some(dt), decoded_logits)
        };

        Ok(Self {
            vocab_size,
            seq_len,
            logits_dtype,
            sampled_token,
            draft_tokens,
            logits,
        })
    }
}

/// Outcome of inserting a single chunk into [`ChunkReassembler`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReassembleOutcome {
    /// More chunks are still needed to finish this message.
    Incomplete { received: u16, total: u16 },
    /// All chunks have arrived; contains the reassembled header (with full `payload_len`) and bytes.
    Complete {
        header: MkpPipeHeader,
        payload: Vec<u8>,
    },
    /// Chunk was already seen (either in-flight or belonging to a recently completed message).
    Duplicate { already_completed: bool },
}

struct PartialMessage {
    header: MkpPipeHeader,
    peer: SocketAddr,
    chunks: Vec<Option<Vec<u8>>>,
    received: u16,
    total_bytes: usize,
    last_activity: Instant,
    last_nack: Option<Instant>,
}

// A step can carry an activation, a cache delta and multiple token hints
// sharing the v1 transport identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct AssemblyKey {
    base: MessageKey,
    sideband: Option<(SidebandKind, u32)>,
}

impl AssemblyKey {
    fn new(header: &MkpPipeHeader) -> Self {
        Self {
            base: header.message_key(),
            sideband: header.sideband.map(|kind| (kind, header.seq_pos)),
        }
    }
}

/// Out-of-order MTU chunk reassembler with duplicate suppression and NACK tracking.
pub struct ChunkReassembler {
    in_flight: HashMap<AssemblyKey, PartialMessage>,
    completed_ring: VecDeque<AssemblyKey>,
    completed_set: HashMap<AssemblyKey, usize>,
    max_completed_history: usize,
    pub duplicate_chunks: u64,
    pub evicted_incomplete: u64,
}

impl Default for ChunkReassembler {
    fn default() -> Self {
        Self::new(512)
    }
}

impl ChunkReassembler {
    pub fn new(max_completed_history: usize) -> Self {
        Self {
            in_flight: HashMap::new(),
            completed_ring: VecDeque::with_capacity(max_completed_history.max(1)),
            completed_set: HashMap::new(),
            max_completed_history: max_completed_history.max(16),
            duplicate_chunks: 0,
            evicted_incomplete: 0,
        }
    }

    fn record_completed(&mut self, key: AssemblyKey) {
        *self.completed_set.entry(key).or_insert(0) += 1;
        self.completed_ring.push_back(key);
        while self.completed_ring.len() > self.max_completed_history {
            if let Some(old) = self.completed_ring.pop_front() {
                if let Some(count) = self.completed_set.get_mut(&old) {
                    *count -= 1;
                    if *count == 0 {
                        self.completed_set.remove(&old);
                    }
                }
            }
        }
    }

    /// Feed a validated chunk frame into the reassembler.
    pub fn push_chunk(
        &mut self,
        header: MkpPipeHeader,
        payload: &[u8],
        peer: SocketAddr,
        now: Instant,
    ) -> Result<ReassembleOutcome, PipelineError> {
        let key = AssemblyKey::new(&header);
        if self.completed_set.contains_key(&key) {
            self.duplicate_chunks += 1;
            return Ok(ReassembleOutcome::Duplicate {
                already_completed: true,
            });
        }

        let chunk_count = header.chunk_count.max(1);
        if header.chunk_idx >= chunk_count {
            return Err(PipelineError::FrameMalformed(format!(
                "chunk_idx {} out of bounds for chunk_count {}",
                header.chunk_idx, chunk_count
            )));
        }

        // Fast path for single-chunk messages (e.g. jumbo frames or control packets).
        if chunk_count == 1 {
            self.record_completed(key);
            let mut full_hdr = header;
            full_hdr.chunk_idx = 0;
            full_hdr.chunk_count = 1;
            full_hdr.payload_len = payload.len() as u32;
            return Ok(ReassembleOutcome::Complete {
                header: full_hdr,
                payload: payload.to_vec(),
            });
        }

        let entry = self.in_flight.entry(key).or_insert_with(|| PartialMessage {
            header,
            peer,
            chunks: vec![None; chunk_count as usize],
            received: 0,
            total_bytes: 0,
            last_activity: now,
            last_nack: None,
        });

        if entry.chunks.len() != chunk_count as usize {
            return Err(PipelineError::FrameMalformed(format!(
                "inconsistent chunk_count for {:?}: expected {}, got {}",
                key,
                entry.chunks.len(),
                chunk_count
            )));
        }
        if entry.header.flags != header.flags || entry.header.dtype != header.dtype
            || entry.header.hidden_dim != header.hidden_dim
            || entry.header.seq_pos != header.seq_pos || entry.header.seq_len != header.seq_len
        {
            return Err(PipelineError::FrameMalformed("inconsistent chunk metadata".into()));
        }

        let idx = header.chunk_idx as usize;
        if entry.chunks[idx].is_some() {
            self.duplicate_chunks += 1;
            return Ok(ReassembleOutcome::Duplicate {
                already_completed: false,
            });
        }

        entry.chunks[idx] = Some(payload.to_vec());
        entry.received += 1;
        entry.total_bytes += payload.len();
        entry.last_activity = now;
        entry.peer = peer;

        if entry.received < chunk_count {
            return Ok(ReassembleOutcome::Incomplete {
                received: entry.received,
                total: chunk_count,
            });
        }

        // Assemble in exact chunk order.
        let finished = self.in_flight.remove(&key).unwrap();
        let mut assembled = Vec::with_capacity(finished.total_bytes);
        for chunk in finished.chunks {
            if let Some(bytes) = chunk {
                assembled.extend_from_slice(&bytes);
            }
        }
        let mut full_hdr = finished.header;
        full_hdr.chunk_idx = 0;
        full_hdr.chunk_count = chunk_count;
        full_hdr.payload_len = assembled.len() as u32;
        self.record_completed(key);
        Ok(ReassembleOutcome::Complete {
            header: full_hdr,
            payload: assembled,
        })
    }

    /// Return missing `chunk_idx` values for a base v1 message.
    pub fn missing_chunks(&self, key: &MessageKey) -> Vec<u16> {
        self.missing_for(&AssemblyKey { base: *key, sideband: None })
    }

    /// Return missing chunks for a header, including the sideband and position.
    pub fn missing_chunks_for_header(&self, header: &MkpPipeHeader) -> Vec<u16> {
        self.missing_for(&AssemblyKey::new(header))
    }

    fn missing_for(&self, key: &AssemblyKey) -> Vec<u16> {
        let Some(entry) = self.in_flight.get(key) else {
            return Vec::new();
        };
        entry
            .chunks
            .iter()
            .enumerate()
            .filter_map(|(i, slot)| slot.is_none().then_some(i as u16))
            .collect()
    }

    /// Collect NACK requests for partial assemblies that have been stalled longer
    /// than `idle_threshold` since their last activity and last NACK.
    pub fn collect_stalled_nacks(
        &mut self,
        now: Instant,
        idle_threshold: Duration,
    ) -> Vec<(MkpPipeHeader, SocketAddr, Vec<u16>)> {
        let mut nacks = Vec::new();
        for entry in self.in_flight.values_mut() {
            let idle = now.saturating_duration_since(entry.last_activity) >= idle_threshold;
            let cooled_down = entry
                .last_nack
                .map(|t| now.saturating_duration_since(t) >= idle_threshold)
                .unwrap_or(true);
            if idle && cooled_down {
                let missing: Vec<u16> = entry
                    .chunks
                    .iter()
                    .enumerate()
                    .filter_map(|(i, slot)| slot.is_none().then_some(i as u16))
                    .collect();
                if !missing.is_empty() {
                    entry.last_nack = Some(now);
                    nacks.push((entry.header, entry.peer, missing));
                }
            }
        }
        nacks
    }

    /// Evict abandoned partial assemblies older than `max_age`.
    pub fn evict_stale(&mut self, now: Instant, max_age: Duration) -> usize {
        let before = self.in_flight.len();
        self.in_flight
            .retain(|_, entry| now.saturating_duration_since(entry.last_activity) <= max_age);
        let removed = before - self.in_flight.len();
        self.evicted_incomplete += removed as u64;
        removed
    }

    pub fn in_flight_count(&self) -> usize {
        self.in_flight.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr};

    fn test_peer() -> SocketAddr {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10)), 9100)
    }

    #[test]
    fn ced_delta_validates_strides_counts_and_optional_topk() {
        let mut delta = CedKvDeltaPayload {
            anchor_layer: 20,
            flags: 1,
            token_count: 2,
            kv_stride_bytes: 3,
            idx_stride_bytes: 2,
            topk_count: 2,
            fp4_kv_bytes: vec![1, 2, 3, 4, 5, 6],
            fp8_k_idx_bytes: vec![7, 8, 9, 10],
            topk_indices: vec![9, -1, 17, 0x1234],
        };
        let mut bytes = delta.encode().unwrap();
        assert_eq!(&bytes[..12], &[20, 0, 1, 0, 2, 0, 3, 0, 2, 0, 2, 0]);
        assert_eq!(&bytes[12..22], &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10]);
        assert_eq!(&bytes[34..], &[0x34, 0x12, 0, 0]);
        assert_eq!(CedKvDeltaPayload::decode(&bytes).unwrap(), delta);
        for n in 0..bytes.len() {
            assert!(CedKvDeltaPayload::decode(&bytes[..n]).is_err());
        }
        bytes.push(0);
        assert!(CedKvDeltaPayload::decode(&bytes).is_err());
        assert!(CedKvDeltaPayload::decode(&[0xff; 12]).is_err());
        delta.topk_indices.clear();
        assert!(delta.encode().is_err());
        delta.topk_count = 0;
        assert_eq!(CedKvDeltaPayload::decode(&delta.encode().unwrap()).unwrap(), delta);
        delta.fp4_kv_bytes.pop();
        assert!(delta.encode().is_err());
        delta.fp4_kv_bytes.clear();
        delta.kv_stride_bytes = 0;
        assert!(delta.encode().is_err());
    }

    #[test]
    fn sidebands_and_mhc_share_a_step_without_chunk_collisions() {
        let prefetch = TokenPrefetchPayload {
            session_id: 0x1020_3040_5060_7080,
            step_id: 13,
            seq_pos: 4096,
            token_id: 0x12345,
        };
        let hint = prefetch.encode();
        assert_eq!(hint.len(), 20);
        assert_eq!(&hint[16..], &[0x45, 0x23, 1, 0]);
        assert_eq!(TokenPrefetchPayload::decode(&hint).unwrap(), prefetch);
        assert!(TokenPrefetchPayload::decode(&hint[..19]).is_err());
        assert!(TokenPrefetchPayload::decode(&[0; 21]).is_err());
        let delta = CedKvDeltaPayload {
            anchor_layer: 20,
            flags: 0,
            token_count: 512,
            kv_stride_bytes: 288,
            idx_stride_bytes: 132,
            topk_count: 0,
            fp4_kv_bytes: vec![0x21; 512 * 288],
            fp8_k_idx_bytes: vec![0x43; 512 * 132],
            topk_indices: Vec::new(),
        };
        let cache = delta.encode().unwrap();
        assert_eq!(cache.len(), 12 + 512 * (288 + 132));
        let hidden = vec![0x57; 20_800];
        let stream = MkpPipeHeader::new(
            MsgKind::ActivationChunk, ActivationDtype::Fp8E4M3, FLAG_MHC_4STREAM,
            prefetch.session_id, prefetch.step_id, 0, 2, prefetch.seq_pos, 1, 4 * 5120,
        );
        let ced = MkpPipeHeader::new(
            SidebandKind::CedKvDelta, stream.dtype, 0, stream.session_id, stream.step_id,
            0, 2, stream.seq_pos, delta.token_count, 0,
        );
        let token = MkpPipeHeader::new(
            SidebandKind::TokenPrefetch, stream.dtype, 0, stream.session_id, stream.step_id,
            0, 2, stream.seq_pos, 1, 0,
        );
        assert!(encode_frame(&MkpPipeHeader { hidden_dim: 7, ..stream }, &hidden).is_err());
        let next = TokenPrefetchPayload { seq_pos: prefetch.seq_pos + 1, ..prefetch };
        let next_header = MkpPipeHeader { seq_pos: next.seq_pos, ..token };
        let next_hint = next.encode();
        assert!(TokenPrefetchPayload::decode_frame(&next_header, &hint).is_err());
        assert!(TokenPrefetchPayload::decode_frame(&stream, &hint).is_err());
        let short = MkpPipeHeader { seq_len: 1, ..ced };
        assert!(CedKvDeltaPayload::decode_frame(&short, &cache).is_err());
        assert!(CedKvDeltaPayload::decode_frame(&token, &cache).is_err());
        for mtu in [DEFAULT_MTU_PAYLOAD, JUMBO_MTU_PAYLOAD] {
            let mut receiver = ChunkReassembler::default();
            for (wire, header, payload) in [
                (8, token, hint.as_slice()),
                (8, next_header, next_hint.as_slice()),
                (7, ced, cache.as_slice()),
                (1, stream, hidden.as_slice()),
            ] {
                let mut frames = chunk_message(&header, payload, mtu).unwrap();
                assert_eq!(frames.len(), payload.len().div_ceil(mtu));
                assert_eq!(frames[0][5], wire);
                for (idx, frame) in frames.iter().enumerate().rev() {
                    let (decoded, fragment) = decode_frame(frame).unwrap();
                    assert_eq!(decoded.sideband, header.sideband);
                    assert_eq!(decoded.is_mhc_4stream(), wire == 1);
                    assert_eq!(decoded.hidden_dim, header.hidden_dim);
                    assert_eq!(decoded.fp8_group_size(), 128);
                    let outcome = receiver
                        .push_chunk(decoded, fragment, test_peer(), Instant::now())
                        .unwrap();
                    if idx == 0 {
                        let ReassembleOutcome::Complete { header: full, payload: data } = outcome else {
                            panic!("message did not complete");
                        };
                        assert_eq!(full.sideband, header.sideband);
                        assert_eq!(data, payload);
                        match full.sideband {
                            Some(SidebandKind::CedKvDelta) => {
                                assert_eq!(CedKvDeltaPayload::decode_frame(&full, &data).unwrap(), delta);
                            }
                            Some(SidebandKind::TokenPrefetch) => {
                                let received = TokenPrefetchPayload::decode_frame(&full, &data).unwrap();
                                assert_eq!(received.seq_pos, header.seq_pos);
                            }
                            None => assert!(full.is_mhc_4stream()),
                        }
                    } else {
                        assert!(matches!(outcome, ReassembleOutcome::Incomplete { .. }));
                    }
                }
                frames[0][MKPP_HEADER_SIZE] ^= 1;
                assert!(matches!(decode_frame(&frames[0]), Err(PipelineError::CrcMismatch { .. })));
                frames[0][MKPP_HEADER_SIZE] ^= 1;
                frames[0][7] ^= FLAG_MHC_4STREAM;
                assert!(matches!(decode_frame(&frames[0]), Err(PipelineError::CrcMismatch { .. })));
            }
        }
    }

    #[test]
    fn header_roundtrip_and_crc_corruption_rejection() {
        let payload: Vec<u8> = (0..320u32).map(|i| (i.wrapping_mul(37) & 0xff) as u8).collect();
        let hdr = MkpPipeHeader::new(
            MsgKind::ActivationChunk,
            ActivationDtype::Fp8E4M3,
            fp8_group_size_to_flag_bits(64) | FLAG_ACK_REQUESTED,
            0xdead_beef_cafe_0001,
            42,
            3,
            2,
            1024,
            1,
            6144,
        );
        let mut frame = encode_frame(&hdr, &payload).unwrap();
        assert_eq!(frame.len(), MKPP_HEADER_SIZE + payload.len());
        assert_eq!(&frame[0..4], b"MKPP");

        let (dec_hdr, dec_pl) = decode_frame(&frame).unwrap();
        assert_eq!(dec_hdr.version, MKPP_VERSION);
        assert_eq!(dec_hdr.msg_kind, MsgKind::ActivationChunk);
        assert_eq!(dec_hdr.dtype, ActivationDtype::Fp8E4M3);
        assert_eq!(dec_hdr.fp8_group_size(), 64);
        assert!(dec_hdr.ack_requested());
        assert_eq!(dec_hdr.session_id, 0xdead_beef_cafe_0001);
        assert_eq!(dec_hdr.step_id, 42);
        assert_eq!(dec_hdr.micro_batch_id, 3);
        assert_eq!(dec_hdr.stage_idx, 2);
        assert_eq!(dec_hdr.seq_pos, 1024);
        assert_eq!(dec_hdr.seq_len, 1);
        assert_eq!(dec_hdr.hidden_dim, 6144);
        assert_eq!(dec_pl, payload.as_slice());

        // Corrupt a payload byte -> must fail with CrcMismatch.
        frame[MKPP_HEADER_SIZE + 17] ^= 0x01;
        assert!(matches!(
            decode_frame(&frame),
            Err(PipelineError::CrcMismatch { .. })
        ));
        frame[MKPP_HEADER_SIZE + 17] ^= 0x01;

        // Corrupt a header byte (seq_pos) -> must fail with CrcMismatch.
        frame[24] ^= 0x80;
        assert!(matches!(
            decode_frame(&frame),
            Err(PipelineError::CrcMismatch { .. })
        ));
        frame[24] ^= 0x80;

        // Unsupported version -> UnsupportedVersion.
        frame[4] = 99;
        assert!(matches!(
            decode_frame(&frame),
            Err(PipelineError::UnsupportedVersion(99))
        ));
    }

    #[test]
    fn mtu_chunking_out_of_order_reassembly_and_duplicate_suppression() {
        // 6,240 bytes = exact d=6144 FP8 payload -> 5 chunks at 1400 B MTU, 1 chunk at 8900 B jumbo.
        let payload: Vec<u8> = (0..6240usize)
            .map(|i| ((i * 73 + 19) & 0xff) as u8)
            .collect();
        let tmpl = MkpPipeHeader::new(
            MsgKind::ActivationChunk,
            ActivationDtype::Fp8E4M3,
            fp8_group_size_to_flag_bits(128),
            77,
            9,
            1,
            3,
            55,
            1,
            6144,
        );

        let jumbo = chunk_message(&tmpl, &payload, JUMBO_MTU_PAYLOAD).unwrap();
        assert_eq!(jumbo.len(), 1);

        let frames = chunk_message(&tmpl, &payload, DEFAULT_MTU_PAYLOAD).unwrap();
        assert_eq!(frames.len(), 5);

        // Deliver out of order with final short chunk first and a duplicate in-flight chunk.
        let order = [4usize, 1, 3, 1, 0, 2];
        let mut reassembler = ChunkReassembler::default();
        let peer = test_peer();
        let now = Instant::now();
        let mut final_payload = None;

        for (step, &idx) in order.iter().enumerate() {
            let (hdr, pl) = decode_frame(&frames[idx]).unwrap();
            let outcome = reassembler.push_chunk(hdr, pl, peer, now).unwrap();
            match step {
                3 => assert_eq!(
                    outcome,
                    ReassembleOutcome::Duplicate {
                        already_completed: false
                    }
                ),
                5 => match outcome {
                    ReassembleOutcome::Complete { payload: p, .. } => final_payload = Some(p),
                    other => panic!("expected Complete on last unique chunk, got {:?}", other),
                },
                _ => assert!(matches!(outcome, ReassembleOutcome::Incomplete { .. })),
            }
        }
        assert_eq!(final_payload.unwrap(), payload);
        assert_eq!(reassembler.duplicate_chunks, 1);

        // Late duplicate after completion is detected cleanly.
        let (hdr0, pl0) = decode_frame(&frames[0]).unwrap();
        let late = reassembler.push_chunk(hdr0, pl0, peer, now).unwrap();
        assert_eq!(
            late,
            ReassembleOutcome::Duplicate {
                already_completed: true
            }
        );
        assert_eq!(reassembler.duplicate_chunks, 2);
    }

    #[test]
    fn stage_config_payload_roundtrips_v4_v6_and_none() {
        let cfg = StageConfigPayload {
            range: PipelineStageRange {
                stage_idx: 2,
                total_stages: 7,
                start_layer: 32,
                end_layer: 38,
                has_embed: false,
                has_head: false,
            },
            wire_dtype: ActivationDtype::Fp8E4M3,
            fp8_group_size: 128,
            mtu_payload: DEFAULT_MTU_PAYLOAD as u16,
            next_stage_addr: Some(SocketAddr::new(
                IpAddr::V4(Ipv4Addr::new(192, 0, 2, 4)),
                9103,
            )),
            return_addr: Some(SocketAddr::new(
                IpAddr::V6(Ipv6Addr::LOCALHOST),
                9100,
            )),
        };
        let encoded = cfg.encode();
        let decoded = StageConfigPayload::decode(&encoded).unwrap();
        assert_eq!(decoded, cfg);
    }

    #[test]
    fn stage_head_output_roundtrips_compact_dspark_f32_and_f16_logits() {
        // 1) Compact token-only return with 3 DSpark draft tokens: 12 + 12 = 24 bytes!
        let compact = StageHeadOutput {
            vocab_size: 200_064,
            seq_len: 1,
            logits_dtype: None,
            sampled_token: 42_123,
            draft_tokens: vec![11, 22, 33],
            logits: Vec::new(),
        };
        let enc_compact = compact.encode(DEFAULT_FP8_GROUP_SIZE).unwrap();
        assert_eq!(enc_compact.len(), 24);
        let dec_compact = StageHeadOutput::decode(&enc_compact, DEFAULT_FP8_GROUP_SIZE).unwrap();
        assert_eq!(dec_compact, compact);

        // 2) Full F32 logits return (bit-exact across multi-token prefill).
        let logits: Vec<f32> = (0..96).map(|i| (i as f32) * 0.125 - 4.0).collect();
        let full_f32 = StageHeadOutput {
            vocab_size: 48,
            seq_len: 2,
            logits_dtype: Some(ActivationDtype::F32),
            sampled_token: 47,
            draft_tokens: vec![5, 9],
            logits: logits.clone(),
        };
        let enc_f32 = full_f32.encode(DEFAULT_FP8_GROUP_SIZE).unwrap();
        let dec_f32 = StageHeadOutput::decode(&enc_f32, DEFAULT_FP8_GROUP_SIZE).unwrap();
        assert_eq!(dec_f32, full_f32);
        assert_eq!(dec_f32.last_token_logits().unwrap(), &logits[48..96]);

        // 3) F16 logits return (for FP8 inter-stage runs avoiding an extra FP8 quantization pass).
        let full_f16 = StageHeadOutput {
            vocab_size: 48,
            seq_len: 1,
            logits_dtype: Some(ActivationDtype::Fp16),
            sampled_token: 47,
            draft_tokens: Vec::new(),
            logits: logits[..48].to_vec(),
        };
        let enc_f16 = full_f16.encode(DEFAULT_FP8_GROUP_SIZE).unwrap();
        assert_eq!(enc_f16.len(), 12 + 48 * 2);
        let dec_f16 = StageHeadOutput::decode(&enc_f16, DEFAULT_FP8_GROUP_SIZE).unwrap();
        assert_eq!(dec_f16.sampled_token, 47);
        assert_eq!(dec_f16.logits.len(), 48);
        for (a, b) in dec_f16.logits.iter().zip(&logits[..48]) {
            assert!((a - b).abs() < 1e-3);
        }

        // 4) Truncated payload rejected cleanly.
        assert!(matches!(
            StageHeadOutput::decode(&enc_compact[..8], DEFAULT_FP8_GROUP_SIZE),
            Err(PipelineError::FrameMalformed(_))
        ));
    }
}
