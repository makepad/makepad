//! Stateless streaming ISO BMFF (fMP4) parser for browser Media Source Extensions (MSE).
//!
//! Accepts arbitrary chunk sizes from `SourceBuffer.appendBuffer()` (down to 1 byte at a time),
//! handles out-of-order seek segments (backward `tfdt` jumps), ABR mid-stream `moov` re-init,
//! `sidx` segment indexes, 64-bit `tfdt` v1, signed `trun` composition offsets, and cleanly
//! rejects encrypted sample entries with [`Mp4Error::Encrypted`]. A `pssh` box only carries
//! key system data, so a clear track beside one plays.

use crate::codecs::{
    has_encryption_child, parse_mse_audio_entry, parse_mse_video_entry, ColorBox, FlacTrack, MseVideoCodec,
    OpusTrack,
};
use crate::tracks::MAX_EDITS;
use crate::{
    be_i32, be_u16, be_u32, be_u64, child, children, full_box, need, parse_box_header, take,
    track_dimensions, track_orientation, AacTrack, Mp4Error, PcmFormat, TrackOrientation,
};
use std::collections::HashMap;

/// Maximum size of a single top-level `moov`/`moof`/`mdat`/`sidx` box buffered by [`MseMp4Parser`].
pub const MAX_MSE_BOX_BYTES: usize = 32 * 1024 * 1024;
/// Maximum unconsumed bytes retained in the parser's pending buffer.
pub const MAX_MSE_PENDING_BYTES: usize = 64 * 1024 * 1024;
/// Hard ceiling on total samples declared inside a single `moof` (defends against forged counts).
const MAX_MSE_SAMPLES_PER_MOOF: usize = 262_144;
/// Maximum `sidx` reference entries accepted per box.
const MAX_SIDX_ENTRIES: usize = 16_384;

const NS_PER_SECOND: i128 = 1_000_000_000;

/// Codec parsed from an MSE `moov` track.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MseTrackCodec {
    Video {
        codec: MseVideoCodec,
        width: u32,
        height: u32,
        color: Option<ColorBox>,
        orientation: TrackOrientation,
    },
    Aac(AacTrack),
    Opus(OpusTrack),
    Pcm(PcmFormat),
    Flac(FlacTrack),
    Unsupported(String),
}

impl MseTrackCodec {
    pub fn is_audio(&self) -> bool {
        matches!(self, Self::Aac(_) | Self::Opus(_) | Self::Pcm(_) | Self::Flac(_))
    }

    pub fn is_video(&self) -> bool {
        matches!(self, Self::Video { .. })
    }
}

/// Per-track metadata extracted from an MSE `moov` init segment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MseTrackInfo {
    pub id: u32,
    pub timescale: u32,
    pub default_duration: u32,
    pub default_size: u32,
    pub default_flags: u32,
    pub edit_media_time: i64,
    /// What the edit list adds to every timestamp of the track: its leading empty edits less the
    /// first edit's `media_time`.
    pub edit_shift_ns: i64,
    /// The `mdhd` ISO 639-2 language code, empty when absent.
    pub language: String,
    pub codec: MseTrackCodec,
}

/// Parsed MSE initialization segment (`moov`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MseInitSegment {
    pub movie_timescale: u32,
    /// Duration in `movie_timescale` ticks (from `mvhd` or `mvex`/`mehd`), if non-zero.
    pub duration_ticks: Option<u64>,
    pub tracks: Vec<MseTrackInfo>,
}

/// One demuxed coded frame extracted from a `moof` + `mdat` pair.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MseSample {
    pub track_id: u32,
    pub dts_ns: i64,
    pub pts_ns: i64,
    pub duration_ns: i64,
    pub is_keyframe: bool,
    pub bytes: Vec<u8>,
}

/// One subsegment reference parsed from an ISOBMFF `sidx` box.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MseSidxEntry {
    pub reference_size: u32,
    pub subsegment_duration_ns: i64,
    pub starts_with_sap: bool,
}

/// Streaming events yielded by [`MseMp4Parser::push`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MseParseEvent {
    InitSegment(MseInitSegment),
    Sidx {
        earliest_pts_ns: i64,
        entries: Vec<MseSidxEntry>,
    },
    Samples(Vec<MseSample>),
}

#[derive(Clone, Copy, Debug)]
enum SampleOffset {
    /// Offset relative to the start of the `moof` box header (converted via `span + mdat_hdr`).
    FromMoof(i64),
    /// Offset directly inside the `mdat` payload.
    FromMdatPayload(u64),
}

#[derive(Clone, Copy, Debug)]
struct PendingSampleMeta {
    track_id: u32,
    timescale: u32,
    offset: SampleOffset,
    size: u32,
    dts_ticks: u64,
    cts_ticks: i32,
    edit_shift_ns: i64,
    duration_ticks: u32,
    is_keyframe: bool,
}

#[derive(Clone, Debug)]
struct PendingMoof {
    /// Bytes from the start of the `moof` to the box after it, and past any that is not the `mdat`.
    span: u64,
    samples: Vec<PendingSampleMeta>,
    end_dts: Vec<(u32, u64)>,
}

/// Streaming fMP4 demuxer for `SourceBuffer.appendBuffer()`.
pub struct MseMp4Parser {
    buf: Vec<u8>,
    init: Option<MseInitSegment>,
    pending_moof: Option<PendingMoof>,
    track_next_dts: HashMap<u32, u64>,
}

impl Default for MseMp4Parser {
    fn default() -> Self {
        Self::new()
    }
}

impl MseMp4Parser {
    pub fn new() -> Self {
        Self {
            buf: Vec::new(),
            init: None,
            pending_moof: None,
            track_next_dts: HashMap::new(),
        }
    }

    /// Current active init segment, if a `moov` has been parsed.
    pub fn init_segment(&self) -> Option<&MseInitSegment> {
        self.init.as_ref()
    }

    /// Whether an append stopped inside a media segment: a box is incomplete, or a
    /// `moof` still waits for its `mdat`.
    pub fn in_media_segment(&self) -> bool {
        self.init.is_some() && (self.pending_moof.is_some() || !self.buf.is_empty())
    }

    /// Discard partial box / pending `moof` on `SourceBuffer.abort()` or reset-parser-state.
    /// Keeps the last parsed init segment (per W3C MSE §3.5.2 reset parser state).
    pub fn reset_parser_state(&mut self) {
        self.buf.clear();
        self.pending_moof = None;
    }

    /// Feed an arbitrary byte slice from `SourceBuffer.appendBuffer()`.
    /// Consumes all complete top-level boxes, retaining only an incomplete trailing box.
    pub fn push(&mut self, chunk: &[u8]) -> Result<Vec<MseParseEvent>, Mp4Error> {
        let new_len = self
            .buf
            .len()
            .checked_add(chunk.len())
            .ok_or(Mp4Error::TooLarge)?;
        if new_len > MAX_MSE_PENDING_BYTES {
            self.buf.clear();
            self.pending_moof = None;
            return Err(Mp4Error::TooLarge);
        }
        self.buf.extend_from_slice(chunk);

        let mut events = Vec::new();
        let mut consumed = 0usize;

        while self.buf.len() - consumed >= 8 {
            let rem = &self.buf[consumed..];
            if be_u32(rem, 0) == 1 && rem.len() < 16 {
                break;
            }
            let header = parse_box_header(rem, 0)?;
            let Some(size_u64) = header.size else {
                self.buf.clear();
                self.pending_moof = None;
                return Err(Mp4Error::Malformed("unbounded top-level box in MSE"));
            };
            if size_u64 > MAX_MSE_BOX_BYTES as u64 {
                self.buf.clear();
                self.pending_moof = None;
                return Err(Mp4Error::TooLarge);
            }
            let total_size = size_u64 as usize;
            if rem.len() < total_size {
                break;
            }
            let payload_start = consumed + header.header_len as usize;
            let payload_end = consumed + total_size;
            let kind = header.kind;
            let hdr_len = header.header_len;

            let step_res = handle_top_box(
                &mut self.init,
                &mut self.pending_moof,
                &mut self.track_next_dts,
                &kind,
                hdr_len,
                size_u64,
                &self.buf[payload_start..payload_end],
                &mut events,
            );
            consumed += total_size;
            if let Err(err) = step_res {
                self.buf.drain(..consumed);
                return Err(err);
            }
        }

        if consumed > 0 {
            self.buf.drain(..consumed);
        }
        Ok(events)
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_top_box(
    init_slot: &mut Option<MseInitSegment>,
    pending_moof: &mut Option<PendingMoof>,
    track_next_dts: &mut HashMap<u32, u64>,
    kind: &[u8; 4],
    hdr_len: u64,
    total_size: u64,
    payload: &[u8],
    events: &mut Vec<MseParseEvent>,
) -> Result<(), Mp4Error> {
    match kind {
        b"moov" => {
            *pending_moof = None;
            let init = parse_mse_moov(payload)?;
            track_next_dts.clear();
            *init_slot = Some(init.clone());
            events.push(MseParseEvent::InitSegment(init));
        }
        b"sidx" => {
            pass_box(pending_moof, total_size)?;
            let (earliest_pts_ns, entries) = parse_sidx(payload)?;
            events.push(MseParseEvent::Sidx {
                earliest_pts_ns,
                entries,
            });
        }
        b"moof" => {
            let Some(init) = init_slot.as_ref() else {
                return Err(Mp4Error::Missing("moov"));
            };
            let pending = parse_mse_moof(payload, total_size, init, track_next_dts)?;
            *pending_moof = Some(pending);
        }
        b"mdat" => {
            if let Some(pending) = pending_moof.take() {
                let samples = extract_mdat_samples(&pending, hdr_len, payload)?;
                for (track_id, end_dts) in pending.end_dts {
                    track_next_dts.insert(track_id, end_dts);
                }
                events.push(MseParseEvent::Samples(samples));
            }
        }
        // Standard MSE non-sample boxes (`ftyp`, `styp`, `free`, `skip`, `emsg`, `prft`, `uuid`, ...):
        _ => pass_box(pending_moof, total_size)?,
    }
    Ok(())
}

/// A box between a `moof` and its `mdat` counts in the sample offsets.
fn pass_box(pending_moof: &mut Option<PendingMoof>, total_size: u64) -> Result<(), Mp4Error> {
    if let Some(pending) = pending_moof {
        pending.span = pending.span.checked_add(total_size).ok_or(Mp4Error::Malformed("moof+mdat size"))?;
    }
    Ok(())
}

fn ticks_to_ns(ticks: i128, timescale: u32) -> Result<i64, Mp4Error> {
    if timescale == 0 {
        return Err(Mp4Error::Malformed("zero timescale"));
    }
    let scaled = ticks
        .checked_mul(NS_PER_SECOND)
        .ok_or(Mp4Error::Malformed("timestamp overflow"))?
        / i128::from(timescale);
    i64::try_from(scaled).map_err(|_| Mp4Error::Malformed("timestamp out of i64 range"))
}

fn parse_mse_moov(moov: &[u8]) -> Result<MseInitSegment, Mp4Error> {
    let kids = children(moov)?;
    if has_encryption_child(&kids) {
        return Err(Mp4Error::Encrypted);
    }

    let mvhd = child(&kids, b"mvhd").ok_or(Mp4Error::Missing("mvhd"))?;
    let (version, mvhd) = full_box(mvhd, "mvhd")?;
    let (movie_timescale, mvhd_duration) = if version == 1 {
        need(mvhd, 0, 28, "mvhd v1")?;
        (be_u32(mvhd, 16), be_u64(mvhd, 20))
    } else if version == 0 {
        need(mvhd, 0, 16, "mvhd v0")?;
        (be_u32(mvhd, 8), u64::from(be_u32(mvhd, 12)))
    } else {
        return Err(Mp4Error::Malformed("mvhd version"));
    };
    if movie_timescale == 0 {
        return Err(Mp4Error::Malformed("mvhd timescale"));
    }

    let mut duration_ticks = (mvhd_duration != 0 && mvhd_duration != u64::from(u32::MAX) && mvhd_duration != u64::MAX)
        .then_some(mvhd_duration);
    let mut trex_defaults: HashMap<u32, (u32, u32, u32)> = HashMap::new();

    if let Some(mvex) = child(&kids, b"mvex") {
        let mvex_kids = children(mvex)?;
        if let Some(mehd) = child(&mvex_kids, b"mehd") {
            let (v, body) = full_box(mehd, "mehd")?;
            let dur = if v == 1 {
                need(body, 0, 8, "mehd v1")?;
                be_u64(body, 0)
            } else if v == 0 {
                need(body, 0, 4, "mehd v0")?;
                u64::from(be_u32(body, 0))
            } else {
                return Err(Mp4Error::Malformed("mehd version"));
            };
            if dur != 0 {
                duration_ticks = Some(dur);
            }
        }
        for (_, payload) in mvex_kids.iter().filter(|(k, _)| k == b"trex") {
            let (_, body) = full_box(payload, "trex")?;
            need(body, 0, 20, "trex")?;
            let id = be_u32(body, 0);
            let defaults = (be_u32(body, 8), be_u32(body, 12), be_u32(body, 16));
            trex_defaults.insert(id, defaults);
        }
    }

    let mut tracks = Vec::new();
    for (_, trak) in kids.iter().filter(|(k, _)| k == b"trak") {
        tracks.push(parse_mse_trak(trak, movie_timescale, &trex_defaults)?);
    }
    if tracks.is_empty() {
        return Err(Mp4Error::Missing("trak"));
    }

    Ok(MseInitSegment {
        movie_timescale,
        duration_ticks,
        tracks,
    })
}

fn parse_mse_trak(
    trak: &[u8],
    movie_timescale: u32,
    trex_defaults: &HashMap<u32, (u32, u32, u32)>,
) -> Result<MseTrackInfo, Mp4Error> {
    let kids = children(trak)?;
    if has_encryption_child(&kids) {
        return Err(Mp4Error::Encrypted);
    }
    let tkhd = child(&kids, b"tkhd").ok_or(Mp4Error::Missing("tkhd"))?;
    let (tkhd_ver, tkhd_body) = full_box(tkhd, "tkhd")?;
    let id_at = match tkhd_ver {
        0 => 8,
        1 => 16,
        _ => return Err(Mp4Error::Malformed("tkhd version")),
    };
    need(tkhd_body, id_at, 4, "tkhd track ID")?;
    let id = be_u32(tkhd_body, id_at);
    let tkhd_dims = track_dimensions(Some(tkhd))?;

    let mut edit_media_time = 0i64;
    // Empty edits ahead of the first media edit, in movie timescale ticks.
    let mut empty_ticks = 0i128;
    if let Some(edts) = child(&kids, b"edts") {
        if let Some(elst) = child(&children(edts)?, b"elst") {
            let (v, body) = full_box(elst, "elst")?;
            need(body, 0, 4, "elst count")?;
            let count = be_u32(body, 0) as usize;
            if count > MAX_EDITS {
                return Err(Mp4Error::Malformed("elst count"));
            }
            let entry_len = if v == 1 { 20 } else { 12 };
            need(body, 4, count * entry_len, "elst entries")?;
            for i in 0..count {
                let at = 4 + i * entry_len;
                let (segment_duration, media_time) = if v == 1 {
                    (be_u64(body, at), be_u64(body, at + 8) as i64)
                } else {
                    (u64::from(be_u32(body, at)), i64::from(be_i32(body, at + 4)))
                };
                if media_time >= 0 {
                    edit_media_time = media_time;
                    break;
                }
                empty_ticks += i128::from(segment_duration);
            }
        }
    }

    let mdia = child(&kids, b"mdia").ok_or(Mp4Error::Missing("mdia"))?;
    let mdia_kids = children(mdia)?;
    let mdhd = child(&mdia_kids, b"mdhd").ok_or(Mp4Error::Missing("mdhd"))?;
    let (mdhd_ver, mdhd_body) = full_box(mdhd, "mdhd")?;
    let scale_at = match mdhd_ver {
        0 => 8,
        1 => 16,
        _ => return Err(Mp4Error::Malformed("mdhd version")),
    };
    need(mdhd_body, scale_at, 4, "mdhd timescale")?;
    let timescale = be_u32(mdhd_body, scale_at);
    if timescale == 0 {
        return Err(Mp4Error::Malformed("mdhd timescale"));
    }
    // Three 5-bit letters after the timescale and duration.
    let language_at = scale_at + if mdhd_ver == 0 { 8 } else { 12 };
    let language = mdhd_body.get(language_at..language_at + 2).map_or_else(String::new, |b| {
        let packed = u16::from_be_bytes([b[0], b[1]]);
        let letters = [10, 5, 0].map(|shift| ((packed >> shift) & 31) as u8 + 0x60);
        if letters.iter().all(u8::is_ascii_lowercase) { letters.iter().map(|&c| char::from(c)).collect() } else { String::new() }
    });

    let hdlr = child(&mdia_kids, b"hdlr").ok_or(Mp4Error::Missing("hdlr"))?;
    let (_, hdlr_body) = full_box(hdlr, "hdlr")?;
    need(hdlr_body, 4, 4, "hdlr handler")?;
    let handler = [hdlr_body[4], hdlr_body[5], hdlr_body[6], hdlr_body[7]];

    let minf = child(&mdia_kids, b"minf").ok_or(Mp4Error::Missing("minf"))?;
    let minf_kids = children(minf)?;
    let stbl = child(&minf_kids, b"stbl").ok_or(Mp4Error::Missing("stbl"))?;
    let stbl_kids = children(stbl)?;
    let stsd = child(&stbl_kids, b"stsd").ok_or(Mp4Error::Missing("stsd"))?;

    let codec = match &handler {
        b"vide" => {
            let (codec, width, height, color) = parse_mse_video_entry(stsd, tkhd_dims)?;
            MseTrackCodec::Video {
                codec,
                width,
                height,
                color,
                orientation: track_orientation(Some(tkhd))?,
            }
        }
        b"soun" => parse_mse_audio_entry(stsd, timescale)?,
        _ => MseTrackCodec::Unsupported(String::from_utf8_lossy(&handler).into_owned()),
    };

    let edit_shift_ns = ticks_to_ns(empty_ticks, movie_timescale)?
        .checked_sub(ticks_to_ns(i128::from(edit_media_time), timescale)?)
        .ok_or(Mp4Error::Malformed("timestamp overflow"))?;

    let (default_duration, default_size, default_flags) =
        trex_defaults.get(&id).copied().unwrap_or((0, 0, 0));

    Ok(MseTrackInfo {
        id,
        timescale,
        default_duration,
        default_size,
        default_flags,
        edit_media_time,
        edit_shift_ns,
        language,
        codec,
    })
}

fn parse_sidx(data: &[u8]) -> Result<(i64, Vec<MseSidxEntry>), Mp4Error> {
    let (version, mut body) = full_box(data, "sidx")?;
    let _ref_id = be_u32(take(&mut body, 4, "sidx ref_id")?, 0);
    let timescale = be_u32(take(&mut body, 4, "sidx timescale")?, 0);
    if timescale == 0 {
        return Err(Mp4Error::Malformed("sidx timescale"));
    }
    let earliest_pts = match version {
        0 => {
            let pts = u64::from(be_u32(take(&mut body, 4, "sidx earliest_pts")?, 0));
            let _first_off = take(&mut body, 4, "sidx first_offset")?;
            pts
        }
        1 => {
            let pts = be_u64(take(&mut body, 8, "sidx earliest_pts")?, 0);
            let _first_off = take(&mut body, 8, "sidx first_offset")?;
            pts
        }
        _ => return Err(Mp4Error::Malformed("sidx version")),
    };
    let _reserved = take(&mut body, 2, "sidx reserved")?;
    let count = usize::from(be_u16(take(&mut body, 2, "sidx reference_count")?, 0));
    if count > MAX_SIDX_ENTRIES {
        return Err(Mp4Error::TooLarge);
    }
    need(body, 0, count * 12, "sidx entries")?;
    let mut entries = Vec::with_capacity(count);
    for _ in 0..count {
        let w0 = be_u32(take(&mut body, 4, "sidx entry")?, 0);
        let dur = be_u32(take(&mut body, 4, "sidx entry")?, 0);
        let w2 = be_u32(take(&mut body, 4, "sidx entry")?, 0);
        entries.push(MseSidxEntry {
            reference_size: w0 & 0x7fff_ffff,
            subsegment_duration_ns: ticks_to_ns(i128::from(dur), timescale)?,
            starts_with_sap: (w2 & 0x8000_0000) != 0,
        });
    }
    let earliest_pts_ns = ticks_to_ns(i128::from(earliest_pts), timescale)?;
    Ok((earliest_pts_ns, entries))
}

fn parse_mse_moof(
    moof: &[u8],
    moof_size: u64,
    init: &MseInitSegment,
    prev_dts: &HashMap<u32, u64>,
) -> Result<PendingMoof, Mp4Error> {
    let moof_kids = children(moof)?;
    if has_encryption_child(&moof_kids) {
        return Err(Mp4Error::Encrypted);
    }
    let mut samples = Vec::new();
    let mut track_dts: HashMap<u32, u64> = HashMap::new();
    let mut implicit_mdat_pos: u64 = 0;

    for (_, traf) in moof_kids.iter().filter(|(k, _)| k == b"traf") {
        let traf_kids = children(traf)?;
        if has_encryption_child(&traf_kids) {
            return Err(Mp4Error::Encrypted);
        }
        let tfhd = child(&traf_kids, b"tfhd").ok_or(Mp4Error::Missing("tfhd"))?;
        let (tfhd_ver, mut tfhd_body) = full_box(tfhd, "tfhd")?;
        if tfhd_ver != 0 {
            return Err(Mp4Error::Malformed("tfhd version"));
        }
        let tfhd_flags = be_u32(tfhd, 0) & 0x00ff_ffff;
        let track_id = be_u32(take(&mut tfhd_body, 4, "tfhd track ID")?, 0);
        let track = init
            .tracks
            .iter()
            .find(|t| t.id == track_id)
            .ok_or(Mp4Error::Malformed("tfhd unknown track ID"))?;

        let mut base_data_offset: Option<u64> = None;
        if tfhd_flags & 0x000001 != 0 {
            base_data_offset = Some(be_u64(take(&mut tfhd_body, 8, "tfhd base_data_offset")?, 0));
        }
        if tfhd_flags & 0x000002 != 0 {
            let _ = take(&mut tfhd_body, 4, "tfhd sample_description_index")?;
        }
        let default_duration = if tfhd_flags & 0x000008 != 0 {
            be_u32(take(&mut tfhd_body, 4, "tfhd default_duration")?, 0)
        } else {
            track.default_duration
        };
        let default_size = if tfhd_flags & 0x000010 != 0 {
            be_u32(take(&mut tfhd_body, 4, "tfhd default_size")?, 0)
        } else {
            track.default_size
        };
        let default_flags = if tfhd_flags & 0x000020 != 0 {
            be_u32(take(&mut tfhd_body, 4, "tfhd default_flags")?, 0)
        } else {
            track.default_flags
        };
        let default_base_is_moof = (tfhd_flags & 0x020000) != 0;

        let mut cur_dts = if let Some(tfdt) = child(&traf_kids, b"tfdt") {
            let (v, mut data) = full_box(tfdt, "tfdt")?;
            match v {
                0 => u64::from(be_u32(take(&mut data, 4, "tfdt v0")?, 0)),
                1 => be_u64(take(&mut data, 8, "tfdt v1")?, 0),
                _ => return Err(Mp4Error::Malformed("tfdt version")),
            }
        } else {
            track_dts
                .get(&track_id)
                .copied()
                .or_else(|| prev_dts.get(&track_id).copied())
                .unwrap_or(0)
        };

        let mut last_offset: Option<SampleOffset> = None;
        for (_, trun) in traf_kids.iter().filter(|(k, _)| k == b"trun") {
            let (trun_ver, mut data) = full_box(trun, "trun")?;
            if trun_ver > 1 {
                return Err(Mp4Error::Malformed("trun version"));
            }
            let flags = be_u32(trun, 0) & 0x00ff_ffff;
            let count = be_u32(take(&mut data, 4, "trun sample_count")?, 0) as usize;
            if samples
                .len()
                .checked_add(count)
                .is_none_or(|n| n > MAX_MSE_SAMPLES_PER_MOOF)
            {
                return Err(Mp4Error::TooLarge);
            }

            let mut sample_offset = if flags & 0x000001 != 0 {
                let data_offset = be_i32(take(&mut data, 4, "trun data_offset")?, 0);
                if default_base_is_moof || base_data_offset.is_none() || base_data_offset == Some(0)
                {
                    SampleOffset::FromMoof(i64::from(data_offset))
                } else {
                    let base = i64::try_from(base_data_offset.unwrap())
                        .map_err(|_| Mp4Error::Malformed("tfhd base_data_offset"))?;
                    SampleOffset::FromMoof(
                        base.checked_add(i64::from(data_offset))
                            .ok_or(Mp4Error::Malformed("trun data_offset"))?,
                    )
                }
            } else if let Some(prev) = last_offset {
                prev
            } else {
                SampleOffset::FromMdatPayload(implicit_mdat_pos)
            };

            let first_flags = if flags & 0x000004 != 0 {
                Some(be_u32(take(&mut data, 4, "trun first_sample_flags")?, 0))
            } else {
                None
            };
            let fields = flags & 0x0f00;
            if first_flags.is_some() && (fields & 0x0400) != 0 {
                return Err(Mp4Error::Malformed("conflicting trun sample flags"));
            }
            let entry_len = (fields.count_ones() as usize) * 4;
            let total_entry_bytes = count.checked_mul(entry_len).ok_or(Mp4Error::TooLarge)?;
            need(data, 0, total_entry_bytes, "trun entries")?;

            samples.try_reserve(count).map_err(|_| Mp4Error::TooLarge)?;
            for nth in 0..count {
                let duration = if fields & 0x0100 != 0 {
                    be_u32(take(&mut data, 4, "trun duration")?, 0)
                } else {
                    default_duration
                };
                let size = if fields & 0x0200 != 0 {
                    be_u32(take(&mut data, 4, "trun size")?, 0)
                } else {
                    default_size
                };
                let def_flags = if nth == 0 {
                    first_flags.unwrap_or(default_flags)
                } else {
                    default_flags
                };
                let sample_flags = if fields & 0x0400 != 0 {
                    be_u32(take(&mut data, 4, "trun flags")?, 0)
                } else {
                    def_flags
                };
                // Signed composition offset in both v0 and v1 (matches YouTube/FFmpeg muxers).
                let cts = if fields & 0x0800 != 0 {
                    be_i32(take(&mut data, 4, "trun cts")?, 0)
                } else {
                    0
                };
                let is_keyframe = if track.codec.is_audio() {
                    true
                } else {
                    let is_non_sync = (sample_flags & 0x0001_0000) != 0;
                    let depends_on = (sample_flags >> 24) & 3;
                    !is_non_sync && depends_on != 1
                };
                samples.push(PendingSampleMeta {
                    track_id,
                    timescale: track.timescale,
                    offset: sample_offset,
                    size,
                    dts_ticks: cur_dts,
                    cts_ticks: cts,
                    edit_shift_ns: track.edit_shift_ns,
                    duration_ticks: duration,
                    is_keyframe,
                });
                cur_dts = cur_dts
                    .checked_add(u64::from(duration))
                    .ok_or(Mp4Error::Malformed("trun time overflow"))?;
                sample_offset = match sample_offset {
                    SampleOffset::FromMoof(o) => SampleOffset::FromMoof(
                        o.checked_add(i64::from(size))
                            .ok_or(Mp4Error::Malformed("trun byte offset"))?,
                    ),
                    SampleOffset::FromMdatPayload(o) => SampleOffset::FromMdatPayload(
                        o.checked_add(u64::from(size))
                            .ok_or(Mp4Error::Malformed("trun byte offset"))?,
                    ),
                };
                implicit_mdat_pos = implicit_mdat_pos
                    .checked_add(u64::from(size))
                    .ok_or(Mp4Error::Malformed("trun byte offset"))?;
            }
            last_offset = Some(sample_offset);
        }
        track_dts.insert(track_id, cur_dts);
    }

    Ok(PendingMoof {
        span: moof_size,
        samples,
        end_dts: track_dts.into_iter().collect(),
    })
}

fn extract_mdat_samples(
    pending: &PendingMoof,
    mdat_hdr_len: u64,
    mdat_payload: &[u8],
) -> Result<Vec<MseSample>, Mp4Error> {
    let moof_plus_mdat_hdr = i64::try_from(
        pending
            .span
            .checked_add(mdat_hdr_len)
            .ok_or(Mp4Error::Malformed("moof+mdat size"))?,
    )
    .map_err(|_| Mp4Error::Malformed("moof+mdat size"))?;

    let mut out = Vec::with_capacity(pending.samples.len());
    for meta in &pending.samples {
        let start_u64 = match meta.offset {
            SampleOffset::FromMoof(rel) => {
                let adj = rel
                    .checked_sub(moof_plus_mdat_hdr)
                    .ok_or(Mp4Error::Malformed("trun data_offset before mdat"))?;
                u64::try_from(adj).map_err(|_| Mp4Error::Malformed("trun data_offset before mdat"))?
            }
            SampleOffset::FromMdatPayload(off) => off,
        };
        let start = usize::try_from(start_u64).map_err(|_| Mp4Error::Malformed("mdat offset"))?;
        let end = start
            .checked_add(meta.size as usize)
            .ok_or(Mp4Error::Malformed("mdat sample extent"))?;
        let slice = mdat_payload
            .get(start..end)
            .ok_or(Mp4Error::Malformed("sample outside mdat"))?;

        let shifted = |ticks: i128| {
            ticks_to_ns(ticks, meta.timescale)?
                .checked_add(meta.edit_shift_ns)
                .ok_or(Mp4Error::Malformed("timestamp overflow"))
        };
        let dts_ns = shifted(i128::from(meta.dts_ticks))?;
        let pts_ns = shifted(i128::from(meta.dts_ticks) + i128::from(meta.cts_ticks))?;
        let duration_ns = ticks_to_ns(i128::from(meta.duration_ticks), meta.timescale)?;

        out.push(MseSample {
            track_id: meta.track_id,
            dts_ns,
            pts_ns,
            duration_ns,
            is_keyframe: meta.is_keyframe,
            bytes: slice.to_vec(),
        });
    }
    Ok(out)
}
