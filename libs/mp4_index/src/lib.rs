#![forbid(unsafe_code)]

//! MP4 sample index for range-streaming playback and stateless MSE streaming demuxing.
//!
//! A remote MP4 can be played without fetching it whole: the `moov` box
//! (a few hundred KB to a few MB, usually at the front) lists every video
//! sample's byte range, decode/presentation time and whether it is a
//! keyframe. With that index a player asks the server for exactly the
//! bytes it is about to decode — and can start at minute forty with one
//! request. The index also reads the video parameter sets and AAC/Opus config.
//!
//! For browser Media Source Extensions (MSE / YouTube fMP4), [`MseMp4Parser`]
//! parses arbitrary chunked byte streams containing `ftyp`/`moov`/`sidx`/`moof`/`mdat`
//! with `avc1`/`avc3`, `hvc1`/`hev1`, `vp09` (`vpcC`), `av01` (`av1C`), `mp4a` (`esds`),
//! and `Opus` (`dOps`), rejecting encrypted content (`encv`/`enca`/`sinf`) cleanly.
//! Everything is bounds-checked; a hostile file yields an error, never a panic.

mod codecs;
mod fragment;
mod mse;
mod tracks;

#[cfg(test)]
mod mse_tests;
#[cfg(test)]
mod tests;

pub use codecs::{
    parse_av1c, parse_avcc_with, parse_colr, parse_dops, parse_vpcc, Av1Config, ColorBox,
    MseVideoCodec, OpusTrack, Vp9Config, FlacTrack,
};
pub use fragment::{
    FragmentSample, FragmentTrack, Fragments, PcmFormat, PcmRun, Run, SampleAt, MAX_MOOF_BYTES,
};
pub use mse::{
    MseInitSegment, MseMp4Parser, MseParseEvent, MseSample, MseSidxEntry, MseTrackCodec,
    MseTrackInfo, MAX_MSE_BOX_BYTES, MAX_MSE_PENDING_BYTES,
};
pub use tracks::{aac_track, audio_edit, tracks, AacTrack, AudioEdit, Track, TrackSample};

pub(crate) use tracks::aac_setup;

use std::fmt;

/// Time unit used throughout: 100-nanosecond ticks (the platform
/// decoders' unit).
pub const HNS_PER_SECOND: i64 = 10_000_000;

/// Largest `moov` a caller should fetch. A ten-hour tape indexes in a few
/// MB; sixty-four leaves room and still refuses nonsense.
pub const MAX_MOOV_BYTES: u64 = 64 * 1024 * 1024;
/// Sample count ceiling (a day of 60 fps is ~5M).
pub const MAX_SAMPLES: usize = 8_000_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Mp4Error {
    /// The bytes are not an ISO BMFF box structure at all.
    NotMp4,
    /// A required box is missing (`stbl`, `stsz`…).
    Missing(&'static str),
    /// A box is malformed or truncated.
    Malformed(&'static str),
    /// A fragmented file's samples are in its fragments: use [`Fragments`].
    Fragmented,
    /// No track with a video handler.
    NoVideoTrack,
    /// An encrypted media track (`encv`/`enca`/`sinf`).
    Encrypted,
    TooLarge,
}

impl fmt::Display for Mp4Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Mp4Error::NotMp4 => write!(f, "not an mp4 file"),
            Mp4Error::Missing(what) => write!(f, "mp4 index: missing {what}"),
            Mp4Error::Malformed(what) => write!(f, "mp4 index: malformed {what}"),
            Mp4Error::Fragmented => {
                write!(f, "a fragmented file's samples are in its fragments: use `Fragments`")
            }
            Mp4Error::NoVideoTrack => write!(f, "mp4 has no video track"),
            Mp4Error::Encrypted => write!(f, "encrypted media track is not supported"),
            Mp4Error::TooLarge => write!(f, "mp4 index over the size limit"),
        }
    }
}

impl std::error::Error for Mp4Error {}

/// A top-level box header as it sits in the file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoxHeader {
    pub kind: [u8; 4],
    /// Offset of the box (its header) in the file.
    pub offset: u64,
    /// Whole box size, header included. `None` = extends to end of file.
    pub size: Option<u64>,
    /// Header length: 8, or 16 with a 64-bit size.
    pub header_len: u64,
}

impl BoxHeader {
    pub fn kind_str(&self) -> String {
        String::from_utf8_lossy(&self.kind).into_owned()
    }

    /// Payload bounds within a container whose first byte has offset zero.
    pub(crate) fn payload_range(&self, container_len: usize) -> Option<std::ops::Range<usize>> {
        let remaining = (container_len as u64).checked_sub(self.offset)?;
        let size = self.size.unwrap_or(remaining);
        if size < self.header_len || size > remaining {
            return None;
        }
        let start = usize::try_from(self.offset.checked_add(self.header_len)?).ok()?;
        let end = usize::try_from(self.offset.checked_add(size)?).ok()?;
        Some(start..end)
    }
}

/// Parse one box header at the start of `bytes` (which must hold at least
/// 8 bytes, 16 for a large box). `offset` is where those bytes sit in the
/// file, for the header's own record.
pub fn parse_box_header(bytes: &[u8], offset: u64) -> Result<BoxHeader, Mp4Error> {
    if bytes.len() < 8 {
        return Err(Mp4Error::Malformed("box header"));
    }
    let size32 = be_u32(bytes, 0) as u64;
    let kind = [bytes[4], bytes[5], bytes[6], bytes[7]];
    if !kind.iter().all(|b| b.is_ascii_graphic() || *b == b' ') {
        return Err(Mp4Error::NotMp4);
    }
    match size32 {
        0 => Ok(BoxHeader { kind, offset, size: None, header_len: 8 }),
        1 => {
            if bytes.len() < 16 {
                return Err(Mp4Error::Malformed("large box header"));
            }
            let size = be_u64(bytes, 8);
            if size < 16 {
                return Err(Mp4Error::Malformed("large box size"));
            }
            Ok(BoxHeader { kind, offset, size: Some(size), header_len: 16 })
        }
        s if s < 8 => Err(Mp4Error::Malformed("box size")),
        s => Ok(BoxHeader { kind, offset, size: Some(s), header_len: 8 }),
    }
}

/// The codec of the video track.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VideoCodec {
    H264 {
        /// Raw SPS / PPS NAL units (no start codes, no length prefixes).
        sps: Vec<Vec<u8>>,
        pps: Vec<Vec<u8>>,
        /// Bytes of the length prefix before each NAL in a sample (1, 2 or 4).
        nal_length_size: u8,
    },
    Hevc {
        vps: Vec<Vec<u8>>,
        sps: Vec<Vec<u8>>,
        pps: Vec<Vec<u8>>,
        /// Prefix and suffix SEI from the config, in file order.
        sei: Vec<Vec<u8>>,
        nal_length_size: u8,
    },
    /// Something this index does not decode; the sample entry's fourcc.
    Other(String),
}

/// One video sample: where it is and when it shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sample {
    pub offset: u64,
    pub size: u32,
    /// Decode timestamp; samples are listed in decode order.
    pub dts_100ns: i64,
    /// Presentation timestamp (dts + composition offset), zero-based.
    pub pts_100ns: i64,
    pub sync: bool,
}

/// A clockwise turn in quarter turns.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Rotation {
    #[default]
    Deg0,
    Deg90,
    Deg180,
    Deg270,
}

/// How a track's coded pictures are shown, from its `tkhd` matrix: mirrored left to right
/// (when `mirrored`), then turned clockwise by `rotation`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct TrackOrientation {
    pub rotation: Rotation,
    pub mirrored: bool,
}

impl TrackOrientation {
    /// From the linear part of a `tkhd` matrix, which shows the picture point `(x, y)` at
    /// `(a*x + c*y, b*x + d*y)`, y down. Only the signs count; a matrix that is no quarter turn
    /// with or without a mirror (a skew, a free rotation, all zero) reads as upright.
    pub fn from_matrix(a: i32, b: i32, c: i32, d: i32) -> Self {
        let mirrored = if a != 0 && d != 0 && b == 0 && c == 0 {
            (a < 0) != (d < 0)
        } else if b != 0 && c != 0 && a == 0 && d == 0 {
            (b < 0) == (c < 0)
        } else {
            return Self::default();
        };
        // Where the x axis of the picture points once the mirror is taken out.
        let flip = if mirrored { -1 } else { 1 };
        let rotation = match (a.signum() * flip, b.signum() * flip) {
            (1, _) => Rotation::Deg0,
            (_, 1) => Rotation::Deg90,
            (-1, _) => Rotation::Deg180,
            _ => Rotation::Deg270,
        };
        Self { rotation, mirrored }
    }

    /// The size a `width` x `height` coded picture is shown at.
    pub fn display_size(self, width: u32, height: u32) -> (u32, u32) {
        match self.rotation {
            Rotation::Deg0 | Rotation::Deg180 => (width, height),
            Rotation::Deg90 | Rotation::Deg270 => (height, width),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Mp4Index {
    pub timescale: u32,
    pub duration_100ns: i64,
    /// The coded size; [`TrackOrientation::display_size`] gives the size it is shown at.
    pub width: u32,
    pub height: u32,
    pub orientation: TrackOrientation,
    pub codec: VideoCodec,
    /// Video samples in decode order.
    pub samples: Vec<Sample>,
}

impl Mp4Index {
    /// Index of the last keyframe at or before `pts` — where a seek to
    /// `pts` must start decoding. The first sample when nothing precedes.
    pub fn sync_sample_before(&self, pts_100ns: i64) -> usize {
        let mut best = 0;
        for (i, s) in self.samples.iter().enumerate() {
            if s.sync && s.pts_100ns <= pts_100ns {
                best = i;
            }
            if s.dts_100ns > pts_100ns {
                break;
            }
        }
        best
    }

    /// Total bytes of video samples (audio and everything else excluded).
    pub fn video_bytes(&self) -> u64 {
        self.samples.iter().map(|s| s.size as u64).sum()
    }
}

// ------------------------------------------------------------------ bytes

pub(crate) fn be_u16(b: &[u8], at: usize) -> u16 {
    u16::from_be_bytes([b[at], b[at + 1]])
}

pub(crate) fn be_u32(b: &[u8], at: usize) -> u32 {
    u32::from_be_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

pub(crate) fn be_i32(b: &[u8], at: usize) -> i32 {
    i32::from_be_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

pub(crate) fn be_u64(b: &[u8], at: usize) -> u64 {
    u64::from_be_bytes([
        b[at], b[at + 1], b[at + 2], b[at + 3], b[at + 4], b[at + 5], b[at + 6], b[at + 7],
    ])
}

pub(crate) fn need(b: &[u8], at: usize, len: usize, what: &'static str) -> Result<(), Mp4Error> {
    if at.checked_add(len).map(|end| end <= b.len()).unwrap_or(false) {
        Ok(())
    } else {
        Err(Mp4Error::Malformed(what))
    }
}

/// Consume a field within its enclosing record.
pub(crate) fn take<'a>(data: &mut &'a [u8], len: usize, what: &'static str) -> Result<&'a [u8], Mp4Error> {
    let field = data.get(..len).ok_or(Mp4Error::Malformed(what))?;
    *data = &data[len..];
    Ok(field)
}

/// Iterate the child boxes inside `data` (the payload of a container box).
pub(crate) fn children(data: &[u8]) -> Result<Vec<([u8; 4], &[u8])>, Mp4Error> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while data.len() - pos >= 8 {
        let header = parse_box_header(&data[pos..], pos as u64)?;
        let range = header.payload_range(data.len()).ok_or(Mp4Error::Malformed("child box size"))?;
        pos = range.end;
        out.push((header.kind, &data[range]));
        if out.len() > 4096 {
            return Err(Mp4Error::Malformed("too many child boxes"));
        }
    }
    Ok(out)
}

pub(crate) fn child<'a>(kids: &[([u8; 4], &'a [u8])], kind: &[u8; 4]) -> Option<&'a [u8]> {
    kids.iter().find(|(k, _)| k == kind).map(|(_, d)| *d)
}

/// Full-box version byte + 3 flag bytes, then the payload.
pub(crate) fn full_box<'a>(data: &'a [u8], what: &'static str) -> Result<(u8, &'a [u8]), Mp4Error> {
    need(data, 0, 4, what)?;
    Ok((data[0], &data[4..]))
}

pub(crate) fn whole_box(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + 8);
    out.extend_from_slice(&(payload.len() as u32 + 8).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(payload);
    out
}

fn to_hns(value: i64, timescale: u32) -> i64 {
    if timescale == 0 {
        return 0;
    }
    ((value as i128 * HNS_PER_SECOND as i128) / timescale as i128) as i64
}

pub(crate) fn first_sample_entry(stsd: &[u8]) -> Result<([u8; 4], &[u8]), Mp4Error> {
    let (_, stsd) = full_box(stsd, "stsd")?;
    need(stsd, 0, 4, "stsd count")?;
    children(&stsd[4..])?.into_iter().next().ok_or(Mp4Error::Malformed("stsd entries"))
}

// ------------------------------------------------------------------ moov

/// Parse the payload of a `moov` box (everything after its 8/16-byte
/// header) into the video track's sample index.
pub fn parse_moov(moov: &[u8]) -> Result<Mp4Index, Mp4Error> {
    first_valid(video_tracks(moov)?.map(|track| track?.index()))
}

/// Preserve the first track error when none of the video tracks can be read.
pub(crate) fn first_valid<T>(tracks: impl Iterator<Item = Result<T, Mp4Error>>) -> Result<T, Mp4Error> {
    let mut first_error = None;
    for track in tracks {
        match track {
            Ok(value) => return Ok(value),
            Err(error) => {
                first_error.get_or_insert(error);
            }
        }
    }
    Err(first_error.unwrap_or(Mp4Error::NoVideoTrack))
}

fn video_tracks(moov: &[u8]) -> Result<impl Iterator<Item = Result<VideoTrack<'_>, Mp4Error>>, Mp4Error> {
    if moov.len() as u64 > MAX_MOOV_BYTES {
        return Err(Mp4Error::TooLarge);
    }
    let kids = children(moov)?;
    if kids.iter().any(|(k, _)| k == b"mvex") {
        return Err(Mp4Error::Fragmented);
    }
    Ok(kids
        .into_iter()
        .filter(|(kind, _)| kind == b"trak")
        .filter_map(|(_, trak)| parse_trak(trak).transpose()))
}

struct VideoTrack<'a> {
    timescale: u32,
    duration: i64,
    tkhd: Option<&'a [u8]>,
    minf: Option<&'a [u8]>,
}

fn parse_trak(trak: &[u8]) -> Result<Option<VideoTrack<'_>>, Mp4Error> {
    let kids = children(trak)?;
    let mdia = child(&kids, b"mdia").ok_or(Mp4Error::Missing("mdia"))?;
    let mdia_kids = children(mdia)?;
    let hdlr = child(&mdia_kids, b"hdlr").ok_or(Mp4Error::Missing("hdlr"))?;
    let (_, hdlr) = full_box(hdlr, "hdlr")?;
    need(hdlr, 4, 4, "hdlr handler")?;
    if &hdlr[4..8] != b"vide" {
        return Ok(None);
    }
    let mdhd = child(&mdia_kids, b"mdhd").ok_or(Mp4Error::Missing("mdhd"))?;
    let (version, mdhd) = full_box(mdhd, "mdhd")?;
    let (timescale, duration) = if version == 1 {
        need(mdhd, 0, 28, "mdhd v1")?;
        (be_u32(mdhd, 16), be_u64(mdhd, 20) as i64)
    } else {
        need(mdhd, 0, 16, "mdhd v0")?;
        (be_u32(mdhd, 8), be_u32(mdhd, 12) as i64)
    };
    if timescale == 0 {
        return Err(Mp4Error::Malformed("mdhd timescale"));
    }
    Ok(Some(VideoTrack {
        timescale,
        duration,
        tkhd: child(&kids, b"tkhd"),
        minf: child(&mdia_kids, b"minf"),
    }))
}

pub(crate) fn track_dimensions(tkhd: Option<&[u8]>) -> Result<(u32, u32), Mp4Error> {
    let (mut width, mut height) = (0u32, 0u32);
    if let Some(tkhd) = tkhd {
        let (version, tkhd) = full_box(tkhd, "tkhd")?;
        let base = if version == 1 { 32 } else { 20 };
        // reserved(8) layer(2) alt_group(2) volume(2) reserved(2) matrix(36)
        let at = base + 8 + 2 + 2 + 2 + 2 + 36;
        if tkhd.len() >= at + 8 {
            width = be_u32(tkhd, at) >> 16;
            height = be_u32(tkhd, at + 4) >> 16;
        }
    }
    Ok((width, height))
}

pub(crate) fn track_orientation(tkhd: Option<&[u8]>) -> Result<TrackOrientation, Mp4Error> {
    let Some(tkhd) = tkhd else { return Ok(TrackOrientation::default()) };
    let (version, tkhd) = full_box(tkhd, "tkhd")?;
    // reserved(8) layer(2) alt_group(2) volume(2) reserved(2), then the matrix {a b u c d v x y w}
    let at = if version == 1 { 32 } else { 20 } + 8 + 2 + 2 + 2 + 2;
    if tkhd.len() < at + 36 {
        return Ok(TrackOrientation::default());
    }
    Ok(TrackOrientation::from_matrix(be_i32(tkhd, at), be_i32(tkhd, at + 4), be_i32(tkhd, at + 12), be_i32(tkhd, at + 16)))
}

impl<'a> VideoTrack<'a> {
    fn sample_boxes(&self) -> Result<Vec<([u8; 4], &'a [u8])>, Mp4Error> {
        let minf = self.minf.ok_or(Mp4Error::Missing("minf"))?;
        let stbl = child(&children(minf)?, b"stbl").ok_or(Mp4Error::Missing("stbl"))?;
        children(stbl)
    }

    fn index(self) -> Result<Mp4Index, Mp4Error> {
        let dimensions = track_dimensions(self.tkhd)?;
        let boxes = self.sample_boxes()?;
        let (codec, width, height) = video_codec(child(&boxes, b"stsd"), dimensions)?;
        let table = sample_table(&boxes)?;
        let (min_cts, duration_100ns) = table.presentation_timing(self.timescale, self.duration);
        let samples = (0..table.sizes.len())
            .map(|i| Sample {
                offset: table.offsets[i],
                size: table.sizes[i],
                dts_100ns: to_hns(table.dts[i], self.timescale),
                pts_100ns: to_hns(table.cts(i) - min_cts, self.timescale),
                sync: table.sync[i],
            })
            .collect();
        Ok(Mp4Index {
            timescale: self.timescale,
            duration_100ns,
            width,
            height,
            orientation: track_orientation(self.tkhd)?,
            codec,
            samples,
        })
    }
}

pub(crate) fn video_codec(
    stsd: Option<&[u8]>,
    (mut width, mut height): (u32, u32),
) -> Result<(VideoCodec, u32, u32), Mp4Error> {
    let stsd = stsd.ok_or(Mp4Error::Missing("stsd"))?;
    let (fourcc, entry) = first_sample_entry(stsd)?;
    if &fourcc == b"encv" {
        return Err(Mp4Error::Encrypted);
    }
    let codec = if matches!(&fourcc, b"avc1" | b"avc3" | b"hvc1" | b"hev1") {
        // VisualSampleEntry: 78 bytes before the child boxes.
        need(entry, 0, 78, "visual sample entry")?;
        if width == 0 || height == 0 {
            width = be_u16(entry, 24) as u32;
            height = be_u16(entry, 26) as u32;
        }
        let ext = children(&entry[78..])?;
        if codecs::has_encryption_child(&ext) {
            return Err(Mp4Error::Encrypted);
        }
        if matches!(&fourcc, b"hvc1" | b"hev1") {
            parse_hvcc(child(&ext, b"hvcC").ok_or(Mp4Error::Missing("hvcC"))?)?
        } else {
            let avcc = child(&ext, b"avcC").ok_or(Mp4Error::Missing("avcC"))?;
            let (sps, pps, nal_length_size) = parse_avcc_with(avcc, &fourcc == b"avc3")?;
            VideoCodec::H264 { sps, pps, nal_length_size }
        }
    } else {
        if entry.len() >= 78 {
            if let Ok(ext) = children(&entry[78..]) {
                if codecs::has_encryption_child(&ext) {
                    return Err(Mp4Error::Encrypted);
                }
            }
        }
        VideoCodec::Other(String::from_utf8_lossy(&fourcc).into_owned())
    };

    Ok((codec, width, height))
}

/// One track's sample table in its own timescale ticks: what `stts`,
/// `ctts`, `stsz`, `stsc`/`stco` and `stss` say, per sample, decode order.
pub(crate) struct SampleTable {
    pub(crate) dts: Vec<i64>,
    pub(crate) durations: Vec<u32>,
    /// Composition offsets (empty: all zero). `ctts` v0 values are
    /// reinterpreted as signed 32-bit, as every writer means them.
    pub(crate) cts_offsets: Vec<i64>,
    pub(crate) sizes: Vec<u32>,
    pub(crate) offsets: Vec<u64>,
    pub(crate) sync: Vec<bool>,
}

impl SampleTable {
    fn cts(&self, i: usize) -> i64 {
        self.dts[i] + self.cts_offsets.get(i).copied().unwrap_or(0)
    }

    /// Earliest composition time in track ticks, and the duration in 100 ns units.
    fn presentation_timing(&self, timescale: u32, duration: i64) -> (i64, i64) {
        let min_cts = (0..self.dts.len()).map(|i| self.cts(i)).min().unwrap_or(0);
        let last_pts = self.dts.len().checked_sub(1).map(|i| self.cts(i) - min_cts).unwrap_or(0);
        (min_cts, to_hns(duration, timescale).max(to_hns(last_pts, timescale)))
    }
}

pub(crate) fn sample_table(stbl_kids: &[([u8; 4], &[u8])]) -> Result<SampleTable, Mp4Error> {
    // ---- timing
    let stts = child(stbl_kids, b"stts").ok_or(Mp4Error::Missing("stts"))?;
    let (_, stts) = full_box(stts, "stts")?;
    need(stts, 0, 4, "stts count")?;
    let stts_count = be_u32(stts, 0) as usize;
    need(stts, 4, stts_count.checked_mul(8).ok_or(Mp4Error::TooLarge)?, "stts entries")?;
    let mut dts: Vec<i64> = Vec::new();
    let mut durations: Vec<u32> = Vec::new();
    let mut t: i64 = 0;
    for i in 0..stts_count {
        let count = be_u32(stts, 4 + i * 8) as usize;
        let delta = be_u32(stts, 8 + i * 8) as i64;
        if dts.len() + count > MAX_SAMPLES {
            return Err(Mp4Error::TooLarge);
        }
        for _ in 0..count {
            dts.push(t);
            durations.push(delta as u32);
            t += delta;
        }
    }
    let sample_count = dts.len();

    let mut ctts_offsets: Vec<i64> = Vec::new();
    if let Some(ctts) = child(stbl_kids, b"ctts") {
        let (_, ctts) = full_box(ctts, "ctts")?;
        need(ctts, 0, 4, "ctts count")?;
        let n = be_u32(ctts, 0) as usize;
        need(ctts, 4, n.checked_mul(8).ok_or(Mp4Error::TooLarge)?, "ctts entries")?;
        for i in 0..n {
            let count = be_u32(ctts, 4 + i * 8) as usize;
            let offset = be_i32(ctts, 8 + i * 8) as i64;
            if ctts_offsets.len() + count > MAX_SAMPLES {
                return Err(Mp4Error::TooLarge);
            }
            for _ in 0..count {
                ctts_offsets.push(offset);
            }
        }
    }

    // ---- sizes
    let stsz = child(stbl_kids, b"stsz").ok_or(Mp4Error::Missing("stsz"))?;
    let (_, stsz) = full_box(stsz, "stsz")?;
    need(stsz, 0, 8, "stsz header")?;
    let uniform = be_u32(stsz, 0);
    let stsz_count = be_u32(stsz, 4) as usize;
    if stsz_count != sample_count {
        return Err(Mp4Error::Malformed("stsz/stts sample count"));
    }
    let mut sizes: Vec<u32> = Vec::with_capacity(sample_count);
    if uniform != 0 {
        sizes.resize(sample_count, uniform);
    } else {
        need(stsz, 8, sample_count.checked_mul(4).ok_or(Mp4Error::TooLarge)?, "stsz entries")?;
        for i in 0..sample_count {
            sizes.push(be_u32(stsz, 8 + i * 4));
        }
    }

    // ---- chunks -> offsets
    let stsc = child(stbl_kids, b"stsc").ok_or(Mp4Error::Missing("stsc"))?;
    let (_, stsc) = full_box(stsc, "stsc")?;
    need(stsc, 0, 4, "stsc count")?;
    let stsc_count = be_u32(stsc, 0) as usize;
    need(stsc, 4, stsc_count.checked_mul(12).ok_or(Mp4Error::TooLarge)?, "stsc entries")?;
    let mut runs: Vec<(u32, u32)> = Vec::with_capacity(stsc_count);
    for i in 0..stsc_count {
        runs.push((be_u32(stsc, 4 + i * 12), be_u32(stsc, 8 + i * 12)));
    }
    let chunk_offsets: Vec<u64> = if let Some(stco) = child(stbl_kids, b"stco") {
        let (_, stco) = full_box(stco, "stco")?;
        need(stco, 0, 4, "stco count")?;
        let n = be_u32(stco, 0) as usize;
        need(stco, 4, n.checked_mul(4).ok_or(Mp4Error::TooLarge)?, "stco entries")?;
        (0..n).map(|i| be_u32(stco, 4 + i * 4) as u64).collect()
    } else if let Some(co64) = child(stbl_kids, b"co64") {
        let (_, co64) = full_box(co64, "co64")?;
        need(co64, 0, 4, "co64 count")?;
        let n = be_u32(co64, 0) as usize;
        need(co64, 4, n.checked_mul(8).ok_or(Mp4Error::TooLarge)?, "co64 entries")?;
        (0..n).map(|i| be_u64(co64, 4 + i * 8)).collect()
    } else {
        return Err(Mp4Error::Missing("stco"));
    };
    let mut offsets: Vec<u64> = Vec::with_capacity(sample_count);
    'chunks: for (chunk_ix, chunk_offset) in chunk_offsets.iter().enumerate() {
        let chunk_no = chunk_ix as u32 + 1;
        let per_chunk = runs
            .iter()
            .filter(|(first, _)| *first <= chunk_no)
            .last()
            .map(|(_, n)| *n)
            .unwrap_or(0);
        let mut at = *chunk_offset;
        for _ in 0..per_chunk {
            if offsets.len() >= sample_count {
                break 'chunks;
            }
            offsets.push(at);
            at = at
                .checked_add(sizes[offsets.len() - 1] as u64)
                .ok_or(Mp4Error::Malformed("sample offset"))?;
        }
    }
    if offsets.len() != sample_count {
        return Err(Mp4Error::Malformed(
            "stsc/stco chunk map covers fewer samples than stsz",
        ));
    }

    // ---- keyframes
    let mut sync = vec![true; sample_count];
    if let Some(stss) = child(stbl_kids, b"stss") {
        let (_, stss) = full_box(stss, "stss")?;
        need(stss, 0, 4, "stss count")?;
        let n = be_u32(stss, 0) as usize;
        need(stss, 4, n.checked_mul(4).ok_or(Mp4Error::TooLarge)?, "stss entries")?;
        sync = vec![false; sample_count];
        for i in 0..n {
            let number = be_u32(stss, 4 + i * 4) as usize;
            if number >= 1 && number <= sample_count {
                sync[number - 1] = true;
            }
        }
    }

    Ok(SampleTable {
        dts,
        durations,
        cts_offsets: ctts_offsets,
        sizes,
        offsets,
        sync,
    })
}

/// Read an `hvcC` payload. In-band parameter sets may leave any array empty.
pub fn parse_hvcc(mut hvcc: &[u8]) -> Result<VideoCodec, Mp4Error> {
    let header = take(&mut hvcc, 23, "hvcC")?;
    let nal_length_size = (header[21] & 3) + 1;
    let (mut vps, mut sps, mut pps, mut sei) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for _ in 0..header[22] {
        let array = take(&mut hvcc, 3, "hvcC array")?;
        let mut sets = match array[0] & 0x3f {
            32 => Some(&mut vps),
            33 => Some(&mut sps),
            34 => Some(&mut pps),
            39 | 40 => Some(&mut sei),
            _ => None,
        };
        for _ in 0..be_u16(array, 1) {
            let len = be_u16(take(&mut hvcc, 2, "hvcC NAL length")?, 0);
            let nal = take(&mut hvcc, usize::from(len), "hvcC NAL")?;
            if let Some(dest) = &mut sets {
                dest.push(nal.to_vec());
            }
        }
    }
    Ok(VideoCodec::Hevc {
        vps,
        sps,
        pps,
        sei,
        nal_length_size,
    })
}

/// Split one sample's payload (NALs with `nal_length_size`-byte length
/// prefixes) into an Annex-B access unit (4-byte start codes).
pub fn sample_to_annex_b(sample: &[u8], nal_length_size: u8, out: &mut Vec<u8>) -> Result<(), Mp4Error> {
    let n = nal_length_size as usize;
    if !matches!(n, 1 | 2 | 4) {
        return Err(Mp4Error::Malformed("nal length size"));
    }
    let mut remaining = sample;
    while let Some(prefix) = remaining.get(..n) {
        let len = match n {
            1 => prefix[0] as usize,
            2 => be_u16(prefix, 0) as usize,
            _ => be_u32(prefix, 0) as usize,
        };
        let end = n.checked_add(len).ok_or(Mp4Error::Malformed("nal length"))?;
        let nal = remaining.get(n..end).ok_or(Mp4Error::Malformed("nal length"))?;
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(nal);
        remaining = &remaining[end..];
    }
    Ok(())
}

/// Parameter sets as one Annex-B packet (what a stream decoder wants
/// before the first keyframe, and again after a seek).
pub fn parameter_sets_annex_b(codec: &VideoCodec) -> Vec<u8> {
    let mut out = Vec::new();
    let groups: &[&[Vec<u8>]] = match codec {
        VideoCodec::H264 { sps, pps, .. } => &[sps, pps],
        VideoCodec::Hevc { vps, sps, pps, sei, .. } => &[vps, sps, pps, sei],
        VideoCodec::Other(_) => &[],
    };
    for group in groups {
        for nal in *group {
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(nal);
        }
    }
    out
}

/// Read an mp4 from any byte source (a file, a range fetcher): walk the
/// top-level boxes for `moov`, refusing fragmented files. `read(offset,
/// len)` returns up to `len` bytes at `offset` (fewer at end of file).
pub fn locate_moov(
    file_size: u64,
    read: &mut dyn FnMut(u64, usize) -> Result<Vec<u8>, String>,
) -> Result<BoxHeader, Mp4Error> {
    let mut pos: u64 = 0;
    let mut hops = 0;
    while file_size.checked_sub(pos).is_some_and(|left| left >= 8) {
        let head = read(pos, 16).map_err(|_| Mp4Error::Malformed("read box header"))?;
        let header = parse_box_header(&head, pos)?;
        if &header.kind == b"moof" {
            return Err(Mp4Error::Fragmented);
        }
        if &header.kind == b"moov" {
            return Ok(header);
        }
        let size = match header.size {
            Some(s) => s,
            None => return Err(Mp4Error::Missing("moov")),
        };
        pos = pos.checked_add(size).ok_or(Mp4Error::Malformed("box size"))?;
        hops += 1;
        if hops > 64 {
            return Err(Mp4Error::Malformed("too many top-level boxes"));
        }
    }
    Err(Mp4Error::Missing("moov"))
}

fn file_moov(bytes: &[u8]) -> Result<(&[u8], u64), Mp4Error> {
    let header = locate_moov(bytes.len() as u64, &mut |offset, len| {
        let start = offset.min(bytes.len() as u64) as usize;
        let rest = &bytes[start..];
        Ok(rest[..len.min(rest.len())].to_vec())
    })?;
    let range = header.payload_range(bytes.len()).ok_or(Mp4Error::Malformed("moov extent"))?;
    let first = range.end as u64;
    Ok((&bytes[range], first))
}

fn fragment_index(bytes: &[u8], moov: &[u8], first: u64) -> Result<Mp4Index, Mp4Error> {
    let mut fragments = Fragments::new(moov, first)?;
    fragments.extend(bytes.len() as u64, &mut |pos, len| {
        bytes
            .get(pos as usize..)
            .and_then(|tail| tail.get(..len))
            .map(<[u8]>::to_vec)
            .ok_or_else(|| "fragment read outside file".into())
    })?;
    fragments.video_index()
}

/// Parse a whole in-memory mp4 (tests, small files): find `moov`, index it.
pub fn parse_file(bytes: &[u8]) -> Result<Mp4Index, Mp4Error> {
    let (moov, first) = file_moov(bytes)?;
    match parse_moov(moov) {
        Err(Mp4Error::Fragmented) => fragment_index(bytes, moov, first),
        result => result,
    }
}

/// The video duration `parse_file` reports, in 100 ns units.
pub fn duration_100ns(bytes: &[u8]) -> Result<i64, Mp4Error> {
    let (moov, first) = file_moov(bytes)?;
    let tracks = match video_tracks(moov) {
        Err(Mp4Error::Fragmented) => return Ok(fragment_index(bytes, moov, first)?.duration_100ns),
        result => result?,
    };
    let mut timed = tracks.map(|track| {
        let track = track?;
        let boxes = track.sample_boxes()?;
        let table = sample_table(&boxes)?;
        let (_, duration) = table.presentation_timing(track.timescale, track.duration);
        let stsd = child(&boxes, b"stsd");
        let can_index =
            move || track_dimensions(track.tkhd).and_then(|dims| video_codec(stsd, dims)).is_ok();
        Ok((duration, can_index))
    });

    let (first, first_can_index) = first_valid(&mut timed)?;
    let mut rest = timed.filter_map(Result::ok).peekable();
    if rest.peek().is_none() || first_can_index() {
        return Ok(first);
    }
    Ok(rest
        .find_map(|(duration, can_index)| can_index().then_some(duration))
        .unwrap_or(first))
}
