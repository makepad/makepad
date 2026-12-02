//! MP4 sample index for range-streaming playback.
//!
//! A remote MP4 can be played without fetching it whole: the `moov` box
//! (a few hundred KB to a few MB, usually at the front) lists every video
//! sample's byte range, decode/presentation time and whether it is a
//! keyframe. With that index a player asks the server for exactly the
//! bytes it is about to decode — and can start at minute forty with one
//! request. The index also reads the video parameter sets and AAC config.
//!
//! The video index covers one track in a flat or fragmented file (H.264 or
//! HEVC, with other codecs reported by name). Edit lists are ignored beyond
//! normalising timestamps to start at zero. Everything is bounds-checked;
//! a hostile file yields an error, never a panic.

mod fragment;
pub use fragment::{FragmentSample, FragmentTrack, Fragments, PcmFormat, PcmRun, Run, SampleAt, MAX_MOOF_BYTES};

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
    TooLarge,
}

impl fmt::Display for Mp4Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Mp4Error::NotMp4 => write!(f, "not an mp4 file"),
            Mp4Error::Missing(what) => write!(f, "mp4 index: missing {what}"),
            Mp4Error::Malformed(what) => write!(f, "mp4 index: malformed {what}"),
            Mp4Error::Fragmented => write!(f, "a fragmented file's samples are in its fragments: use `Fragments`"),
            Mp4Error::NoVideoTrack => write!(f, "mp4 has no video track"),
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
    fn payload_range(&self, container_len: usize) -> Option<std::ops::Range<usize>> {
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

#[derive(Clone, Debug, PartialEq)]
pub struct Mp4Index {
    pub timescale: u32,
    pub duration_100ns: i64,
    pub width: u32,
    pub height: u32,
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

fn be_u16(b: &[u8], at: usize) -> u16 {
    u16::from_be_bytes([b[at], b[at + 1]])
}

fn be_u32(b: &[u8], at: usize) -> u32 {
    u32::from_be_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

fn be_i32(b: &[u8], at: usize) -> i32 {
    i32::from_be_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

fn be_u64(b: &[u8], at: usize) -> u64 {
    u64::from_be_bytes([
        b[at], b[at + 1], b[at + 2], b[at + 3], b[at + 4], b[at + 5], b[at + 6], b[at + 7],
    ])
}

fn need(b: &[u8], at: usize, len: usize, what: &'static str) -> Result<(), Mp4Error> {
    if at.checked_add(len).map(|end| end <= b.len()).unwrap_or(false) {
        Ok(())
    } else {
        Err(Mp4Error::Malformed(what))
    }
}

/// Iterate the child boxes inside `data` (the payload of a container box).
fn children(data: &[u8]) -> Result<Vec<([u8; 4], &[u8])>, Mp4Error> {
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

fn child<'a>(kids: &[([u8; 4], &'a [u8])], kind: &[u8; 4]) -> Option<&'a [u8]> {
    kids.iter().find(|(k, _)| k == kind).map(|(_, d)| *d)
}

/// Full-box version byte + 3 flag bytes, then the payload.
fn full_box<'a>(data: &'a [u8], what: &'static str) -> Result<(u8, &'a [u8]), Mp4Error> {
    need(data, 0, 4, what)?;
    Ok((data[0], &data[4..]))
}

fn to_hns(value: i64, timescale: u32) -> i64 {
    if timescale == 0 {
        return 0;
    }
    ((value as i128 * HNS_PER_SECOND as i128) / timescale as i128) as i64
}

fn first_sample_entry(stsd: &[u8]) -> Result<([u8; 4], &[u8]), Mp4Error> {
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
fn first_valid<T>(tracks: impl Iterator<Item = Result<T, Mp4Error>>) -> Result<T, Mp4Error> {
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
    Ok(kids.into_iter().filter(|(kind, _)| kind == b"trak")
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
        timescale, duration, tkhd: child(&kids, b"tkhd"), minf: child(&mdia_kids, b"minf"),
    }))
}

fn track_dimensions(tkhd: Option<&[u8]>) -> Result<(u32, u32), Mp4Error> {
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
        let samples = (0..table.sizes.len()).map(|i| Sample {
            offset: table.offsets[i],
            size: table.sizes[i],
            dts_100ns: to_hns(table.dts[i], self.timescale),
            pts_100ns: to_hns(table.cts(i) - min_cts, self.timescale),
            sync: table.sync[i],
        }).collect();
        Ok(Mp4Index { timescale: self.timescale, duration_100ns, width, height, codec, samples })
    }
}

fn video_codec(stsd: Option<&[u8]>, (mut width, mut height): (u32, u32)) -> Result<(VideoCodec, u32, u32), Mp4Error> {
    let stsd = stsd.ok_or(Mp4Error::Missing("stsd"))?;
    let (fourcc, entry) = first_sample_entry(stsd)?;
    let codec = if matches!(&fourcc, b"avc1" | b"avc3" | b"hvc1" | b"hev1") {
        // VisualSampleEntry: 78 bytes before the child boxes.
        need(entry, 0, 78, "visual sample entry")?;
        if width == 0 || height == 0 {
            width = be_u16(entry, 24) as u32;
            height = be_u16(entry, 26) as u32;
        }
        let ext = children(&entry[78..])?;
        if matches!(&fourcc, b"hvc1" | b"hev1") {
            parse_hvcc(child(&ext, b"hvcC").ok_or(Mp4Error::Missing("hvcC"))?)?
        } else {
            parse_avcc(child(&ext, b"avcC").ok_or(Mp4Error::Missing("avcC"))?)?
        }
    } else {
        VideoCodec::Other(String::from_utf8_lossy(&fourcc).into_owned())
    };

    Ok((codec, width, height))
}

/// One track's sample table in its own timescale ticks: what `stts`,
/// `ctts`, `stsz`, `stsc`/`stco` and `stss` say, per sample, decode order.
struct SampleTable {
    dts: Vec<i64>,
    durations: Vec<u32>,
    /// Composition offsets (empty: all zero). `ctts` v0 values are
    /// reinterpreted as signed 32-bit, as every writer means them.
    cts_offsets: Vec<i64>,
    sizes: Vec<u32>,
    offsets: Vec<u64>,
    sync: Vec<bool>,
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

fn sample_table(stbl_kids: &[([u8; 4], &[u8])]) -> Result<SampleTable, Mp4Error> {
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

    // ---- chunks → offsets
    let stsc = child(stbl_kids, b"stsc").ok_or(Mp4Error::Missing("stsc"))?;
    let (_, stsc) = full_box(stsc, "stsc")?;
    need(stsc, 0, 4, "stsc count")?;
    let stsc_count = be_u32(stsc, 0) as usize;
    need(stsc, 4, stsc_count.checked_mul(12).ok_or(Mp4Error::TooLarge)?, "stsc entries")?;
    let mut runs: Vec<(u32, u32)> = Vec::with_capacity(stsc_count); // (first_chunk 1-based, samples_per_chunk)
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
        // The run whose first_chunk is the last one <= this chunk.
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
            at = at.checked_add(sizes[offsets.len() - 1] as u64).ok_or(Mp4Error::Malformed("sample offset"))?;
        }
    }
    if offsets.len() != sample_count {
        return Err(Mp4Error::Malformed("stsc/stco chunk map covers fewer samples than stsz"));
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

    Ok(SampleTable { dts, durations, cts_offsets: ctts_offsets, sizes, offsets, sync })
}

fn parse_avcc(avcc: &[u8]) -> Result<VideoCodec, Mp4Error> {
    need(avcc, 0, 6, "avcC")?;
    let nal_length_size = (avcc[4] & 0x03) + 1;
    let sps_count = (avcc[5] & 0x1f) as usize;
    let mut pos = 6;
    let mut sps = Vec::new();
    for _ in 0..sps_count {
        need(avcc, pos, 2, "avcC sps length")?;
        let len = be_u16(avcc, pos) as usize;
        pos += 2;
        need(avcc, pos, len, "avcC sps")?;
        sps.push(avcc[pos..pos + len].to_vec());
        pos += len;
    }
    need(avcc, pos, 1, "avcC pps count")?;
    let pps_count = avcc[pos] as usize;
    pos += 1;
    let mut pps = Vec::new();
    for _ in 0..pps_count {
        need(avcc, pos, 2, "avcC pps length")?;
        let len = be_u16(avcc, pos) as usize;
        pos += 2;
        need(avcc, pos, len, "avcC pps")?;
        pps.push(avcc[pos..pos + len].to_vec());
        pos += len;
    }
    if sps.is_empty() || pps.is_empty() {
        return Err(Mp4Error::Malformed("avcC without sps/pps"));
    }
    Ok(VideoCodec::H264 { sps, pps, nal_length_size })
}

/// Consume a field within its enclosing record.
fn take<'a>(data: &mut &'a [u8], len: usize, what: &'static str) -> Result<&'a [u8], Mp4Error> {
    let field = data.get(..len).ok_or(Mp4Error::Malformed(what))?;
    *data = &data[len..];
    Ok(field)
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
    Ok(VideoCodec::Hevc { vps, sps, pps, sei, nal_length_size })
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

// ---------------------------------------------------------------- tracks

/// One sample of any track, in the track's own timescale.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TrackSample {
    pub offset: u64,
    pub size: u32,
    /// Decode duration.
    pub duration: u32,
    /// Composition offset (signed).
    pub cts: i32,
    pub sync: bool,
}

/// One track of a file, whatever its kind: the sample table in its own
/// timescale, with the boxes a writer needs to carry the track over
/// unchanged (what a lossless join does).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Track {
    /// `vide`, `soun`, ...
    pub handler: [u8; 4],
    pub timescale: u32,
    /// The whole `stsd` box, header included, as found.
    pub stsd: Vec<u8>,
    /// `tkhd` width and height, 16.16 fixed point.
    pub width: u32,
    pub height: u32,
    /// Edit list: (segment duration in movie units, media time).
    pub edits: Vec<(u64, i64)>,
    pub movie_timescale: u32,
    pub samples: Vec<TrackSample>,
    /// The sample-group boxes (`sgpd`, `sbgp`: an AAC track's pre-roll),
    /// whole, as found; they index this track's own samples.
    pub groups: Vec<u8>,
}

/// A whole box, 32-bit header, around `payload`.
fn whole_box(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + 8);
    out.extend_from_slice(&(payload.len() as u32 + 8).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(payload);
    out
}

/// Every track of the unfragmented file whose `moov` payload this is.
pub fn tracks(moov: &[u8]) -> Result<Vec<Track>, Mp4Error> {
    if moov.len() as u64 > MAX_MOOV_BYTES {
        return Err(Mp4Error::TooLarge);
    }
    let kids = children(moov)?;
    if kids.iter().any(|(k, _)| k == b"mvex") {
        return Err(Mp4Error::Fragmented);
    }
    let mvhd = child(&kids, b"mvhd").ok_or(Mp4Error::Missing("mvhd"))?;
    let (version, mvhd) = full_box(mvhd, "mvhd")?;
    let movie_timescale = if version == 1 {
        need(mvhd, 0, 20, "mvhd v1")?;
        be_u32(mvhd, 16)
    } else {
        need(mvhd, 0, 12, "mvhd v0")?;
        be_u32(mvhd, 8)
    };
    let mut out = Vec::new();
    for (kind, trak) in &kids {
        if kind != b"trak" {
            continue;
        }
        let trak_kids = children(trak)?;
        let tkhd = child(&trak_kids, b"tkhd").ok_or(Mp4Error::Missing("tkhd"))?;
        let (version, tkhd) = full_box(tkhd, "tkhd")?;
        let at = if version == 1 { 32 } else { 20 } + 8 + 2 + 2 + 2 + 2 + 36;
        need(tkhd, at, 8, "tkhd size")?;
        let (width, height) = (be_u32(tkhd, at), be_u32(tkhd, at + 4));
        let mut edits = Vec::new();
        if let Some(edts) = child(&trak_kids, b"edts") {
            if let Some(elst) = child(&children(edts)?, b"elst") {
                let (version, elst) = full_box(elst, "elst")?;
                need(elst, 0, 4, "elst count")?;
                let count = be_u32(elst, 0) as usize;
                if count > MAX_EDITS {
                    return Err(Mp4Error::Malformed("elst count"));
                }
                let entry_len = if version == 1 { 20 } else { 12 };
                need(elst, 4, count * entry_len, "elst entry")?;
                for i in 0..count {
                    let at = 4 + i * entry_len;
                    edits.push(if version == 1 {
                        (be_u64(elst, at), be_u64(elst, at + 8) as i64)
                    } else {
                        (be_u32(elst, at) as u64, be_i32(elst, at + 4) as i64)
                    });
                }
            }
        }
        let mdia = child(&trak_kids, b"mdia").ok_or(Mp4Error::Missing("mdia"))?;
        let mdia_kids = children(mdia)?;
        let mdhd = child(&mdia_kids, b"mdhd").ok_or(Mp4Error::Missing("mdhd"))?;
        let (version, mdhd) = full_box(mdhd, "mdhd")?;
        let timescale = if version == 1 {
            need(mdhd, 0, 28, "mdhd v1")?;
            be_u32(mdhd, 16)
        } else {
            need(mdhd, 0, 16, "mdhd v0")?;
            be_u32(mdhd, 8)
        };
        let hdlr = child(&mdia_kids, b"hdlr").ok_or(Mp4Error::Missing("hdlr"))?;
        let (_, hdlr) = full_box(hdlr, "hdlr")?;
        need(hdlr, 4, 4, "hdlr handler")?;
        let handler = [hdlr[4], hdlr[5], hdlr[6], hdlr[7]];
        let minf = child(&mdia_kids, b"minf").ok_or(Mp4Error::Missing("minf"))?;
        let minf_kids = children(minf)?;
        let stbl = child(&minf_kids, b"stbl").ok_or(Mp4Error::Missing("stbl"))?;
        let stbl_kids = children(stbl)?;
        let stsd = whole_box(b"stsd", child(&stbl_kids, b"stsd").ok_or(Mp4Error::Missing("stsd"))?);
        let table = sample_table(&stbl_kids)?;
        let samples = (0..table.sizes.len())
            .map(|i| TrackSample {
                offset: table.offsets[i],
                size: table.sizes[i],
                duration: table.durations[i],
                cts: table.cts_offsets.get(i).copied().unwrap_or(0) as i32,
                sync: table.sync[i],
            })
            .collect();
        let mut groups = Vec::new();
        for (kind, payload) in &stbl_kids {
            if kind == b"sgpd" || kind == b"sbgp" {
                groups.extend(whole_box(kind, payload));
            }
        }
        out.push(Track { handler, timescale, stsd, width, height, edits, movie_timescale, samples, groups });
    }
    Ok(out)
}

/// AAC setup and samples from the container. Implicit SBR can change the output
/// rate, so playback uses the decoder's output format after its first frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AacTrack {
    /// AudioSpecificConfig as stored in DecoderSpecificInfo.
    pub config: Vec<u8>,
    /// The initially signalled audio object type, including explicit SBR or PS.
    pub object_type: u8,
    pub sample_rate: u32,
    pub channels: u8,
    pub timescale: u32,
    pub samples: Vec<TrackSample>,
}

/// The first descriptor tagged `wanted` among `siblings`. Descriptor sizes use one to four
/// big-endian groups of seven bits. What follows it is not read.
fn descriptor(mut siblings: &[u8], wanted: u8) -> Result<&[u8], Mp4Error> {
    while !siblings.is_empty() {
        let tag = take(&mut siblings, 1, "esds tag")?[0];
        let mut size = 0usize;
        for i in 0..4 {
            let byte = take(&mut siblings, 1, "esds descriptor size")?[0];
            size = (size << 7) | usize::from(byte & 0x7f);
            if byte & 0x80 == 0 {
                break;
            }
            if i == 3 {
                return Err(Mp4Error::Malformed("esds descriptor size"));
            }
        }
        let body = take(&mut siblings, size, "esds descriptor")?;
        if tag == wanted {
            return Ok(body);
        }
    }
    Err(Mp4Error::Malformed("missing esds descriptor"))
}

fn aac_config(esds: &[u8]) -> Result<Option<&[u8]>, Mp4Error> {
    let (_, esds) = full_box(esds, "esds")?;
    let mut es = descriptor(esds, 3)?; // ES_Descriptor
    let flags = take(&mut es, 3, "esds ES header")?[2];
    if flags & 0x80 != 0 {
        take(&mut es, 2, "esds dependsOn_ES_ID")?;
    }
    if flags & 0x40 != 0 {
        let len = take(&mut es, 1, "esds URL length")?[0];
        take(&mut es, usize::from(len), "esds URL")?;
    }
    if flags & 0x20 != 0 {
        take(&mut es, 2, "esds OCR_ES_Id")?;
    }
    let mut decoder = descriptor(es, 4)?; // DecoderConfigDescriptor
    let header = take(&mut decoder, 13, "esds decoder config")?;
    if !matches!(header[0], 0x40 | 0x66..=0x68) {
        return Ok(None);
    }
    Ok(Some(descriptor(decoder, 5)?)) // DecoderSpecificInfo
}

struct AudioConfigBits<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl AudioConfigBits<'_> {
    fn read(&mut self, count: u8) -> Result<u32, Mp4Error> {
        let mut value = 0;
        for _ in 0..count {
            let byte = self.bytes.get(self.pos / 8).ok_or(Mp4Error::Malformed("AudioSpecificConfig"))?;
            value = (value << 1) | u32::from((byte >> (7 - self.pos % 8)) & 1);
            self.pos += 1;
        }
        Ok(value)
    }

    fn object_type(&mut self) -> Result<u8, Mp4Error> {
        match self.read(5)? {
            31 => Ok(32 + self.read(6)? as u8),
            n => Ok(n as u8),
        }
    }

    fn frequency(&mut self) -> Result<u32, Mp4Error> {
        const RATES: [u32; 13] = [96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350];
        match self.read(4)? {
            15 => self.read(24),
            i => RATES.get(i as usize).copied().ok_or(Mp4Error::Malformed("AAC frequency index")),
        }
    }
}

/// AAC from the first `soun` track only. An unsupported first audio track
/// gives `None` even if a later track contains AAC.
pub fn aac_track(moov: &[u8]) -> Result<Option<AacTrack>, Mp4Error> {
    let Some(track) = tracks(moov)?.into_iter().find(|t| &t.handler == b"soun") else { return Ok(None) };
    let Some(mut aac) = aac_setup(&track.stsd, track.timescale)? else { return Ok(None) };
    aac.samples = track.samples;
    Ok(Some(aac))
}

fn aac_setup(stsd: &[u8], timescale: u32) -> Result<Option<AacTrack>, Mp4Error> {
    // Both indexes wrap the stsd payload in a new eight-byte box header.
    let (kind, entry) = first_sample_entry(stsd.get(8..).ok_or(Mp4Error::Malformed("stsd"))?)?;
    if &kind != b"mp4a" {
        return Ok(None);
    }
    need(entry, 0, 28, "mp4a")?;
    // QuickTime versions 1 and 2 extend the fixed audio sample entry.
    let (fixed, entry_channels) = match be_u16(entry, 8) {
        0 => (28, u32::from(be_u16(entry, 16))),
        1 => (44, u32::from(be_u16(entry, 16))),
        2 => {
            need(entry, 0, 64, "mp4a v2")?;
            (64, be_u32(entry, 40))
        }
        _ => return Ok(None),
    };
    let ext = children(entry.get(fixed..).ok_or(Mp4Error::Malformed("mp4a"))?)?;
    let Some(esds) = child(&ext, b"esds") else { return Ok(None) };
    let Some(config) = aac_config(esds)? else { return Ok(None) };
    let mut bits = AudioConfigBits { bytes: config, pos: 0 };
    let object_type = bits.object_type()?;
    let mut sample_rate = bits.frequency()?;
    // The declared layout: 1 to 6 as written, 7 and 12 and 14 are eight channels, 11 is seven.
    // Configuration 0 (a PCE) and the values this index cannot read take the sample entry's
    // count; the decoder's output format settles the real one.
    let channels = match bits.read(4)? {
        n @ 1..=6 => n as u8,
        7 | 12 | 14 => 8,
        11 => 7,
        _ => u8::try_from(entry_channels).map_err(|_| Mp4Error::Malformed("mp4a channel count"))?,
    };
    if matches!(object_type, 5 | 29) {
        sample_rate = bits.frequency()?;
        let core_type = bits.object_type()?;
        if core_type == 22 {
            bits.read(4)?; // extensionChannelConfiguration
        }
    }
    Ok(Some(AacTrack {
        config: config.to_vec(), object_type, sample_rate, channels,
        timescale, samples: Vec::new(),
    }))
}

// ------------------------------------------------------------ audio edit

/// What the container says about where its sound starts and how long it
/// is: the first real entry of the sound track's edit list. An encoder
/// that pads the front of the stream writes the padding's length here as
/// `media_time`, and the length of the music as `segment_duration`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioEdit {
    /// Where the presentation starts inside the track, in the TRACK's
    /// timescale (`media_timescale`).
    pub media_time: i64,
    /// How long the presentation is, in the MOVIE's timescale
    /// (`movie_timescale`), not the track's.
    pub segment_duration: i64,
    /// The sound track's timescale, from its `mdhd`; usually the sample rate.
    pub media_timescale: u32,
    /// The movie's timescale, from `mvhd`.
    pub movie_timescale: u32,
}

impl AudioEdit {
    /// The edit in sample frames at `sample_rate`: (frames to skip at the
    /// front, frames the presentation holds). Each converts with its own
    /// timescale. A zero segment duration runs to the end of the media,
    /// represented by `u64::MAX`.
    pub fn in_samples(&self, sample_rate: u32) -> (u64, u64) {
        let scale = |value: i64, timescale: u32| -> u64 {
            if value <= 0 || timescale == 0 {
                return 0;
            }
            ((value as i128 * sample_rate as i128) / timescale as i128) as u64
        };
        (
            scale(self.media_time, self.media_timescale),
            if self.segment_duration == 0 { u64::MAX } else { scale(self.segment_duration, self.movie_timescale) },
        )
    }
}

/// Ceiling on edit-list entries: a real list holds one or two.
const MAX_EDITS: usize = 4096;

/// The first real edit of the first sound track in a `moov` payload.
/// `Ok(None)` for a file with no sound track, or a sound track with no
/// edit list. A truncated list is an error, never a panic.
pub fn audio_edit(moov: &[u8]) -> Result<Option<AudioEdit>, Mp4Error> {
    if moov.len() as u64 > MAX_MOOV_BYTES {
        return Err(Mp4Error::TooLarge);
    }
    let kids = children(moov)?;
    let mvhd = child(&kids, b"mvhd").ok_or(Mp4Error::Missing("mvhd"))?;
    let (version, mvhd) = full_box(mvhd, "mvhd")?;
    let movie_timescale = if version == 1 {
        need(mvhd, 0, 20, "mvhd v1")?;
        be_u32(mvhd, 16)
    } else {
        need(mvhd, 0, 12, "mvhd v0")?;
        be_u32(mvhd, 8)
    };
    if movie_timescale == 0 {
        return Err(Mp4Error::Malformed("mvhd timescale"));
    }
    for (kind, trak) in &kids {
        if kind != b"trak" {
            continue;
        }
        let trak_kids = children(trak)?;
        let mdia = child(&trak_kids, b"mdia").ok_or(Mp4Error::Missing("mdia"))?;
        let mdia_kids = children(mdia)?;
        let hdlr = child(&mdia_kids, b"hdlr").ok_or(Mp4Error::Missing("hdlr"))?;
        let (_, hdlr) = full_box(hdlr, "hdlr")?;
        need(hdlr, 4, 4, "hdlr handler")?;
        if &hdlr[4..8] != b"soun" {
            continue;
        }
        let mdhd = child(&mdia_kids, b"mdhd").ok_or(Mp4Error::Missing("mdhd"))?;
        let (version, mdhd) = full_box(mdhd, "mdhd")?;
        let media_timescale = if version == 1 {
            need(mdhd, 0, 28, "mdhd v1")?;
            be_u32(mdhd, 16)
        } else {
            need(mdhd, 0, 16, "mdhd v0")?;
            be_u32(mdhd, 8)
        };
        if media_timescale == 0 {
            return Err(Mp4Error::Malformed("mdhd timescale"));
        }
        let Some(edts) = child(&trak_kids, b"edts") else { return Ok(None) };
        let Some(elst) = child(&children(edts)?, b"elst") else { return Ok(None) };
        let (version, elst) = full_box(elst, "elst")?;
        need(elst, 0, 4, "elst count")?;
        let count = be_u32(elst, 0) as usize;
        if count > MAX_EDITS {
            return Err(Mp4Error::Malformed("elst count"));
        }
        let entry_len = if version == 1 { 20 } else { 12 };
        // The whole table has to be there, not just the entry that is
        // used: a list cut short is a broken index, not a shorter one.
        need(elst, 4, count * entry_len, "elst entry")?;
        let mut at = 4;
        for _ in 0..count {
            let (segment_duration, media_time) = if version == 1 {
                (be_u64(elst, at) as i64, be_u64(elst, at + 8) as i64)
            } else {
                (be_u32(elst, at) as i64, be_i32(elst, at + 4) as i64)
            };
            at += entry_len;
            // An empty edit is a gap before the sound starts, not the
            // sound's own edit: the first real entry is the one.
            if media_time < 0 {
                continue;
            }
            return Ok(Some(AudioEdit {
                media_time,
                segment_duration,
                media_timescale,
                movie_timescale,
            }));
        }
        return Ok(None);
    }
    Ok(None)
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
    // `pos` is the file's own sum of box sizes: compare what is left, never `pos + 8`.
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
        bytes.get(pos as usize..).and_then(|tail| tail.get(..len))
            .map(<[u8]>::to_vec).ok_or_else(|| "fragment read outside file".into())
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

/// The video duration `parse_file` reports, in 100 ns units. For unfragmented files,
/// this can be read without the codec configuration, including when that configuration
/// is damaged. It is the duration of the track `parse_file` indexes (the first
/// video track that parses whole) and, when no track does, of the first video track whose
/// timing parses. A lone timed track's codec is never read.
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
        let can_index = move || track_dimensions(track.tkhd).and_then(|dims| video_codec(stsd, dims)).is_ok();
        Ok((duration, can_index))
    });

    let (first, first_can_index) = first_valid(&mut timed)?;
    let mut rest = timed.filter_map(Result::ok).peekable();
    if rest.peek().is_none() || first_can_index() {
        return Ok(first);
    }
    Ok(rest.find_map(|(duration, can_index)| can_index().then_some(duration)).unwrap_or(first))
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---- a tiny box builder for synthetic files
    pub(super) fn bx(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&((payload.len() + 8) as u32).to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(payload);
        out
    }
    pub(super) fn full(kind: &[u8; 4], version: u8, payload: &[u8]) -> Vec<u8> {
        let mut p = vec![version, 0, 0, 0];
        p.extend_from_slice(payload);
        bx(kind, &p)
    }
    pub(super) fn u32s(v: &[u32]) -> Vec<u8> {
        v.iter().flat_map(|x| x.to_be_bytes()).collect()
    }

    /// Two chunks: chunk 1 holds samples 0,1 at 1000; chunk 2 holds sample
    /// 2 at 5000. 30 fps at timescale 90000; sample 1 is a B-frame shown
    /// after sample 2 (ctts).
    fn indexed_trak(handler: &[u8; 4], codec_box: Vec<u8>) -> Vec<u8> {
        let hdlr = full(b"hdlr", 0, &[&[0u8; 4][..], handler, &[0u8; 12], b"\0"].concat());
        let mut mdhd = u32s(&[0, 0, 90000, 9000]); // creation, modification, timescale, duration
        mdhd.extend_from_slice(&[0, 0, 0, 0]);
        let mdhd = full(b"mdhd", 0, &mdhd);
        let mut tkhd = vec![0u8; 20 + 8 + 2 + 2 + 2 + 2 + 36];
        tkhd.extend_from_slice(&(640u32 << 16).to_be_bytes());
        tkhd.extend_from_slice(&(360u32 << 16).to_be_bytes());
        let tkhd = full(b"tkhd", 0, &tkhd);
        let stsd = full(b"stsd", 0, &[u32s(&[1]), codec_box].concat());
        let stts = full(b"stts", 0, &u32s(&[1, 3, 3000]));
        let ctts = full(b"ctts", 0, &u32s(&[3, 1, 3000, 1, 9000, 1, 3000]));
        let stss = full(b"stss", 0, &u32s(&[1, 1]));
        let stsc = full(b"stsc", 0, &u32s(&[2, 1, 2, 1, 2, 1, 1]));
        let stsz = full(b"stsz", 0, &u32s(&[0, 3, 100, 50, 70]));
        let stco = full(b"stco", 0, &u32s(&[2, 1000, 5000]));
        let stbl = bx(b"stbl", &[stsd, stts, ctts, stss, stsc, stsz, stco].concat());
        let minf = bx(b"minf", &stbl);
        let mdia = bx(b"mdia", &[mdhd, hdlr, minf].concat());
        bx(b"trak", &[tkhd, mdia].concat())
    }

    fn synthetic(codec_box: Vec<u8>) -> Vec<u8> {
        let trak = indexed_trak(b"vide", codec_box);
        let audio_trak = {
            let hdlr = full(b"hdlr", 0, &[&[0u8; 4][..], b"soun", &[0u8; 12], b"\0"].concat());
            bx(b"trak", &bx(b"mdia", &hdlr))
        };
        let moov = bx(b"moov", &[audio_trak, trak].concat());
        let ftyp = bx(b"ftyp", b"isom\0\0\0\0isom");
        let mdat = bx(b"mdat", &[0u8; 8000]);
        [ftyp, moov, mdat].concat()
    }

    /// A sound track: `mdhd` at `timescale`, and the edit list given, as
    /// (segment_duration, media_time) pairs, at `elst_version`.
    fn sound_trak(timescale: u32, edits: Option<&[(i64, i64)]>, elst_version: u8) -> Vec<u8> {
        let hdlr = full(b"hdlr", 0, &[&[0u8; 4][..], b"soun", &[0u8; 12], b"\0"].concat());
        let mut mdhd = u32s(&[0, 0, timescale, timescale * 10]);
        mdhd.extend_from_slice(&[0, 0, 0, 0]);
        let mdhd = full(b"mdhd", 0, &mdhd);
        let mdia = bx(b"mdia", &[mdhd, hdlr].concat());
        let mut trak = Vec::new();
        if let Some(edits) = edits {
            let mut body = u32s(&[edits.len() as u32]);
            for (segment_duration, media_time) in edits {
                if elst_version == 1 {
                    body.extend_from_slice(&(*segment_duration as u64).to_be_bytes());
                    body.extend_from_slice(&media_time.to_be_bytes());
                } else {
                    body.extend_from_slice(&(*segment_duration as u32).to_be_bytes());
                    body.extend_from_slice(&(*media_time as i32).to_be_bytes());
                }
                body.extend_from_slice(&1u16.to_be_bytes());
                body.extend_from_slice(&0u16.to_be_bytes());
            }
            trak.extend(bx(b"edts", &full(b"elst", elst_version, &body)));
        }
        trak.extend(mdia);
        bx(b"trak", &trak)
    }

    /// A moov with an `mvhd` at `movie_timescale` and the tracks given.
    fn moov_with(movie_timescale: u32, traks: &[Vec<u8>]) -> Vec<u8> {
        let mut mvhd = u32s(&[0, 0, movie_timescale, movie_timescale * 10]);
        mvhd.extend_from_slice(&[0u8; 80]);
        let mvhd = full(b"mvhd", 0, &mvhd);
        [vec![mvhd], traks.to_vec()].concat().concat()
    }

    #[test]
    fn the_sound_tracks_edit_is_read_with_each_timescale_its_own() {
        let d = 44_100 * 3;
        let moov = moov_with(1000, &[sound_trak(44_100, Some(&[(3000, 2112)]), 0)]);
        let edit = audio_edit(&moov).unwrap().expect("an edit");
        assert_eq!(edit.media_time, 2112);
        assert_eq!(edit.segment_duration, 3000, "in the movie's timescale");
        assert_eq!(edit.media_timescale, 44_100);
        assert_eq!(edit.movie_timescale, 1000);
        assert_eq!(edit.in_samples(44_100), (2112, d as u64), "each converts with its own");
        assert_eq!(edit.in_samples(48_000), (2298, 48_000 * 3));
        let open = moov_with(1000, &[sound_trak(44_100, Some(&[(0, 2112)]), 0)]);
        assert_eq!(audio_edit(&open).unwrap().unwrap().in_samples(44_100), (2112, u64::MAX));
    }

    #[test]
    fn a_sound_track_without_an_edit_list_and_a_file_without_sound_say_so() {
        let moov = moov_with(1000, &[sound_trak(44_100, None, 0)]);
        assert_eq!(audio_edit(&moov).unwrap(), None);
        let file = synthetic(avc1());
        let index = parse_file(&file).expect("the picture still indexes");
        assert_eq!(index.samples.len(), 3);
        // The synthetic moov has no mvhd: an index for the picture never
        // needed one, and a sound edit cannot be read without one.
        let moov_only_video = {
            let hdlr = full(b"hdlr", 0, &[&[0u8; 4][..], b"vide", &[0u8; 12], b"\0"].concat());
            moov_with(600, &[bx(b"trak", &bx(b"mdia", &hdlr))])
        };
        assert_eq!(audio_edit(&moov_only_video).unwrap(), None, "no sound track, no edit");
    }

    #[test]
    fn an_empty_edit_before_the_sound_is_skipped() {
        let moov = moov_with(1000, &[sound_trak(44_100, Some(&[(500, -1), (3000, 2112)]), 0)]);
        let edit = audio_edit(&moov).unwrap().expect("an edit");
        assert_eq!((edit.media_time, edit.segment_duration), (2112, 3000));
        let only_gaps = moov_with(1000, &[sound_trak(44_100, Some(&[(500, -1)]), 0)]);
        assert_eq!(audio_edit(&only_gaps).unwrap(), None);
    }

    #[test]
    fn a_long_form_edit_list_reads_the_same() {
        let moov = moov_with(90_000, &[sound_trak(48_000, Some(&[(270_000, 1024)]), 1)]);
        let edit = audio_edit(&moov).unwrap().expect("an edit");
        assert_eq!(edit.in_samples(48_000), (1024, 48_000 * 3));
    }

    #[test]
    fn a_truncated_edit_list_is_an_error_and_never_a_panic() {
        let mut moov = moov_with(1000, &[sound_trak(44_100, Some(&[(3000, 2112)]), 0)]);
        // Claim two entries while holding one.
        let count_at = moov.windows(4).rposition(|w| w == b"elst").unwrap() + 4 + 4;
        moov[count_at..count_at + 4].copy_from_slice(&2u32.to_be_bytes());
        assert_eq!(audio_edit(&moov), Err(Mp4Error::Malformed("elst entry")));
        let no_mvhd = sound_trak(44_100, Some(&[(3000, 2112)]), 0);
        assert_eq!(audio_edit(&no_mvhd), Err(Mp4Error::Missing("mvhd")));
    }

    pub(super) fn avc1() -> Vec<u8> {
        let mut entry = vec![0u8; 78];
        entry[24..26].copy_from_slice(&640u16.to_be_bytes());
        entry[26..28].copy_from_slice(&360u16.to_be_bytes());
        let sps = [0x67, 0x64, 0x00, 0x1e, 0xac];
        let pps = [0x68, 0xeb, 0xe3, 0xcb];
        let mut avcc = vec![1, 0x64, 0x00, 0x1e, 0xff, 0xe1];
        avcc.extend_from_slice(&(sps.len() as u16).to_be_bytes());
        avcc.extend_from_slice(&sps);
        avcc.push(1);
        avcc.extend_from_slice(&(pps.len() as u16).to_be_bytes());
        avcc.extend_from_slice(&pps);
        entry.extend_from_slice(&bx(b"avcC", &avcc));
        bx(b"avc1", &entry)
    }

    #[test]
    fn tracks_keep_ticks_stsd_and_edits() {
        let file = synthetic(avc1());
        let header = locate_moov(file.len() as u64, &mut |o, n| Ok(file[o as usize..(o as usize + n).min(file.len())].to_vec())).unwrap();
        let moov = &file[(header.offset + header.header_len) as usize..(header.offset + header.size.unwrap()) as usize];
        let video = children(moov).unwrap().into_iter().filter(|(k, _)| k == b"trak").nth(1).unwrap().1;
        let mut trak_kids = children(video).unwrap();
        let mut elst = u32s(&[1, 600, 0]);
        elst.extend_from_slice(&0x0001_0000u32.to_be_bytes());
        let edts = bx(b"edts", &full(b"elst", 0, &elst));
        let mut payload = Vec::new();
        for (kind, body) in trak_kids.drain(..) {
            payload.extend(bx(&kind, body));
        }
        payload.extend(edts);
        let mut mvhd = u32s(&[0, 0, 600, 0]);
        mvhd.extend_from_slice(&[0u8; 80]);
        let moov = [full(b"mvhd", 0, &mvhd), bx(b"trak", &payload)].concat();
        let tracks = tracks(&moov).unwrap();
        assert_eq!(tracks.len(), 1);
        let t = &tracks[0];
        assert_eq!((&t.handler, t.timescale, t.movie_timescale), (b"vide", 90000, 600));
        assert_eq!((t.width >> 16, t.height >> 16), (640, 360));
        assert_eq!(t.edits, vec![(600, 0)]);
        assert_eq!(&t.stsd[4..8], b"stsd");
        assert_eq!(t.samples.len(), 3);
        assert_eq!((t.samples[1].offset, t.samples[1].size, t.samples[1].duration, t.samples[1].cts), (1100, 50, 3000, 9000));
        assert!(t.samples[0].sync && !t.samples[1].sync);
    }

    #[test]
    fn indexes_a_synthetic_file() {
        let file = synthetic(avc1());
        let index = parse_file(&file).unwrap();
        assert_eq!(index.timescale, 90000);
        assert_eq!((index.width, index.height), (640, 360));
        assert_eq!(index.samples.len(), 3);
        let s = &index.samples;
        assert_eq!((s[0].offset, s[0].size), (1000, 100));
        assert_eq!((s[1].offset, s[1].size), (1100, 50));
        assert_eq!((s[2].offset, s[2].size), (5000, 70));
        // dts 0, 1/30, 2/30; pts shifted so the smallest is zero.
        assert_eq!(s[0].dts_100ns, 0);
        assert_eq!(s[1].dts_100ns, 333_333);
        assert_eq!(s[0].pts_100ns, 0);
        assert_eq!(s[1].pts_100ns, 1_000_000);
        assert_eq!(s[2].pts_100ns, 666_666);
        assert!(s[0].sync && !s[1].sync && !s[2].sync);
        assert_eq!(index.duration_100ns, 1_000_000);
        match &index.codec {
            VideoCodec::H264 { sps, pps, nal_length_size } => {
                assert_eq!(sps.len(), 1);
                assert_eq!(pps.len(), 1);
                assert_eq!(*nal_length_size, 4);
                assert_eq!(sps[0][0], 0x67);
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(index.sync_sample_before(900_000), 0);
        assert_eq!(index.video_bytes(), 220);
        let ps = parameter_sets_annex_b(&index.codec);
        assert_eq!(&ps[..5], &[0, 0, 0, 1, 0x67]);
    }

    #[test]
    fn aac_config_is_read_from_esds() {
        fn esds(oti: u8, config: &[u8]) -> Vec<u8> {
            let mut decoder = vec![0; 13];
            decoder[0] = oti;
            decoder[1] = 0x15; // AudioStream
            decoder.extend_from_slice(&[5, config.len() as u8]);
            decoder.extend_from_slice(config);
            // All three optional ES fields, then DecoderConfig and SLConfig.
            let mut es = vec![0, 1, 0xe0, 0, 2, 1, b'x', 0, 3, 4, decoder.len() as u8];
            es.extend(decoder);
            es.extend_from_slice(&[6, 1, 2]);
            let mut encoded = vec![3, 0x80, 0x80, 0x80, es.len() as u8];
            encoded.extend(es);
            encoded
        }
        let track = |kind, descriptors: &[u8]| {
            let mut entry = vec![0; 28];
            entry[16..18].copy_from_slice(&6u16.to_be_bytes());
            entry[24..28].copy_from_slice(&(22_050u32 << 16).to_be_bytes());
            entry.extend(full(b"esds", 0, descriptors));
            indexed_trak(b"soun", bx(kind, &entry))
        };
        let parse = |descriptors: &[u8]| aac_track(&moov_with(1000, &[track(b"mp4a", descriptors)]));
        for (oti, config, object_type, rate, channels) in [
            (0x40, &[0x11, 0x90][..], 2, 48_000, 2),              // LC
            (0x66, &[0x2b, 0x11, 0x88], 5, 48_000, 2),            // explicit SBR, core 24 kHz
            (0x40, &[0xeb, 0x09, 0x88], 29, 48_000, 1),           // explicit PS
            (0x67, &[0x11, 0x80], 2, 48_000, 6),                  // PCE uses entry channels
            (0x68, &[0x17, 0x80, 0xbb, 0x80, 0x38], 2, 96_000, 8), // explicit rate, channel config 7
            (0x40, &[0xf9, 0x48, 0x40], 42, 44_100, 2),           // escaped object type
            (0x40, &[0x11, 0xd8], 2, 48_000, 7),                  // channel config 11: 6.1
            (0x40, &[0x11, 0xe0], 2, 48_000, 8),                  // channel config 12: 7.1
            (0x40, &[0x11, 0xf0], 2, 48_000, 8),                  // channel config 14: 7.1
        ] {
            let aac = parse(&esds(oti, config)).unwrap().unwrap();
            assert_eq!(aac.config, config, "the decoder receives the original config");
            assert_eq!((aac.object_type, aac.sample_rate, aac.channels), (object_type, rate, channels));
            assert_eq!(aac.timescale, 90_000, "sample times stay in media ticks");
            assert_eq!(aac.samples.len(), 3);
            assert_eq!((aac.samples[1].offset, aac.samples[1].size, aac.samples[1].duration), (1100, 50, 3000));
        }
        for unread in [8u8, 9, 10, 13, 15] {
            let aac = parse(&esds(0x40, &[0x11, 0x80 | unread << 3])).unwrap().unwrap();
            assert_eq!(aac.channels, 6, "channel config {unread} takes the entry's count");
        }
        let lc = esds(0x40, &[0x11, 0x90]);
        let padded = parse(&[&lc[..], &[0]].concat()).unwrap().map(|aac| aac.sample_rate);
        assert_eq!(padded, Some(48_000), "bytes after the wanted descriptor are not read");
        let mixed = moov_with(1000, &[track(b"Opus", &[]), track(b"mp4a", &lc)]);
        assert_eq!(aac_track(&mixed), Ok(None), "only the first sound track counts");
        for mp3 in [0x69, 0x6b] {
            assert_eq!(parse(&esds(mp3, &[])), Ok(None), "MP3 in mp4a is not AAC");
        }
        assert_eq!(parse(&esds(0x40, &[0x16, 0x90])), Err(Mp4Error::Malformed("AAC frequency index")));
        assert!(matches!(parse(&lc[..lc.len() - 1]), Err(Mp4Error::Malformed(_))), "truncated ES descriptor");
        assert!(matches!(parse(&[3, 0x80, 0x80, 0x80, 0x80, 0]), Err(Mp4Error::Malformed(_))), "overlong size");
    }

    #[test]
    fn an_hevc_movie_indexes_like_an_h264_one() {
        let avc = parse_file(&synthetic(avc1())).unwrap();
        let movie = |kind, config: &[u8]| {
            let entry = [vec![0; 78], bx(b"hvcC", config), bx(b"free", &[0; 8])].concat();
            parse_file(&synthetic(bx(kind, &entry)))
        };
        let mut config = vec![0; 23];
        config[21] = 1; // two-byte sample NAL lengths
        let empty = movie(b"hev1", &config).unwrap();
        assert_eq!(empty.codec, VideoCodec::Hevc {
            vps: vec![], sps: vec![], pps: vec![], sei: vec![], nal_length_size: 2,
        }, "hev1 may carry all parameter sets in its samples");
        config[22] = 6;
        for kind in [39, 34, 32, 35, 33, 40] {
            config.extend_from_slice(&[0x80 | kind, 0, 1, 0, 2, kind << 1, 1]);
        }
        for kind in [b"hvc1", b"hev1"] {
            let index = movie(kind, &config).unwrap();
            assert_eq!(index.codec, VideoCodec::Hevc {
                vps: vec![vec![64, 1]], sps: vec![vec![66, 1]], pps: vec![vec![68, 1]],
                sei: vec![vec![78, 1], vec![80, 1]], nal_length_size: 2,
            });
            let mut expected = Vec::new();
            for byte in [64, 66, 68, 78, 80] {
                expected.extend_from_slice(&[0, 0, 0, 1, byte, 1]);
            }
            assert_eq!(parameter_sets_annex_b(&index.codec), expected, "VPS, SPS, PPS, then both SEIs");
            assert_eq!(index.samples, avc.samples, "codec choice preserves the full sample table");
            assert_eq!(index.sync_sample_before(900_000), 0);
        }
        config.pop();
        assert!(matches!(movie(b"hvc1", &config), Err(Mp4Error::Malformed(_))),
            "a NAL cannot extend into the next box");
        assert_eq!(parse_file(&synthetic(bx(b"hvc1", &[0; 78]))), Err(Mp4Error::Missing("hvcC")));
    }

    #[test]
    fn a_duration_does_not_need_the_codec() {
        let entry = |kind, config_kind, config: &[u8]| {
            bx(kind, &[vec![0; 78], bx(config_kind, config)].concat())
        };
        let mut hvcc = vec![0; 22];
        hvcc.extend_from_slice(&[1, 32, 0, 1, 0, 2, 64, 1]); // one VPS
        for valid in [
            avc1(), entry(b"hvc1", b"hvcC", &hvcc),
            entry(b"hev1", b"hvcC", &[0; 23]), bx(b"mp4v", &[0; 78]),
        ] {
            let file = synthetic(valid); // includes a sound track, no mvhd
            assert_eq!(duration_100ns(&file), Ok(parse_file(&file).unwrap().duration_100ns));
        }
        for (broken, expected) in [
            (bx(b"hvc1", &[0; 78]), Mp4Error::Missing("hvcC")),
            (entry(b"hvc1", b"hvcC", &[1]), Mp4Error::Malformed("hvcC")),
            (bx(b"hvc1", &[0; 77]), Mp4Error::Malformed("visual sample entry")),
            (entry(b"avc1", b"avcC", &[1]), Mp4Error::Malformed("avcC")),
        ] {
            let file = synthetic(broken);
            assert_eq!(parse_file(&file).unwrap_err(), expected);
            assert_eq!(duration_100ns(&file), Ok(1_000_000), "mdhd still supplies the duration");
        }

        let mut first = indexed_trak(b"vide", entry(b"hvc1", b"hvcC", &hvcc));
        let mdhd = first.windows(4).position(|w| w == b"mdhd").unwrap();
        first[mdhd + 20..mdhd + 24].fill(0); // mdhd duration zero: use the last sample's normalized PTS
        let second = indexed_trak(b"vide", avc1());
        let healthy = bx(b"moov", &[first.as_slice(), &second].concat());
        assert_eq!(parse_file(&healthy).unwrap().duration_100ns, 666_666);
        assert_eq!(duration_100ns(&healthy), Ok(666_666), "prefer the first indexable track");
        let config = first.windows(4).position(|w| w == b"hvcC").unwrap();
        first[config..config + 4].copy_from_slice(b"free");
        let both = bx(b"moov", &[first.as_slice(), &second].concat());
        assert_eq!(parse_file(&both).unwrap().duration_100ns, 1_000_000);
        assert_eq!(duration_100ns(&both), Ok(1_000_000), "prefer the second, indexable track");
        let broken_second = indexed_trak(b"vide", bx(b"avc1", &[0; 78]));
        let neither = bx(b"moov", &[first.as_slice(), &broken_second].concat());
        assert!(parse_file(&neither).is_err(), "no track indexes");
        assert_eq!(duration_100ns(&neither), Ok(666_666), "fall back to the first timed track");

        for missing in ["mdhd", "stts"] {
            let mut trak = second.clone();
            let at = trak.windows(4).position(|w| w == missing.as_bytes()).unwrap();
            trak[at..at + 4].copy_from_slice(b"free");
            let file = bx(b"moov", &trak);
            let error = Mp4Error::Missing(missing);
            assert_eq!(parse_file(&file).unwrap_err(), error);
            assert_eq!(duration_100ns(&file).unwrap_err(), error, "timing needs both mdhd and the sample table");
        }
    }

    #[test]
    fn other_codecs_are_named_not_decoded() {
        let mut entry = vec![0u8; 78];
        entry[24..26].copy_from_slice(&320u16.to_be_bytes());
        entry[26..28].copy_from_slice(&240u16.to_be_bytes());
        let file = synthetic(bx(b"mp4v", &entry));
        let index = parse_file(&file).unwrap();
        assert_eq!(index.codec, VideoCodec::Other("mp4v".into()));
    }

    #[test]
    fn nal_splitting() {
        let sample = [0, 0, 0, 2, 0x65, 0xaa, 0, 0, 0, 1, 0x41];
        let mut out = Vec::new();
        sample_to_annex_b(&sample, 4, &mut out).unwrap();
        assert_eq!(out, vec![0, 0, 0, 1, 0x65, 0xaa, 0, 0, 0, 1, 0x41]);
        let mut out = Vec::new();
        assert!(sample_to_annex_b(&[0, 0, 0, 9, 1], 4, &mut out).is_err());
        assert!(sample_to_annex_b(&[1, 0x65], 3, &mut out).is_err());
    }

    #[test]
    fn headers_and_hostile_input() {
        assert!(matches!(parse_box_header(b"\0\0\0\x03abcd", 0), Err(Mp4Error::Malformed(_))));
        assert!(matches!(parse_box_header(b"\0\0\0\x10\x01\x02\x03\x04", 0), Err(Mp4Error::NotMp4)));
        let h = parse_box_header(b"\0\0\0\0mdat", 7).unwrap();
        assert_eq!(h.size, None);
        assert_eq!(h.offset, 7);
        assert!(matches!(parse_file(b"hello world, not an mp4"), Err(_)));
        let mut file = synthetic(avc1());
        // Truncate the moov: must error, never panic.
        let cut = file.len() - 8100;
        file.truncate(cut);
        assert!(parse_file(&file).is_err());
        let (frag, _) = fragment::tests::movie(1);
        assert_eq!(parse_file(&frag).unwrap().samples.len(), 4);
        assert_eq!(parse_moov(&bx(b"mvex", &[])).unwrap_err(), Mp4Error::Fragmented);

        // An extended-size box whose last byte is missing.
        let mut short = bx(b"moov", &17u64.to_be_bytes());
        short[..4].copy_from_slice(&1u32.to_be_bytes());
        let child_size = Mp4Error::Malformed("child box size");
        assert_eq!(parse_moov(&short).unwrap_err(), child_size, "video index bounds each child");
        assert_eq!(tracks(&short).unwrap_err(), child_size, "track listing bounds each child");
        assert_eq!(audio_edit(&short).unwrap_err(), child_size, "audio edit bounds each child");
        assert_eq!(parse_file(&short).unwrap_err(), Mp4Error::Malformed("moov extent"), "moov must fit the file");

        let mut header = BoxHeader { kind: *b"free", offset: 8, header_len: 16, size: Some(32) };
        assert_eq!(header.payload_range(40), Some(24..40), "a box can end exactly at its container boundary");
        header.size = Some(u64::MAX);
        assert_eq!(header.payload_range(40), None, "a box end cannot wrap back into its container");
        header.size = Some((1u64 << 32) + 20);
        assert_eq!(header.payload_range(40), None, "a 64-bit size must fit before conversion to a slice index");

        // A child whose 64-bit size wraps `pos + size` back inside the container (an 8-byte box,
        // then 2^64 - 4): the old bounds check passed and the slice panicked.
        let wrap = [&8u32.to_be_bytes()[..], b"free", &1u32.to_be_bytes(), b"free", &(u64::MAX - 3).to_be_bytes()].concat();
        assert_eq!(parse_moov(&wrap).unwrap_err(), child_size, "a wrapping child size is refused by the video index");
        assert_eq!(tracks(&wrap).unwrap_err(), child_size, "a wrapping child size is refused by the track listing");
        assert_eq!(audio_edit(&wrap).unwrap_err(), child_size, "a wrapping child size is refused by the audio edit");
        // A top-level box sized to just below 2^64: the walk must not overflow `pos + 8`.
        let far = [&1u32.to_be_bytes()[..], b"free", &(u64::MAX - 3).to_be_bytes(), &[0u8; 8]].concat();
        assert!(parse_file(&far).is_err(), "a top-level size near 2^64 ends the walk with an error");

        let mut out = Vec::new();
        assert_eq!(sample_to_annex_b(&2u32.to_be_bytes(), 4, &mut out), Err(Mp4Error::Malformed("nal length")),
            "the declared NAL must fit after the length prefix");
        assert!(out.is_empty(), "an incomplete first NAL emits no start code");
    }

    #[test]
    fn locate_moov_walks_past_mdat() {
        let file = synthetic(avc1());
        let mut reads = 0;
        let header = locate_moov(file.len() as u64, &mut |offset, len| {
            reads += 1;
            let start = offset as usize;
            Ok(file[start..(start + len).min(file.len())].to_vec())
        })
        .unwrap();
        assert_eq!(&header.kind, b"moov");
        assert_eq!(header.offset, 20);
        assert_eq!(reads, 2, "ftyp header, then moov header");
    }
}
