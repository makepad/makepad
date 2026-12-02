use makepad_mp4_index::{aac_track, parse_moov, AacTrack, FragmentTrack, Fragments, Mp4Error, Mp4Index, PcmFormat, Sample, VideoCodec, HNS_PER_SECOND};
use std::{fmt, ops::Range};

#[derive(Debug)]
pub enum Mp4SessionError {
    Io(String),
    Index(Mp4Error),
    Unsupported(&'static str),
    Decoder(String),
}

impl fmt::Display for Mp4SessionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(s) | Self::Decoder(s) => f.write_str(s),
            Self::Index(e) => e.fmt(f),
            Self::Unsupported(s) => f.write_str(s),
        }
    }
}

impl std::error::Error for Mp4SessionError {}

impl From<Mp4Error> for Mp4SessionError {
    fn from(e: Mp4Error) -> Self {
        Self::Index(e)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PacketKind { Video, Audio }

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Packet {
    pub kind: PacketKind,
    pub range: Range<u64>,
    pub pts_100ns: i64,
    pub sync: bool,
    /// PCM frames in a data or silence packet; zero for encoded packets.
    pub pcm_frames: u32,
}

/// Maximum number of interleaved stereo frames in a movie sound chunk.
pub const SOUND_CHUNK_FRAMES: usize = 4096;

pub enum SoundSetup { Aac(AacTrack), Pcm(PcmFormat) }

struct PcmSpan { offset: u64, first: i64, frames: u64 }

impl PcmSpan {
    fn end(&self) -> i128 { i128::from(self.first) + i128::from(self.frames) }
}

enum SoundIndex {
    None,
    Packets(Vec<Sample>),
    Pcm { format: PcmFormat, runs: Vec<PcmSpan> },
    Unplayable(Mp4Error),
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
struct SoundCursor {
    run: usize, // Packet index for AAC, run index for PCM.
    frame: u64, // Absolute output frame, including gaps.
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct DemuxPosition { video_at: usize, audio_at: SoundCursor }

pub struct Demux {
    video: Mp4Index,
    audio: SoundIndex,
    setup: Option<SoundSetup>,
    video_at: usize,
    audio_at: SoundCursor,
}

fn check_range(offset: u64, size: u32, file_len: u64) -> Result<(), Mp4Error> {
    if file_len.checked_sub(offset).is_some_and(|remaining| u64::from(size) <= remaining) {
        Ok(())
    } else {
        Err(Mp4Error::Malformed("sample outside file"))
    }
}

// Convert the difference between two track clocks before rounding to the output unit.
fn relative_time(time: i128, scale: u32, origin: (u32, i64), unit: u32) -> Result<i64, Mp4Error> {
    let ticks = time * i128::from(origin.0) - i128::from(origin.1) * i128::from(scale);
    let divisor = i128::from(scale) * i128::from(origin.0);
    let value = (ticks * i128::from(unit)).checked_div_euclid(divisor).ok_or(Mp4Error::Malformed("audio timescale"))?;
    i64::try_from(value).map_err(|_| Mp4Error::Malformed("audio timestamp"))
}

fn audio_samples(track: &mut AacTrack, file_len: u64, origin: (u32, i64),
    runs: impl Iterator<Item = (u64, usize)>) -> Result<Vec<Sample>, Mp4Error>
{
    let timestamp = |ticks| relative_time(ticks, track.timescale, origin, HNS_PER_SECOND as u32);
    let mut samples = Vec::with_capacity(track.samples.len());
    let mut entries = std::mem::take(&mut track.samples).into_iter();
    for (time, count) in runs {
        let mut ticks = i128::from(time);
        for s in entries.by_ref().take(count) {
            check_range(s.offset, s.size, file_len)?;
            samples.push(Sample { offset: s.offset, size: s.size, sync: s.sync,
                dts_100ns: timestamp(ticks)?, pts_100ns: timestamp(ticks + i128::from(s.cts))? });
            ticks += i128::from(s.duration);
        }
    }
    Ok(samples)
}

type IndexedSound = Result<Option<(SoundIndex, SoundSetup)>, Mp4Error>;

fn fragment_sound(tracks: &[FragmentTrack], file_len: u64, origin: (u32, i64)) -> IndexedSound {
    let tracks = tracks.iter().filter(|track| &track.handler == b"soun");
    for t in tracks.clone().filter(|t| t.enabled).chain(tracks.filter(|t| !t.enabled)) {
        if let Some(mut aac) = t.aac()? {
            let runs = t.runs.iter().map(|r| (r.time, r.count as usize));
            let packets = audio_samples(&mut aac, file_len, origin, runs)?;
            return Ok(Some((SoundIndex::Packets(packets), SoundSetup::Aac(aac))));
        }
        if let Some((format, runs)) = t.pcm()? {
            let stride = u64::from(format.bits / 8) * u64::from(format.channels);
            let mut spans = Vec::with_capacity(runs.len());
            for r in runs.into_iter().filter(|r| r.bytes != 0) {
                let first = relative_time(i128::from(r.time), t.timescale, origin, format.rate)?;
                let span = PcmSpan { offset: r.offset, first, frames: r.bytes / stride };
                // PCM packet times, including the end of the run, must fit the movie clock.
                relative_time(span.end(), format.rate, (1, 0), HNS_PER_SECOND as u32)?;
                spans.push(span);
            }
            return Ok(Some((SoundIndex::Pcm { format, runs: spans }, SoundSetup::Pcm(format))));
        }
    }
    Ok(None)
}

impl Demux {
    /// Index a flat moov payload. Check every range before making any packet accessible.
    pub fn new(moov: &[u8], file_len: u64) -> Result<Self, Mp4SessionError> {
        let video = parse_moov(moov)?;
        let audio = aac_track(moov).and_then(|track| track.map(|mut track| {
            let count = track.samples.len();
            let samples = audio_samples(&mut track, file_len, (1, 0), std::iter::once((0, count)))?;
            Ok((SoundIndex::Packets(samples), SoundSetup::Aac(track)))
        }).transpose());
        Self::indexed(video, file_len, audio)
    }

    /// Index complete fragments following moov. The scan skips media and random-access tables.
    pub fn fragmented(moov: &[u8], first: u64, file_len: u64,
        read: &mut dyn FnMut(u64, usize) -> Result<Vec<u8>, String>) -> Result<Self, Mp4SessionError>
    {
        let mut fragments = Fragments::new(moov, first)?;
        fragments.extend(file_len, read)?;
        let mut video = fragments.video_index()?;
        let Some(head) = video.samples.first() else {
            return Err(Mp4SessionError::Unsupported("movie has no pictures"));
        };
        let first_dts = head.dts_100ns;
        for sample in &mut video.samples { sample.dts_100ns -= first_dts; }
        let origin = fragments.video_origin()?;
        Self::indexed(video, file_len, fragment_sound(&fragments.tracks, file_len, origin))
    }

    fn indexed(video: Mp4Index, file_len: u64, sound: IndexedSound) -> Result<Self, Mp4SessionError> {
        if matches!(video.codec, VideoCodec::Other(_)) {
            return Err(Mp4SessionError::Unsupported("video codec is not H.264 or HEVC"));
        }
        for s in &video.samples { check_range(s.offset, s.size, file_len)?; }
        let (audio, setup) = match sound {
            Ok(Some((index, setup))) => (index, Some(setup)),
            Ok(None) => (SoundIndex::None, None),
            Err(e) => (SoundIndex::Unplayable(e), None),
        };
        let mut demux = Self { video, audio, setup, video_at: 0, audio_at: SoundCursor::default() };
        if matches!(demux.audio, SoundIndex::Pcm { .. }) { demux.seek_sound(0); }
        Ok(demux)
    }

    pub fn sound(&self) -> Option<&SoundSetup> { self.setup.as_ref() }

    /// Where the next packet comes from.
    pub fn position(&self) -> DemuxPosition {
        DemuxPosition { video_at: self.video_at, audio_at: self.audio_at }
    }

    /// Go back to a place `position` gave on this demux.
    pub fn restore(&mut self, at: DemuxPosition) {
        self.video_at = at.video_at;
        self.audio_at = at.audio_at;
    }

    pub fn seek(&mut self, pts_100ns: i64) {
        self.video_at = self.video.sync_sample_before(pts_100ns);
        let start = self.video.samples.get(self.video_at).map_or(0, |s| s.dts_100ns);
        if let SoundIndex::Packets(samples) = &self.audio {
            self.audio_at.run = samples.partition_point(|s| s.dts_100ns < start);
        } else {
            self.seek_sound(start);
        }
    }

    pub(crate) fn seek_sound(&mut self, target: i64) -> i64 {
        match &self.audio {
            SoundIndex::Packets(samples) => {
                let at = samples.partition_point(|s| s.dts_100ns <= target).saturating_sub(2);
                self.audio_at.run = at;
                samples.get(at).map_or(target, |s| s.dts_100ns)
            }
            SoundIndex::Pcm { format, runs } => {
                let frame = i128::from(target) * i128::from(format.rate) / i128::from(HNS_PER_SECOND);
                let frame = u64::try_from(frame).unwrap_or_default();
                let run = runs.partition_point(|r| r.end() <= i128::from(frame));
                self.audio_at = SoundCursor { run, frame };
                pcm_pts(frame, format.rate)
            }
            _ => target,
        }
    }

    fn next_packet(&mut self, kind: PacketKind) -> Option<Packet> {
        let (samples, cursor) = match kind {
            PacketKind::Video => (&self.video.samples, &mut self.video_at),
            PacketKind::Audio => match &self.audio {
                SoundIndex::Packets(samples) => (samples, &mut self.audio_at.run),
                SoundIndex::Pcm { format, runs } => {
                    let cursor = &mut self.audio_at;
                    let span = runs.get(cursor.run)?;
                    let frame = i128::from(cursor.frame);
                    let limit = SOUND_CHUNK_FRAMES as i128;
                    let (count, range) = if frame < i128::from(span.first) {
                        ((i128::from(span.first) - frame).min(limit), 0..0)
                    } else {
                        let count = (span.end() - frame).min(limit);
                        let stride = u64::from(format.channels) * u64::from(format.bits / 8);
                        let offset = span.offset + (frame - i128::from(span.first)) as u64 * stride;
                        (count, offset..offset + count as u64 * stride)
                    };
                    let pts_100ns = pcm_pts(cursor.frame, format.rate);
                    cursor.frame += count as u64;
                    if i128::from(cursor.frame) == span.end() { cursor.run += 1; }
                    return Some(Packet { kind, range, pts_100ns, sync: true, pcm_frames: count as u32 });
                }
                _ => return None,
            },
        };
        let sample = samples.get(*cursor)?;
        *cursor += 1;
        Some(Packet { kind, range: sample.offset..sample.offset + u64::from(sample.size),
            pts_100ns: sample.pts_100ns, sync: sample.sync, pcm_frames: 0 })
    }
}

fn pcm_pts(frame: u64, rate: u32) -> i64 {
    (i128::from(frame) * i128::from(HNS_PER_SECOND) / i128::from(rate)) as i64
}

impl Iterator for Demux {
    type Item = Packet;

    fn next(&mut self) -> Option<Packet> {
        let video = self.video.samples.get(self.video_at);
        let audio_dts = match &self.audio {
            SoundIndex::Packets(samples) => samples.get(self.audio_at.run).map(|s| s.dts_100ns),
            SoundIndex::Pcm { format, runs } => runs.get(self.audio_at.run).map(|_| pcm_pts(self.audio_at.frame, format.rate)),
            _ => None,
        };
        let kind = match (video, audio_dts) {
            (Some(v), Some(a)) if a < v.dts_100ns => PacketKind::Audio,
            (Some(_), _) => PacketKind::Video,
            (_, Some(_)) => PacketKind::Audio,
            _ => return None,
        };
        self.next_packet(kind)
    }
}

#[cfg(not(target_arch = "wasm32"))]
mod session;
#[cfg(not(target_arch = "wasm32"))]
pub use session::{first_picture, FirstPicture, Mp4Audio, Mp4Session, Mp4SessionOptions, SoundChunk};
