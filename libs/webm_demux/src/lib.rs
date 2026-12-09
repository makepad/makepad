#![forbid(unsafe_code)]

//! Pure-Rust, zero-dependency, streaming WebM / Matroska EBML demuxer for MSE and progressive media.
//!
//! Designed for YouTube adaptive WebM (`V_VP9`, `V_AV1`, `A_OPUS`, `A_VORBIS`) fed in arbitrary
//! chunks through `SourceBuffer.appendBuffer()`:
//! - Never buffers a whole `Segment` or `Cluster` (descends into master elements immediately,
//!   handling unknown-size streaming `Segment` and `Cluster` elements);
//! - Skips non-essential elements (`Void`, `SeekHead`, `Cues`, `Tags`, etc.) with O(1) memory;
//! - Rejects encrypted tracks (`ContentEncodings` / `ContentEncryption` `0x5035`) cleanly with
//!   [`WebmError::Encrypted`];
//! - Total on attacker-supplied input: bounds-checked arithmetic and strict size ceilings, zero panics.

mod block;
pub mod ebml;
#[cfg(test)]
mod tests;

use block::{parse_block, parse_block_group};
#[cfg(test)]
pub(crate) use block::split_laced_frames;
use ebml::{parse_children, read_element_id, read_float, read_uint, read_vint_size};
use std::fmt;

/// Maximum buffered size of one leaf or small master element (`Info`, `Tracks`, `SimpleBlock`, `BlockGroup`).
pub const MAX_WEBM_ELEMENT_BYTES: usize = 32 * 1024 * 1024;
/// Maximum unconsumed pending bytes kept in the streaming buffer.
pub const MAX_WEBM_PENDING_BYTES: usize = 64 * 1024 * 1024;
/// Maximum tracks accepted inside a single `Tracks` element.
pub const MAX_WEBM_TRACKS: usize = 32;
/// Maximum laced frames permitted inside a single `SimpleBlock` / `Block`.
pub const MAX_WEBM_LACE_FRAMES: usize = 256;

// EBML / Matroska / WebM element IDs (RFC 8794 / RFC 9559):
const ID_EBML: u32 = 0x1A45_DFA3;
const ID_DOC_TYPE: u32 = 0x4282;
const ID_SEGMENT: u32 = 0x1853_8067;
const ID_SEEK_HEAD: u32 = 0x114D_9B74;
const ID_INFO: u32 = 0x1549_A966;
const ID_TIMESTAMP_SCALE: u32 = 0x2AD7_B1;
const ID_DURATION: u32 = 0x4489;
const ID_TRACKS: u32 = 0x1654_AE6B;
const ID_TRACK_ENTRY: u32 = 0xAE;
const ID_TRACK_NUMBER: u32 = 0xD7;
const ID_TRACK_TYPE: u32 = 0x83;
const ID_CODEC_ID: u32 = 0x86;
const ID_CODEC_PRIVATE: u32 = 0x63A2;
const ID_DEFAULT_DURATION: u32 = 0x23E3_83;
const ID_CODEC_DELAY: u32 = 0x56AA;
const ID_SEEK_PRE_ROLL: u32 = 0x56BB;
const ID_VIDEO: u32 = 0xE0;
const ID_PIXEL_WIDTH: u32 = 0xB0;
const ID_PIXEL_HEIGHT: u32 = 0xBA;
const ID_COLOUR: u32 = 0x55B0;
const ID_MATRIX_COEFFS: u32 = 0x55B1;
const ID_BITS_PER_CHANNEL: u32 = 0x55B2;
const ID_COLOR_RANGE: u32 = 0x55B9;
const ID_TRANSFER_CHARS: u32 = 0x55BA;
const ID_PRIMARIES: u32 = 0x55BB;
const ID_AUDIO: u32 = 0xE1;
const ID_SAMPLING_FREQ: u32 = 0xB5;
const ID_CHANNELS: u32 = 0x9F;
const ID_CONTENT_ENCODINGS: u32 = 0x6D80;
const ID_CONTENT_ENCODING: u32 = 0x6240;
const ID_CONTENT_ENCODING_TYPE: u32 = 0x5033;
const ID_CONTENT_ENCRYPTION: u32 = 0x5035;
const ID_CLUSTER: u32 = 0x1F43_B675;
const ID_CLUSTER_TIMESTAMP: u32 = 0xE7;
const ID_SIMPLE_BLOCK: u32 = 0xA3;
const ID_BLOCK_GROUP: u32 = 0xA0;
pub(crate) const ID_BLOCK: u32 = 0xA1;
pub(crate) const ID_BLOCK_DURATION: u32 = 0x9B;
pub(crate) const ID_REFERENCE_BLOCK: u32 = 0xFB;
pub(crate) const ID_DISCARD_PADDING: u32 = 0x75A2;
const ID_CUES: u32 = 0x1C53_BB6B;
const ID_TAGS: u32 = 0x1254_C367;
const ID_CHAPTERS: u32 = 0x1043_A770;
const ID_ATTACHMENTS: u32 = 0x1941_A469;

const DEFAULT_TIMESTAMP_SCALE_NS: u64 = 1_000_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WebmError {
    NotWebm,
    Malformed(&'static str),
    TooLarge,
    /// `ContentEncodings` / `ContentEncryption` (`0x5035`) present.
    Encrypted,
}

impl fmt::Display for WebmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WebmError::NotWebm => f.write_str("not a WebM or Matroska stream"),
            WebmError::Malformed(msg) => write!(f, "malformed WebM stream: {msg}"),
            WebmError::TooLarge => f.write_str("WebM element exceeds size limit"),
            WebmError::Encrypted => f.write_str("encrypted WebM stream is not supported"),
        }
    }
}

impl std::error::Error for WebmError {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WebmCodec {
    Vp9,
    Av1,
    Vp8,
    Opus,
    Vorbis,
    Other,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WebmColor {
    pub matrix_coefficients: u8,
    /// 0 = unspecified, 1 = broadcast/limited, 2 = full.
    pub range: u8,
    pub transfer: u8,
    pub primaries: u8,
    pub bits_per_channel: u8,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WebmTrack {
    pub track_number: u64,
    /// 1 = video, 2 = audio.
    pub track_type: u8,
    pub codec: WebmCodec,
    pub codec_id: String,
    pub codec_private: Vec<u8>,
    pub default_duration_ns: u64,
    pub codec_delay_ns: u64,
    pub seek_pre_roll_ns: u64,
    // Video fields:
    pub pixel_width: u32,
    pub pixel_height: u32,
    pub color: Option<WebmColor>,
    // Audio fields:
    pub sampling_frequency: u32,
    pub channels: u8,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WebmInitSegment {
    /// Default 1_000_000 (1 ms).
    pub timestamp_scale_ns: u64,
    pub duration_ns: Option<i64>,
    pub tracks: Vec<WebmTrack>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WebmPacket {
    pub track_number: u64,
    pub pts_ns: i64,
    pub duration_ns: i64,
    pub discard_padding_ns: i64,
    pub is_keyframe: bool,
    pub bytes: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WebmEvent {
    InitSegment(WebmInitSegment),
    Packet(WebmPacket),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ParserState {
    TopLevel,
    InSegment { remaining: Option<u64> },
    InCluster {
        segment_remaining: Option<u64>,
        cluster_remaining: Option<u64>,
    },
}

/// Streaming chunk-by-chunk WebM / Matroska demuxer.
pub struct WebmStreamParser {
    buf: Vec<u8>,
    state: ParserState,
    skip_remaining: u64,
    timestamp_scale_ns: u64,
    duration_ns: Option<i64>,
    tracks: Vec<WebmTrack>,
    cluster_timestamp: Option<u64>,
    saw_info: bool,
    saw_tracks: bool,
    init_emitted: bool,
}

impl Default for WebmStreamParser {
    fn default() -> Self {
        Self::new()
    }
}

impl WebmStreamParser {
    pub fn new() -> Self {
        Self {
            buf: Vec::new(),
            state: ParserState::TopLevel,
            skip_remaining: 0,
            timestamp_scale_ns: DEFAULT_TIMESTAMP_SCALE_NS,
            duration_ns: None,
            tracks: Vec::new(),
            cluster_timestamp: None,
            saw_info: false,
            saw_tracks: false,
            init_emitted: false,
        }
    }

    /// Discard partial element bytes and cluster state (for `SourceBuffer.abort()`),
    /// keeping the parsed track table for subsequent clusters.
    pub fn reset_parser_state(&mut self) {
        self.buf.clear();
        self.skip_remaining = 0;
        self.cluster_timestamp = None;
        self.state = if self.init_emitted {
            ParserState::InSegment { remaining: None }
        } else {
            ParserState::TopLevel
        };
    }

    /// Streaming chunk-by-chunk parse for `SourceBuffer.appendBuffer()`.
    pub fn push(&mut self, mut chunk: &[u8]) -> Result<Vec<WebmEvent>, WebmError> {
        // Consume skipped element bytes directly from the incoming slice without buffering!
        if self.skip_remaining > 0 {
            let drop_n = (chunk.len() as u64).min(self.skip_remaining) as usize;
            chunk = &chunk[drop_n..];
            self.skip_remaining -= drop_n as u64;
            self.advance_master_bounds(drop_n as u64);
            if chunk.is_empty() {
                return Ok(Vec::new());
            }
        }

        let new_len = self
            .buf
            .len()
            .checked_add(chunk.len())
            .ok_or(WebmError::TooLarge)?;
        if new_len > MAX_WEBM_PENDING_BYTES {
            self.buf.clear();
            return Err(WebmError::TooLarge);
        }
        self.buf.extend_from_slice(chunk);

        let mut events = Vec::new();
        let mut consumed = 0usize;

        loop {
            self.normalize_exhausted_masters();
            let rem = &self.buf[consumed..];
            if rem.is_empty() {
                break;
            }
            let Some((id, id_len)) = read_element_id(rem)? else {
                break;
            };

            // If we are inside an unknown-size Cluster and see a Segment/Top-level ID, exit Cluster!
            if let ParserState::InCluster {
                segment_remaining,
                cluster_remaining: None,
            } = self.state
            {
                if is_segment_or_top_level_id(id) {
                    self.state = ParserState::InSegment {
                        remaining: segment_remaining,
                    };
                    self.cluster_timestamp = None;
                    continue;
                }
            }
            // If we are inside an unknown-size Segment and see a new EBML/Segment, exit Segment!
            if let ParserState::InSegment { remaining: None } = self.state {
                if id == ID_EBML || id == ID_SEGMENT {
                    self.state = ParserState::TopLevel;
                    continue;
                }
            }

            let Some((size_opt, sz_len)) = read_vint_size(&rem[id_len..])? else {
                break;
            };
            let hdr_len = id_len + sz_len;

            // Master elements descended incrementally without buffering their bodies:
            if id == ID_SEGMENT {
                consumed += hdr_len;
                self.begin_new_segment(size_opt);
                continue;
            }
            if id == ID_CLUSTER {
                if self.saw_tracks && !self.init_emitted {
                    self.emit_init(&mut events);
                }
                let seg_rem = match self.state {
                    ParserState::InSegment { remaining } => {
                        subtract_bound(remaining, hdr_len as u64)?
                    }
                    ParserState::TopLevel => None,
                    ParserState::InCluster { .. } => {
                        return Err(WebmError::Malformed("nested Cluster element"));
                    }
                };
                consumed += hdr_len;
                self.cluster_timestamp = None;
                self.state = ParserState::InCluster {
                    segment_remaining: seg_rem,
                    cluster_remaining: size_opt,
                };
                continue;
            }

            // All other elements MUST have a known finite size.
            let Some(elem_size_u64) = size_opt else {
                self.buf.clear();
                return Err(WebmError::Malformed("unknown size on non-streaming element"));
            };

            let should_parse = match self.state {
                ParserState::TopLevel => id == ID_EBML,
                ParserState::InSegment { .. } => matches!(id, ID_INFO | ID_TRACKS),
                ParserState::InCluster { .. } => {
                    matches!(id, ID_CLUSTER_TIMESTAMP | ID_SIMPLE_BLOCK | ID_BLOCK_GROUP)
                }
            };

            if !should_parse {
                // Skip non-essential element (`Void`, `SeekHead`, `Cues`, `Tags`, unknown) in O(1) RAM!
                let avail_payload = (rem.len() - hdr_len) as u64;
                consumed += hdr_len;
                self.advance_master_bounds(hdr_len as u64);
                if avail_payload >= elem_size_u64 {
                    consumed += elem_size_u64 as usize;
                    self.advance_master_bounds(elem_size_u64);
                } else {
                    consumed += avail_payload as usize;
                    self.advance_master_bounds(avail_payload);
                    self.skip_remaining = elem_size_u64 - avail_payload;
                    break;
                }
                continue;
            }

            // Reject oversized parseable elements immediately before waiting to buffer!
            if elem_size_u64 > MAX_WEBM_ELEMENT_BYTES as u64 {
                self.buf.clear();
                return Err(WebmError::TooLarge);
            }
            let elem_size = elem_size_u64 as usize;
            let total_elem = hdr_len
                .checked_add(elem_size)
                .ok_or(WebmError::TooLarge)?;
            if rem.len() < total_elem {
                break;
            }

            let payload_start = consumed + hdr_len;
            let payload_end = consumed + total_elem;
            let res = parse_element_fields(
                id,
                &self.buf[payload_start..payload_end],
                &mut self.timestamp_scale_ns,
                &mut self.duration_ns,
                &mut self.tracks,
                &mut self.cluster_timestamp,
                &mut self.saw_info,
                &mut self.saw_tracks,
                &mut self.init_emitted,
                &mut events,
            );
            consumed += total_elem;
            self.advance_master_bounds(total_elem as u64);
            if let Err(e) = res {
                self.buf.drain(..consumed);
                return Err(e);
            }
        }

        if consumed > 0 {
            self.buf.drain(..consumed);
        }
        Ok(events)
    }

    fn begin_new_segment(&mut self, size_opt: Option<u64>) {
        self.state = ParserState::InSegment {
            remaining: size_opt,
        };
        self.timestamp_scale_ns = DEFAULT_TIMESTAMP_SCALE_NS;
        self.duration_ns = None;
        self.tracks.clear();
        self.cluster_timestamp = None;
        self.saw_info = false;
        self.saw_tracks = false;
        self.init_emitted = false;
    }

    fn advance_master_bounds(&mut self, bytes: u64) {
        match &mut self.state {
            ParserState::TopLevel => {}
            ParserState::InSegment { remaining } => {
                if let Some(r) = remaining {
                    *r = r.saturating_sub(bytes);
                }
            }
            ParserState::InCluster {
                segment_remaining,
                cluster_remaining,
            } => {
                if let Some(r) = segment_remaining {
                    *r = r.saturating_sub(bytes);
                }
                if let Some(r) = cluster_remaining {
                    *r = r.saturating_sub(bytes);
                }
            }
        }
    }

    fn normalize_exhausted_masters(&mut self) {
        if let ParserState::InCluster {
            segment_remaining,
            cluster_remaining: Some(0),
        } = self.state
        {
            self.state = ParserState::InSegment {
                remaining: segment_remaining,
            };
            self.cluster_timestamp = None;
        }
        if let ParserState::InSegment { remaining: Some(0) } = self.state {
            self.state = ParserState::TopLevel;
        }
    }

    fn emit_init(&mut self, events: &mut Vec<WebmEvent>) {
        self.init_emitted = true;
        events.push(WebmEvent::InitSegment(WebmInitSegment {
            timestamp_scale_ns: self.timestamp_scale_ns,
            duration_ns: self.duration_ns,
            tracks: self.tracks.clone(),
        }));
    }
}

#[allow(clippy::too_many_arguments)]
fn parse_element_fields(
    id: u32,
    payload: &[u8],
    timestamp_scale_ns: &mut u64,
    duration_ns: &mut Option<i64>,
    tracks: &mut Vec<WebmTrack>,
    cluster_timestamp: &mut Option<u64>,
    saw_info: &mut bool,
    saw_tracks: &mut bool,
    init_emitted: &mut bool,
    events: &mut Vec<WebmEvent>,
) -> Result<(), WebmError> {
    match id {
        ID_EBML => parse_ebml_header(payload),
        ID_INFO => {
            let (scale, dur_ns) = parse_info(payload)?;
            *timestamp_scale_ns = scale;
            *duration_ns = dur_ns;
            *saw_info = true;
            if *saw_tracks && !*init_emitted {
                *init_emitted = true;
                events.push(WebmEvent::InitSegment(WebmInitSegment {
                    timestamp_scale_ns: *timestamp_scale_ns,
                    duration_ns: *duration_ns,
                    tracks: tracks.clone(),
                }));
            }
            Ok(())
        }
        ID_TRACKS => {
            *tracks = parse_tracks(payload)?;
            *saw_tracks = true;
            if *saw_info && !*init_emitted {
                *init_emitted = true;
                events.push(WebmEvent::InitSegment(WebmInitSegment {
                    timestamp_scale_ns: *timestamp_scale_ns,
                    duration_ns: *duration_ns,
                    tracks: tracks.clone(),
                }));
            }
            Ok(())
        }
        ID_CLUSTER_TIMESTAMP => {
            *cluster_timestamp = Some(read_uint(payload)?);
            Ok(())
        }
        ID_SIMPLE_BLOCK => parse_block(
            payload,
            true,
            None,
            None,
            0,
            *timestamp_scale_ns,
            *cluster_timestamp,
            tracks,
            events,
        ),
        ID_BLOCK_GROUP => parse_block_group(
            payload,
            *timestamp_scale_ns,
            *cluster_timestamp,
            tracks,
            events,
        ),
        _ => Ok(()),
    }
}

fn is_segment_or_top_level_id(id: u32) -> bool {
    matches!(
        id,
        ID_EBML
            | ID_SEGMENT
            | ID_SEEK_HEAD
            | ID_INFO
            | ID_TRACKS
            | ID_CLUSTER
            | ID_CUES
            | ID_TAGS
            | ID_CHAPTERS
            | ID_ATTACHMENTS
    )
}

fn subtract_bound(bound: Option<u64>, consumed: u64) -> Result<Option<u64>, WebmError> {
    match bound {
        None => Ok(None),
        Some(rem) => rem
            .checked_sub(consumed)
            .map(Some)
            .ok_or(WebmError::Malformed("element exceeds master size")),
    }
}

fn parse_ebml_header(payload: &[u8]) -> Result<(), WebmError> {
    let mut doc_type: Option<&str> = None;
    for (id, body) in parse_children(payload)? {
        if id == ID_DOC_TYPE {
            let trimmed = match body.iter().position(|&b| b == 0) {
                Some(z) => &body[..z],
                None => body,
            };
            doc_type = Some(std::str::from_utf8(trimmed).map_err(|_| WebmError::NotWebm)?);
        }
    }
    match doc_type {
        Some("webm") | Some("matroska") => Ok(()),
        _ => Err(WebmError::NotWebm),
    }
}

fn parse_info(payload: &[u8]) -> Result<(u64, Option<i64>), WebmError> {
    let mut scale = DEFAULT_TIMESTAMP_SCALE_NS;
    let mut duration_raw: Option<f64> = None;
    for (id, body) in parse_children(payload)? {
        match id {
            ID_TIMESTAMP_SCALE => {
                scale = read_uint(body)?;
                if scale == 0 {
                    return Err(WebmError::Malformed("zero TimestampScale"));
                }
            }
            ID_DURATION => {
                let d = read_float(body)?;
                if !d.is_finite() || d < 0.0 {
                    return Err(WebmError::Malformed("invalid Duration"));
                }
                duration_raw = Some(d);
            }
            _ => {}
        }
    }
    let duration_ns = duration_raw.and_then(|d| {
        let ns = d * (scale as f64);
        if ns.is_finite() && ns >= 0.0 && ns <= (i64::MAX as f64) {
            Some(ns as i64)
        } else {
            None
        }
    });
    Ok((scale, duration_ns))
}

fn parse_tracks(payload: &[u8]) -> Result<Vec<WebmTrack>, WebmError> {
    let mut tracks = Vec::new();
    for (id, body) in parse_children(payload)? {
        if id != ID_TRACK_ENTRY {
            continue;
        }
        if tracks.len() >= MAX_WEBM_TRACKS {
            return Err(WebmError::TooLarge);
        }
        tracks.push(parse_track_entry(body)?);
    }
    Ok(tracks)
}

fn parse_track_entry(payload: &[u8]) -> Result<WebmTrack, WebmError> {
    let mut track = WebmTrack {
        track_number: 0,
        track_type: 0,
        codec: WebmCodec::Other,
        codec_id: String::new(),
        codec_private: Vec::new(),
        default_duration_ns: 0,
        codec_delay_ns: 0,
        seek_pre_roll_ns: 0,
        pixel_width: 0,
        pixel_height: 0,
        color: None,
        sampling_frequency: 0,
        channels: 0,
    };

    for (id, body) in parse_children(payload)? {
        match id {
            ID_TRACK_NUMBER => track.track_number = read_uint(body)?,
            ID_TRACK_TYPE => track.track_type = read_uint(body)?.min(255) as u8,
            ID_CODEC_ID => {
                let s = std::str::from_utf8(body)
                    .map_err(|_| WebmError::Malformed("non-UTF8 CodecID"))?;
                track.codec = match s {
                    "V_VP9" => WebmCodec::Vp9,
                    "V_AV1" => WebmCodec::Av1,
                    "V_VP8" => WebmCodec::Vp8,
                    "A_OPUS" => WebmCodec::Opus,
                    "A_VORBIS" => WebmCodec::Vorbis,
                    _ => WebmCodec::Other,
                };
                track.codec_id = s.to_string();
            }
            ID_CODEC_PRIVATE => track.codec_private = body.to_vec(),
            ID_DEFAULT_DURATION => track.default_duration_ns = read_uint(body)?,
            ID_CODEC_DELAY => track.codec_delay_ns = read_uint(body)?,
            ID_SEEK_PRE_ROLL => track.seek_pre_roll_ns = read_uint(body)?,
            ID_VIDEO => parse_video_track(body, &mut track)?,
            ID_AUDIO => parse_audio_track(body, &mut track)?,
            ID_CONTENT_ENCODINGS => check_content_encodings(body)?,
            _ => {}
        }
    }
    if track.track_number == 0 {
        return Err(WebmError::Malformed("TrackEntry missing TrackNumber"));
    }
    if track.track_type == 2 && track.channels == 0 {
        track.channels = 1;
    }
    if track.track_type == 2 && track.sampling_frequency == 0 {
        track.sampling_frequency = if track.codec == WebmCodec::Opus {
            48_000
        } else {
            8_000
        };
    }
    Ok(track)
}

fn parse_video_track(payload: &[u8], track: &mut WebmTrack) -> Result<(), WebmError> {
    for (id, body) in parse_children(payload)? {
        match id {
            ID_PIXEL_WIDTH => {
                track.pixel_width =
                    u32::try_from(read_uint(body)?).map_err(|_| WebmError::Malformed("PixelWidth"))?;
            }
            ID_PIXEL_HEIGHT => {
                track.pixel_height = u32::try_from(read_uint(body)?)
                    .map_err(|_| WebmError::Malformed("PixelHeight"))?;
            }
            ID_COLOUR => {
                let mut color = WebmColor::default();
                for (cid, cbody) in parse_children(body)? {
                    match cid {
                        ID_MATRIX_COEFFS => color.matrix_coefficients = read_uint(cbody)?.min(255) as u8,
                        ID_BITS_PER_CHANNEL => color.bits_per_channel = read_uint(cbody)?.min(255) as u8,
                        ID_COLOR_RANGE => color.range = read_uint(cbody)?.min(255) as u8,
                        ID_TRANSFER_CHARS => color.transfer = read_uint(cbody)?.min(255) as u8,
                        ID_PRIMARIES => color.primaries = read_uint(cbody)?.min(255) as u8,
                        _ => {}
                    }
                }
                track.color = Some(color);
            }
            _ => {}
        }
    }
    Ok(())
}

fn parse_audio_track(payload: &[u8], track: &mut WebmTrack) -> Result<(), WebmError> {
    for (id, body) in parse_children(payload)? {
        match id {
            ID_SAMPLING_FREQ => {
                let f = read_float(body)?;
                if !f.is_finite() || f <= 0.0 || f > 1_000_000.0 {
                    return Err(WebmError::Malformed("SamplingFrequency"));
                }
                track.sampling_frequency = f.round() as u32;
            }
            ID_CHANNELS => {
                track.channels = read_uint(body)?.min(255) as u8;
            }
            _ => {}
        }
    }
    Ok(())
}

fn check_content_encodings(payload: &[u8]) -> Result<(), WebmError> {
    for (id, body) in parse_children(payload)? {
        if id == ID_CONTENT_ENCODING {
            for (cid, cbody) in parse_children(body)? {
                if cid == ID_CONTENT_ENCRYPTION {
                    return Err(WebmError::Encrypted);
                }
                if cid == ID_CONTENT_ENCODING_TYPE && read_uint(cbody)? == 1 {
                    return Err(WebmError::Encrypted);
                }
            }
        }
    }
    Ok(())
}
