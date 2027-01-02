#![forbid(unsafe_code)]
//! Pure-Rust W3C Media Source Extensions (MSE) coded-frame engine:
//! `MediaSourceState`, `SourceBufferState`, `TrackBuffer`, coded-frame splicing,
//! bounded GOP eviction, `SourceBuffer.remove`, `TimeRanges` intersection,
//! decoder feeding, and progressive container sniffing.

use crate::media_codecs::ContainerKind;
use makepad_audio_decode::mp3::FrameHeader;
use makepad_mp4_index::{
    ColorBox, Mp4Error, MseInitSegment, MseMp4Parser, MseParseEvent, MseTrackCodec, MseVideoCodec,
    Rotation, TrackOrientation,
};
use makepad_web_dom::NodeId;
use makepad_web_types::media::{
    AudioCodecConfig, AudioCodecKind, BufferedInput, EncodedAudioPacket, EncodedVideoPacket,
    MediaDecoderSession, PacketReader,
    VideoCodecConfig, VideoCodecKind, VideoColorSpace, VideoOrientation, VideoRotation,
};
use makepad_web_types::media_store::ADJACENCY_FUDGE_MIN_NS;
pub use makepad_web_types::media_store::CodedFrame;
use makepad_webm_demux::{
    WebmCodec, WebmColor, WebmError, WebmEvent, WebmInitSegment, WebmStreamParser,
};
use std::borrow::Cow;
use std::collections::HashMap;

use std::sync::{Arc, atomic::{AtomicUsize, Ordering}};

// RuntimeConfig can impose a smaller per-track limit. All tracks also
// compete for the same process budget.
pub const MAX_VIDEO_BUFFER_BYTES: usize = 512 << 20;
pub const MAX_AUDIO_BUFFER_BYTES: usize = MAX_VIDEO_BUFFER_BYTES;

const NS_PER_SEC: i64 = 1_000_000_000;
const EVICT_BEHIND_KEEP_NS: i64 = 5 * NS_PER_SEC;
const EVICT_AHEAD_KEEP_NS: i64 = 30 * NS_PER_SEC;
const PINNED_BEHIND_NS: i64 = 500_000_000;
const PINNED_AHEAD_NS: i64 = 2 * NS_PER_SEC;
pub(super) const BUFFER_START_TOLERANCE_NS: i64 = 100_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppendMode { Segments, Sequence }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaSourceReadyState { Closed, Open, Ended }

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MseError { Encrypted, QuotaExceeded, Malformed(String) }

#[derive(Clone, Debug)]
pub enum TrackConfig { Video(VideoCodecConfig), Audio(AudioCodecConfig) }

impl TrackConfig {
    fn audio(codec: AudioCodecKind, sample_rate: u32, channels: u8, extra_data: Vec<u8>) -> Self {
        Self::Audio(AudioCodecConfig {
            codec, sample_rate, channels, pre_skip_frames: 0, output_gain_q8: 0, extra_data,
        })
    }

    pub(crate) fn opus(channels: u8, pre_skip_frames: u32, output_gain_q8: i16, extra_data: Vec<u8>) -> Self {
        Self::Audio(AudioCodecConfig {
            codec: AudioCodecKind::Opus, sample_rate: 48_000, channels: channels.max(1),
            pre_skip_frames, output_gain_q8, extra_data,
        })
    }
}

#[derive(Clone, Copy)]
enum RandomAccess {
    Next,
    Preroll(i64),
}

/// Charge storage once, until the last playback or worker reference goes away.
/// An append reserves its input before copying it out of the JS buffer.
static MSE_BYTES: AtomicUsize = AtomicUsize::new(0);

fn budget_for_ram(bytes: u64) -> usize {
    (bytes / 32).clamp(256 << 20, 512 << 20) as usize
}

pub(crate) fn mse_budget() -> usize {
    #[cfg(feature = "audio")]
    if let Some(host) = makepad_web_audio::nodes_source::AudioBufferHost::get() {
        return budget_for_ram(host.physical_memory_bytes.unwrap_or_default());
    }
    budget_for_ram(0)
}

#[derive(Debug)]
pub(crate) struct Reservation(usize);

impl Reservation {
    pub(crate) fn acquire(bytes: usize) -> Result<Self, MseError> {
        let limit = mse_budget();
        MSE_BYTES.try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
            used.checked_add(bytes).filter(|&next| next <= limit)
        }).map_err(|_| MseError::QuotaExceeded)?;
        Ok(Self(bytes))
    }

    fn take(&mut self, bytes: usize) -> Self {
        self.0 -= bytes;
        Self(bytes)
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        if self.0 != 0 { MSE_BYTES.fetch_sub(self.0, Ordering::Relaxed); }
    }
}

/// A track's coded frames, each charged to the process budget until its last holder lets go.
type FrameIndex = makepad_web_types::media_store::FrameIndex<Reservation>;

/// A decoder can read the current configuration up to a gap. The next
/// decode rank is shared only while this immutable index is in use.
struct ReadAhead {
    frames: FrameIndex,
    configs: Arc<HashMap<u32, TrackConfig>>,
    config_gen: u32,
    end_ns: i64,
    next: AtomicUsize,
}

impl ReadAhead {
    fn at(&self, rank: usize) -> Option<&CodedFrame> {
        if rank >= self.frames.len() { return None; }
        let frame = &self.frames[rank];
        (frame.config_gen == self.config_gen && frame.pts_ns < self.end_ns).then_some(frame)
    }

    fn claim(&self) -> Option<&CodedFrame> {
        let rank = self.next.load(Ordering::Acquire);
        let frame = self.at(rank)?;
        // One reader. A failed claim means the page took the cursor back.
        self.next.compare_exchange(rank, rank + 1, Ordering::AcqRel, Ordering::Acquire).ok()?;
        Some(frame)
    }
}

impl PacketReader<EncodedVideoPacket> for ReadAhead {
    fn next_packet(&self) -> Option<EncodedVideoPacket> {
        let TrackConfig::Video(config) = self.configs.get(&self.config_gen)? else { return None };
        Some(coded_frame_to_video_packet(self.claim()?, Some(config)))
    }
}

impl PacketReader<EncodedAudioPacket> for ReadAhead {
    fn next_packet(&self) -> Option<EncodedAudioPacket> {
        Some(coded_frame_to_audio_packet(self.claim()?, self.configs.get(&self.config_gen)))
    }
}

enum DecodeCursor {
    Page(usize),
    Decoder(Arc<ReadAhead>),
}

impl DecodeCursor {
    fn position(&self) -> usize {
        match self {
            Self::Page(n) => *n,
            Self::Decoder(input) => input.next.load(Ordering::Acquire),
        }
    }

    fn reclaim(&mut self) -> &mut usize {
        if let Self::Decoder(input) = self {
            let at = input.next.swap(usize::MAX, Ordering::AcqRel);
            *self = Self::Page(at);
        }
        let Self::Page(at) = self else { unreachable!() };
        at
    }
}

// Parser snapshots have an independent cursor. Only the playing track may
// lend its cursor to a decoder, and dropping it revokes outstanding reads.
impl Clone for DecodeCursor {
    fn clone(&self) -> Self { Self::Page(self.position()) }
}

impl Drop for DecodeCursor {
    fn drop(&mut self) {
        if let Self::Decoder(input) = self {
            input.next.store(usize::MAX, Ordering::Release);
        }
    }
}

#[derive(Clone)]
pub struct TrackBuffer {
    frames: FrameIndex,
    pub max_bytes: usize,
    /// Coalesced presentation ranges `[(start_ns, end_ns)]`, sorted ascending.
    pub buffered: Vec<(i64, i64)>,
    cursor: DecodeCursor,
    need_rap: Option<RandomAccess>,
    pub active_config_gen: u32,
    pub current_config_gen: u32,
    pub configs: Arc<HashMap<u32, TrackConfig>>,
    pub group_end_ns: Option<i64>,
    /// Decode time of the frame appended last in this group, and the group's longest frame.
    last_appended: Option<(i64, i64)>,
}

impl TrackBuffer {
    pub fn new(max_bytes: usize) -> Self {
        Self {
            frames: FrameIndex::default(), max_bytes, buffered: Vec::new(),
            cursor: DecodeCursor::Page(0), need_rap: Some(RandomAccess::Next), active_config_gen: 0, current_config_gen: 0,
            configs: Arc::default(), group_end_ns: None, last_appended: None,
        }
    }

    fn remove_slice(&mut self, start: usize, end: usize) {
        let cursor = self.cursor.reclaim();
        let (left, rest) = self.frames.split(start);
        let (_, right) = rest.split(end - start);
        self.frames = FrameIndex::join(left, right);
        if *cursor >= end {
            *cursor -= end - start;
        } else if *cursor > start {
            *cursor = start;
            self.need_rap.get_or_insert(RandomAccess::Next);
        }
    }

    fn trim_before(&mut self, deadline: i64, target: usize) {
        if self.frames.bytes() <= target { return; }
        let limit = self.frames.before(deadline);
        let eligible = if limit == self.frames.len() { limit } else { self.frames.preceding_key(limit) };
        let needed = self.frames.prefix_count(self.frames.bytes() - target);
        let cut = self.frames.next_key(needed).min(eligible);
        if cut > 0 { self.remove_slice(0, cut); }
    }

    /// Bulk GOP lookup and unlink are logarithmic. Each subtree carries its
    /// PTS extrema so a reordered picture cannot escape the pinned interval.
    pub fn evict_for_incoming(&mut self, incoming_bytes: usize, current_time_ns: i64) -> Result<(), MseError> {
        if incoming_bytes > self.max_bytes { return Err(MseError::QuotaExceeded); }
        let behind = current_time_ns.saturating_sub(EVICT_BEHIND_KEEP_NS);
        let ahead = current_time_ns.saturating_add(EVICT_AHEAD_KEEP_NS.max(PINNED_AHEAD_NS));
        let pin = current_time_ns.saturating_sub(PINNED_BEHIND_NS);
        let before = self.frames.len();
        let limit = self.max_bytes - incoming_bytes;
        let pressure = MSE_BYTES.load(Ordering::Relaxed).saturating_add(incoming_bytes).saturating_sub(mse_budget());
        let target = limit.min(self.frames.bytes().saturating_sub(pressure));
        self.trim_before(behind, target);
        if self.frames.bytes() > target {
            let available = self.frames.suffix_from(ahead.max(self.group_end_ns.unwrap_or(ahead)));
            let last = self.frames.prefix_count(target + 1) - 1;
            let cut = self.frames.preceding_key(last).max(self.frames.next_key(available));
            if cut < self.frames.len() { self.remove_slice(cut, self.frames.len()); }
            self.trim_before(pin, target);
        }
        if before != self.frames.len() { self.recompute_buffered(); }
        if self.frames.bytes() > limit { return Err(MseError::QuotaExceeded); }
        Ok(())
    }

    fn remove_overlap(&mut self, lo: i64, hi: i64, by_start: bool) {
        while let Some(idx) = self.frames.first_overlap(lo, hi, by_start) {
            self.remove_slice(idx, self.frames.next_key(idx + 1));
        }
    }

    /// Coded-frame processing + overlap splice (W3C MSE §3.5.8).
    #[allow(clippy::too_many_arguments)]
    pub fn append_frames(
        &mut self, mut frames: Vec<CodedFrame>, timestamp_offset_ns: i64,
        window_start_ns: i64, window_end_ns: i64, current_time_ns: i64,
    ) -> Result<Option<i64>, MseError> {
        let mut incoming_bytes = 0usize;
        // A new group starts at the first random access point inside the window.
        let mut need_keyframe = self.group_end_ns.is_none();
        frames.retain_mut(|f| {
            if need_keyframe && !f.is_keyframe { return false; }
            f.pts_ns = f.pts_ns.saturating_add(timestamp_offset_ns);
            f.dts_ns = f.dts_ns.saturating_add(timestamp_offset_ns);
            if f.end_pts_ns() <= window_start_ns || f.pts_ns >= window_end_ns { return false; }
            need_keyframe = false;
            incoming_bytes = incoming_bytes.saturating_add(f.bytes.len());
            true
        });
        if frames.is_empty() { return Ok(None); }
        self.evict_for_incoming(incoming_bytes, current_time_ns)?;
        let mut charge = Reservation::acquire(incoming_bytes)?;
        self.cursor.reclaim();

        let mut max_end_pts = i64::MIN;
        let old_end = self.buffered.last().map(|&(_, end)| end);
        for inc in &frames {
            max_end_pts = max_end_pts.max(inc.end_pts_ns());
            // Sequential appends cannot overlap an existing GOP. Avoid a
            // full track scan per sample, especially on long audio tracks.
            if old_end.is_none_or(|end| inc.pts_ns >= end) { continue; }
            self.remove_overlap(inc.pts_ns, inc.end_pts_ns(), false);
        }
        // Even a located key can be replaced while decoder input is full.
        // A parser reset alone must not replay a previously decoded GOP.
        let mut reseek = self.frames.is_empty() || matches!(self.need_rap, Some(RandomAccess::Preroll(_)));
        // A WebM block may name no duration; the distance between frames tells it.
        for f in &frames {
            let longest = self.last_appended.map_or(0, |(dts, longest)| longest.max(f.dts_ns.saturating_sub(dts)));
            self.last_appended = Some((f.dts_ns, longest.max(f.duration_ns)));
        }
        // A normal fragment is already in decode order. Build it in one
        // pass and copy a single spine of the previous persistent index.
        if self.frames.splice_rank(&frames[0]) == self.frames.len()
            && frames.windows(2).all(|pair| pair[0].dts_ns < pair[1].dts_ns)
        {
            let count = frames.len();
            let batch = FrameIndex::from_sorted(&mut frames.into_iter(), &mut |f| charge.take(f.bytes.len()), count);
            self.frames = FrameIndex::join(self.frames.clone(), batch);
        } else {
            for f in frames {
                let pos = self.frames.splice_rank(&f);
                if pos < self.cursor.position() {
                    if f.pts_ns >= current_time_ns.saturating_sub(250_000_000) {
                        reseek = true;
                    } else {
                        *self.cursor.reclaim() += 1;
                    }
                }
                let bytes = charge.take(f.bytes.len());
                let (left, right) = self.frames.split(pos);
                self.frames = FrameIndex::join(FrameIndex::join(left, FrameIndex::leaf(f, bytes)), right);
            }
        }
        self.group_end_ns = Some(self.group_end_ns.map_or(max_end_pts, |end| end.max(max_end_pts)));
        self.recompute_buffered();
        if reseek { self.reset_cursor(current_time_ns); }
        Ok(Some(max_end_pts))
    }

    /// W3C MSE §3.5.9 coded frame removal: remove `[start_ns, end_ns)` extended to next keyframe.
    pub fn remove_range(&mut self, start_ns: i64, end_ns: i64) {
        if start_ns >= end_ns { return; }
        self.remove_overlap(start_ns, end_ns, true);
        self.recompute_buffered();
    }

    pub fn recompute_buffered(&mut self) {
        self.buffered.clear();
        if self.frames.is_empty() { return; }
        let mut spans = Vec::new();
        self.frames.spans(&mut spans);
        spans.sort_by_key(|&(s, e, _)| (s, e));
        let (mut cur_s, mut cur_e, mut cur_dur) = spans[0];
        for &(s, e, d) in &spans[1..] {
            let fudge = (cur_dur.saturating_mul(2)).max(ADJACENCY_FUDGE_MIN_NS);
            if s <= cur_e.saturating_add(fudge) {
                cur_e = cur_e.max(e);
                cur_dur = d;
            } else {
                self.buffered.push((cur_s, cur_e));
                (cur_s, cur_e, cur_dur) = (s, e, d);
            }
        }
        self.buffered.push((cur_s, cur_e));
    }

    pub fn seek_to(&mut self, target_ns: i64) {
        self.need_rap = Some(RandomAccess::Preroll(target_ns));
        self.reset_cursor(target_ns);
    }

    fn reset_cursor(&mut self, current_time_ns: i64) {
        let cursor = self.cursor.reclaim();
        let access = *self.need_rap.get_or_insert(RandomAccess::Next);
        let target_ns = match access {
            RandomAccess::Next => current_time_ns,
            RandomAccess::Preroll(sample) => sample,
        };
        let Some(&(start, end)) = self.buffered.iter().find(|&&(_, end)| end > target_ns)
            .or_else(|| self.buffered.last()) else { *cursor = self.frames.len(); return; };
        // A B-frame can precede its own keyframe in presentation order.
        // Follow its decode order, even when the previous GOP is adjacent.
        if let Some(sample) = self.frames.first_overlap(target_ns, target_ns.saturating_add(1), false) {
            let key = self.frames.preceding_key(sample);
            let frame = &self.frames[key];
            if frame.is_keyframe && (start..end).contains(&frame.pts_ns)
                && frame.config_gen == self.frames[sample].config_gen
            {
                *cursor = key;
                return;
            }
            if matches!(access, RandomAccess::Preroll(_)) { *cursor = self.frames.len(); return; }
        }
        // Between samples, avoid treating a later GOP as missing preroll.
        let near_start = target_ns >= start.saturating_sub(BUFFER_START_TOLERANCE_NS);
        let before = self.frames.key_in(start, end.min(target_ns.saturating_add(1)), true);
        *cursor = before.or_else(|| {
            let i = self.frames.key_in(start, end, false)?;
            (matches!(access, RandomAccess::Next) || (near_start &&
                (self.frames[i].pts_ns == start || self.frames.first_overlap(start, end, true) == Some(i)))).then_some(i)
        }).unwrap_or(self.frames.len());
    }

    #[cfg(test)]
    fn pop_for_decode(&mut self) -> Option<(&CodedFrame, Option<&TrackConfig>, bool)> {
        self.pop_before(None)
    }

    fn pop_before(&mut self, end_ns: Option<i64>) -> Option<(&CodedFrame, Option<&TrackConfig>, bool)> {
        let cursor = self.cursor.reclaim();
        if self.need_rap.is_some() {
            *cursor = self.frames.next_key(*cursor);
        }
        if *cursor >= self.frames.len() { return None; }
        let frame = &self.frames[*cursor];
        if end_ns.is_some_and(|end| frame.pts_ns >= end) { return None; }
        self.need_rap = None;
        *cursor += 1;
        let changed = frame.config_gen != self.active_config_gen;
        self.active_config_gen = frame.config_gen;
        Some((frame, self.configs.get(&frame.config_gen), changed))
    }

    pub fn is_exhausted(&self) -> bool { self.cursor.position() >= self.frames.len() }

    /// Reconcile playback with an edit by the parser. A split or join keeps the
    /// leaves of the coded frame index, even for equal decode timestamps.
    fn resume_in(&self, frames: &FrameIndex, rank: usize) -> usize {
        if self.frames.ptr_eq(frames) { return rank; }
        let last = &self.frames[rank - 1];
        let same_time = |f: &CodedFrame| f.config_gen == last.config_gen && f.dts_ns == last.dts_ns;
        let first = frames.splice_rank(last);
        let mut at = first;
        while at < frames.len() && same_time(&frames[at]) {
            if std::ptr::eq(&frames[at], last) { return at + 1; }
            at += 1;
        }
        // The last consumed packet was removed. Within its timestamp group,
        // resume at the first unread survivor, even after a cut across the cursor.
        if at != first && rank < self.frames.len() && same_time(&self.frames[rank]) {
            let unread: std::collections::HashSet<_> = (rank..self.frames.len()).map(|i| &self.frames[i])
                .take_while(|f| same_time(f)).map(std::ptr::from_ref).collect();
            if let Some(i) = (first..at).find(|&i| unread.contains(&std::ptr::from_ref(&frames[i]))) {
                return i;
            }
        }
        at
    }

    fn decoder_reading(&mut self, end_ns: Option<i64>) -> bool {
        let DecodeCursor::Decoder(input) = &self.cursor else { return false };
        if end_ns == Some(input.end_ns) && Arc::weak_count(input) != 0 && input.at(self.cursor.position()).is_some() {
            return true;
        }
        self.cursor.reclaim();
        false
    }

    fn lend_cursor(&mut self, end_ns: i64) -> Option<BufferedInput> {
        let rank = self.cursor.position();
        if self.need_rap.is_some() || rank >= self.frames.len() { return None; }
        let frame = &self.frames[rank];
        if frame.pts_ns >= end_ns || frame.config_gen != self.active_config_gen { return None; }
        let config = self.configs.get(&frame.config_gen)?;
        let input = Arc::new(ReadAhead {
            frames: self.frames.clone(), configs: self.configs.clone(), config_gen: self.active_config_gen,
            end_ns, next: AtomicUsize::new(rank),
        });
        let reader = Arc::downgrade(&input);
        let stream = match config {
            TrackConfig::Video(_) => BufferedInput::Video(reader),
            TrackConfig::Audio(_) => BufferedInput::Audio(reader),
        };
        self.cursor = DecodeCursor::Decoder(input);
        Some(stream)
    }

    fn read_ahead(&mut self, session: &mut dyn MediaDecoderSession, end_ns: Option<i64>) -> Result<(), String> {
        if let Some(stream) = end_ns.and_then(|end| self.lend_cursor(end)) {
            let result = session.read_buffered(stream);
            if !matches!(result, Ok(true)) { self.cursor.reclaim(); }
            result.map_err(|e| e.to_string())?;
        }
        Ok(())
    }
}

/// The `audio/aac` (ADTS) and `audio/mpeg` byte streams: bare frames, which
/// carry no timestamps, between metadata that adds no coded frames.
pub struct MpegAudioParser {
    adts: bool,
    input: Vec<u8>,
    /// Sample rate, channels and `AudioSpecificConfig` of the last frame seen.
    config: Option<(u32, u8, Vec<u8>)>,
}

enum MpegAudioEvent {
    Config(AudioCodecConfig),
    Frame { duration_ns: i64, bytes: Vec<u8> },
}

/// What the bytes at the front of the input are.
enum MpegAudioUnit {
    /// More input is needed to tell, or to finish it.
    Partial,
    Metadata(usize),
    Frame { len: usize, payload: usize, samples: u32, config: (u32, u8, Vec<u8>) },
}

impl MpegAudioParser {
    fn new(adts: bool) -> Self {
        Self { adts, input: Vec::new(), config: None }
    }

    /// A frame has started and not finished; a partial tag does not count.
    fn in_frame(&self) -> bool {
        self.input.first() == Some(&0xFF)
    }

    fn push(&mut self, chunk: &[u8]) -> Result<Vec<MpegAudioEvent>, MseError> {
        self.input.extend_from_slice(chunk);
        let (mut at, mut events) = (0, Vec::new());
        while at < self.input.len() {
            match self.unit(&self.input[at..])? {
                MpegAudioUnit::Partial => break,
                MpegAudioUnit::Metadata(len) => at += len,
                MpegAudioUnit::Frame { len, payload, samples, config } => {
                    let rate = config.0;
                    if self.config.as_ref() != Some(&config) {
                        events.push(MpegAudioEvent::Config(AudioCodecConfig {
                            codec: if self.adts { AudioCodecKind::Aac } else { AudioCodecKind::Mp3 },
                            sample_rate: rate, channels: config.1,
                            pre_skip_frames: 0, output_gain_q8: 0, extra_data: config.2.clone(),
                        }));
                        self.config = Some(config);
                    }
                    // Whole nanoseconds per frame, so that appends add up the same however they are cut.
                    let duration_ns = i64::from(samples) * NS_PER_SEC / i64::from(rate);
                    events.push(MpegAudioEvent::Frame { duration_ns, bytes: self.input[at + payload..at + len].to_vec() });
                    at += len;
                }
            }
        }
        self.input.drain(..at);
        Ok(events)
    }

    fn unit(&self, bytes: &[u8]) -> Result<MpegAudioUnit, MseError> {
        let whole = |len: usize| if bytes.len() >= len { MpegAudioUnit::Metadata(len) } else { MpegAudioUnit::Partial };
        // A prefix of `tag`, so far.
        let starts = |tag: &[u8]| bytes.starts_with(tag) || tag.starts_with(bytes);
        if starts(b"ID3") {
            if bytes.len() < 10 { return Ok(MpegAudioUnit::Partial); }
            let size = bytes[6..10].iter().fold(0usize, |size, &b| (size << 7) | usize::from(b & 0x7F));
            return Ok(whole(10 + size + if bytes[5] & 0x10 != 0 { 10 } else { 0 }));
        }
        if starts(b"TAG") {
            return Ok(whole(128));
        }
        if starts(b"ICY ") {
            return Ok(bytes.windows(4).position(|w| w == b"\r\n\r\n")
                .map_or(MpegAudioUnit::Partial, |end| MpegAudioUnit::Metadata(end + 4)));
        }
        if self.adts { adts_unit(bytes) } else { mp3_unit(bytes) }
    }
}

fn not_a_frame() -> MseError {
    MseError::Malformed("the append holds no MPEG audio frame where one is due".into())
}

#[cfg(feature = "rtc")]
pub(crate) fn aac_access_unit(bytes: &[u8]) -> Result<(Vec<u8>, &[u8]), String> {
    match adts_unit(bytes) {
        Ok(MpegAudioUnit::Frame { payload, len, config, .. }) if len == bytes.len() => Ok((config.2, &bytes[payload..])),
        _ => Err("Expected one complete AAC ADTS access unit".into()),
    }
}

fn adts_unit(bytes: &[u8]) -> Result<MpegAudioUnit, MseError> {
    const RATES: [u32; 13] = [96_000, 88_200, 64_000, 48_000, 44_100, 32_000, 24_000, 22_050, 16_000, 12_000, 11_025, 8_000, 7_350];
    // Twelve sync bits and layer 0.
    if bytes.first() != Some(&0xFF) || bytes.get(1).is_some_and(|b| b & 0xF6 != 0xF0) { return Err(not_a_frame()); }
    let Some(head) = bytes.get(..7) else { return Ok(MpegAudioUnit::Partial) };
    let payload = if head[1] & 1 != 0 { 7 } else { 9 };
    let len = (usize::from(head[3] & 3) << 11) | (usize::from(head[4]) << 3) | usize::from(head[5] >> 5);
    let (object, rate_index) = ((head[2] >> 6) + 1, (head[2] >> 2) & 0xF);
    let Some(&rate) = RATES.get(usize::from(rate_index)) else { return Err(not_a_frame()) };
    if len < payload { return Err(not_a_frame()); }
    if bytes.len() < len { return Ok(MpegAudioUnit::Partial); }
    // Configuration 0 names the channels inside the stream: take stereo.
    let layout = match ((head[2] & 1) << 2) | (head[3] >> 6) { 0 => 2, layout => layout };
    let asc = vec![(object << 3) | (rate_index >> 1), (rate_index << 7) | (layout << 3)];
    let samples = 1024 * (u32::from(head[6] & 3) + 1);
    let channels = if layout == 7 { 8 } else { layout };
    Ok(MpegAudioUnit::Frame { len, payload, samples, config: (rate, channels, asc) })
}

fn mp3_unit(bytes: &[u8]) -> Result<MpegAudioUnit, MseError> {
    if bytes[0] != 0xFF { return Err(not_a_frame()); }
    let Some(head) = bytes.get(..4) else { return Ok(MpegAudioUnit::Partial) };
    let word = u32::from_be_bytes([head[0], head[1], head[2], head[3]]);
    let header = FrameHeader::parse(word).ok_or_else(not_a_frame)?;
    let len = header.frame_bytes;
    let Some(frame) = bytes.get(..len) else { return Ok(MpegAudioUnit::Partial) };
    // A Xing, Info or VBRI frame is metadata in the shape of a frame.
    let side = 4 + if header.protected { 2 } else { 0 } + header.side_info_bytes();
    if matches!(frame.get(side..side + 4), Some(b"Xing" | b"Info")) || frame.get(36..40) == Some(b"VBRI") {
        return Ok(MpegAudioUnit::Metadata(len));
    }
    let config = (header.sample_rate, header.channels() as u8, Vec::new());
    Ok(MpegAudioUnit::Frame { len, payload: 0, samples: header.samples_per_frame() as u32, config })
}

#[derive(Clone)]
pub(crate) enum BufferFormat {
    Stream { container: ContainerKind, audio_only: bool },
    Chunks(TrackConfig),
}

pub enum SbDemuxer {
    Fmp4(MseMp4Parser), Webm(WebmStreamParser), MpegAudio(MpegAudioParser),
    /// The decoder config supplies the first initialization segment.
    Chunks(Option<TrackConfig>),
}

impl SbDemuxer {
    fn new(format: BufferFormat) -> (Self, bool) {
        match format {
            BufferFormat::Stream { container, audio_only } => (match container {
                ContainerKind::Fmp4 => Self::Fmp4(MseMp4Parser::new()),
                ContainerKind::Webm => Self::Webm(WebmStreamParser::new()),
                ContainerKind::Adts => Self::MpegAudio(MpegAudioParser::new(true)),
                ContainerKind::Mpeg => Self::MpegAudio(MpegAudioParser::new(false)),
            }, audio_only),
            BufferFormat::Chunks(cfg) => {
                let audio = matches!(cfg, TrackConfig::Audio(_));
                (Self::Chunks(Some(cfg)), audio)
            }
        }
    }
    pub fn reset_parser_state(&mut self) {
        match self {
            Self::Fmp4(p) => p.reset_parser_state(),
            Self::Webm(p) => p.reset_parser_state(),
            Self::MpegAudio(p) => p.input.clear(),
            Self::Chunks(_) => {}
        }
    }
    /// MSE "PARSING_MEDIA_SEGMENT", which pins `mode` and `timestampOffset`. The WebM
    /// parser does not say where its clusters end.
    pub fn in_media_segment(&self) -> bool {
        match self { Self::Fmp4(p) => p.in_media_segment(), Self::Webm(_) | Self::Chunks(_) => false, Self::MpegAudio(p) => p.in_frame() }
    }
}

#[derive(Debug)]
pub enum AppendInput { Bytes(Vec<u8>), Chunks(Vec<CodedFrame>) }

#[derive(Debug)]
pub enum PendingSbOp { Append(AppendInput, Reservation), Remove { start_ns: i64, end_ns: i64 } }

pub(crate) struct TrackSnapshot {
    video: Option<(u64, TrackBuffer)>,
    audio: Option<(u64, TrackBuffer)>,
    init_received: bool,
    audio_enabled: bool,
    video_selected: bool,
}

pub struct SourceBufferState {
    pub id: u64,
    pub demuxer: SbDemuxer,
    pub mode: AppendMode,
    pub updating: bool,
    pub timestamp_offset_ns: i64,
    /// Sequence mode: where the next coded frame group is placed.
    group_start_ns: Option<i64>,
    group_end_ns: i64,
    pub append_window_start_ns: i64,
    pub append_window_end_ns: i64,
    pub video_track: Option<(u64, TrackBuffer)>,
    pub audio_track: Option<(u64, TrackBuffer)>,
    pub init_received: bool,
    /// The tracks' languages and whether `audioTracks` / `videoTracks` have them on.
    pub audio_language: String,
    pub video_language: String,
    pub audio_enabled: bool,
    pub video_selected: bool,
    pub max_video_bytes: usize,
    pub max_audio_bytes: usize,
    pub pending_op: Option<PendingSbOp>,
    pub(crate) allocation: Option<Reservation>,
    /// The declared type, which sets the quota before the first init segment.
    audio_only: bool,
    /// The track numbers the current WebM initialization segment declares.
    webm_tracks: Vec<u64>,
}

impl SourceBufferState {
    pub fn new(id: u64, mime_type: String, container: ContainerKind, max_video_bytes: usize, max_audio_bytes: usize) -> Self {
        let format = BufferFormat::Stream { container, audio_only: mime_type.starts_with("audio/") };
        Self::from_format(id, format, max_video_bytes, max_audio_bytes)
    }

    pub(crate) fn from_format(id: u64, format: BufferFormat, max_video_bytes: usize, max_audio_bytes: usize) -> Self {
        let (demuxer, audio_only) = SbDemuxer::new(format);
        let mode = if matches!(demuxer, SbDemuxer::MpegAudio(_)) { AppendMode::Sequence } else { AppendMode::Segments };
        Self {
            id, demuxer, mode, updating: false,
            timestamp_offset_ns: 0, group_start_ns: None, group_end_ns: 0, append_window_start_ns: 0, append_window_end_ns: i64::MAX,
            video_track: None, audio_track: None, init_received: false,
            audio_language: String::new(), video_language: String::new(), audio_enabled: true, video_selected: true, max_video_bytes, max_audio_bytes, pending_op: None, allocation: None,
            audio_only,
            webm_tracks: Vec::new(),
        }
    }

    /// Share the immutable coded-frame index and configurations with the
    /// parser. Its cursor is a snapshot, independent of ongoing playback.
    pub(crate) fn snapshot(&self) -> TrackSnapshot {
        TrackSnapshot {
            video: self.video_track.clone(), audio: self.audio_track.clone(),
            init_received: self.init_received, audio_enabled: self.audio_enabled, video_selected: self.video_selected,
        }
    }

    pub(crate) fn accept(&mut self, tracks: TrackSnapshot, current_ns: i64) {
        for (slot, incoming) in [(&mut self.video_track, tracks.video), (&mut self.audio_track, tracks.audio)] {
            let Some((id, mut next)) = incoming else { *slot = None; continue };
            if let Some((_, old)) = slot.as_mut() {
                let rank = *old.cursor.reclaim();
                next.need_rap = old.need_rap;
                next.active_config_gen = old.active_config_gen;
                if old.frames.is_empty() || matches!(old.need_rap, Some(RandomAccess::Preroll(_)))
                    || (old.need_rap.is_some() && (rank == 0 || old.is_exhausted()))
                {
                    next.reset_cursor(current_ns);
                } else {
                    let at = if rank == 0 { 0 } else { old.resume_in(&next.frames, rank) };
                    next.cursor = DecodeCursor::Page(at);
                    // The decoder may be several groups ahead of the clock.
                    // After a splice, start at the replacement group's key,
                    // never at a predicted picture or an earlier played group.
                    if at < next.frames.len() && !next.frames[at].is_keyframe
                        && (next.frames[at].config_gen != old.active_config_gen || at == 0 || rank == 0
                            || !std::ptr::eq(&old.frames[rank - 1], &next.frames[at - 1]))
                    {
                        let key = next.frames.preceding_key(at);
                        let compatible = next.frames[key].is_keyframe
                            && next.frames[key].config_gen == next.frames[at].config_gen;
                        next.cursor = DecodeCursor::Page(if compatible { key } else { next.frames.next_key(at) });
                        next.need_rap.get_or_insert(RandomAccess::Next);
                    }
                }
            } else {
                next.reset_cursor(current_ns);
            }
            *slot = Some((id, next));
        }
        self.init_received = tracks.init_received;
        self.audio_enabled = tracks.audio_enabled;
        self.video_selected = tracks.video_selected;
    }

    /// MSE `changeType`: the next append must be an initialization segment of the new type.
    pub(crate) fn change_type(&mut self, format: BufferFormat) {
        let window = (self.append_window_start_ns, self.append_window_end_ns);
        self.reset_parser_state();
        (self.append_window_start_ns, self.append_window_end_ns) = window;
        (self.demuxer, self.audio_only) = SbDemuxer::new(format);
        if self.generates_timestamps() { self.set_mode(AppendMode::Sequence); }
    }

    /// MSE "generate timestamps flag": the byte stream has none of its own, so
    /// frames follow on from each other and the mode stays `sequence`.
    pub fn generates_timestamps(&self) -> bool {
        matches!(self.demuxer, SbDemuxer::MpegAudio(_))
    }

    pub fn set_mode(&mut self, mode: AppendMode) {
        self.mode = mode;
        self.group_start_ns = (mode == AppendMode::Sequence).then_some(self.group_end_ns);
    }

    pub fn set_timestamp_offset(&mut self, offset_ns: i64) {
        self.timestamp_offset_ns = offset_ns;
        if self.mode == AppendMode::Sequence { self.group_start_ns = Some(offset_ns); }
    }

    /// Whether this buffer belongs to `activeSourceBuffers`.
    pub fn is_active(&self) -> bool {
        self.init_received && (self.selected_video().is_some() || self.enabled_audio().is_some())
    }

    fn selected_video(&self) -> Option<&TrackBuffer> {
        self.video_track.as_ref().filter(|_| self.video_selected).map(|(_, t)| t)
    }

    fn enabled_audio(&self) -> Option<&TrackBuffer> {
        self.audio_track.as_ref().filter(|_| self.audio_enabled).map(|(_, t)| t)
    }

    /// The most `appendBuffer` accepts before a track exists to hold it.
    pub fn untracked_quota(&self) -> usize {
        if self.audio_only { self.max_audio_bytes } else { self.max_video_bytes }
    }

    pub fn reset_parser_state(&mut self) {
        self.demuxer.reset_parser_state();
        self.append_window_start_ns = 0;
        self.append_window_end_ns = i64::MAX;
        if self.mode == AppendMode::Sequence { self.group_start_ns = Some(self.group_end_ns); }
        self.start_new_group();
    }

    fn start_new_group(&mut self) {
        for (_, track) in self.video_track.iter_mut().chain(self.audio_track.iter_mut()) {
            track.cursor.reclaim();
            // The new input group must start at a keyframe. Buffered pictures
            // still have their references, and a pending seek keeps its target.
            if track.is_exhausted() { track.need_rap.get_or_insert(RandomAccess::Next); }
            track.group_end_ns = None;
            track.last_appended = None;
        }
    }

    /// `SourceBuffer.buffered`: after end of stream the last range extends
    /// to the end of the longest track. A single track needs no copy.
    pub fn buffered_in(&self, ended: bool) -> Cow<'_, [(i64, i64)]> {
        let tracks = self.video_track.iter().chain(&self.audio_track);
        intersect_ranges(tracks.map(|(_, t)| Cow::Borrowed(t.buffered.as_slice())), ended)
    }

    pub fn seek_to(&mut self, target_ns: i64) {
        for (_, track) in self.video_track.iter_mut().chain(&mut self.audio_track) { track.seek_to(target_ns); }
    }

    pub fn remove_range(&mut self, start_ns: i64, end_ns: i64) {
        for (_, track) in self.video_track.iter_mut().chain(&mut self.audio_track) { track.remove_range(start_ns, end_ns); }
    }

    /// Evicts played media so `incoming` bytes fit; `false` when the buffer stays too full.
    pub fn make_room(&mut self, incoming: usize, current_time_ns: i64) -> bool {
        if let Some((_, video)) = &mut self.video_track { return video.evict_for_incoming(incoming, current_time_ns).is_ok(); }
        if let Some((_, audio)) = &mut self.audio_track { return audio.evict_for_incoming(incoming, current_time_ns).is_ok(); }
        incoming <= self.untracked_quota()
    }

    pub(crate) fn chunk_video(&self) -> Option<bool> {
        matches!(self.demuxer, SbDemuxer::Chunks(_)).then_some(!self.audio_only)
    }

    pub(crate) fn append(&mut self, input: AppendInput, current_time_ns: i64) -> Result<(bool, Option<i64>, Option<i64>), MseError> {
        let mut frames = match input {
            AppendInput::Bytes(bytes) => return self.push_chunk(&bytes, current_time_ns),
            AppendInput::Chunks(frames) => frames,
        };
        let SbDemuxer::Chunks(pending) = &mut self.demuxer else { return Err(invalid_media("expected a byte stream")) };
        let init = pending.take();
        let got_init = init.is_some();
        if let Some(config) = init {
            self.check_init_tracks(!self.audio_only, self.audio_only)?;
            self.configure_track(1, config);
            self.init_received = true;
        }
        let track = if self.audio_only { &self.audio_track } else { &self.video_track };
        let Some((_, track)) = track else { return Err(invalid_media("no decoder configuration")) };
        for frame in &mut frames { frame.config_gen = track.current_config_gen; }
        let mut end = None;
        let (mut video, mut audio) = if self.audio_only { (Vec::new(), frames) } else { (frames, Vec::new()) };
        self.flush_track_batches(&mut video, &mut audio, current_time_ns, &mut end)?;
        Ok((got_init, None, end))
    }

    pub fn push_chunk(&mut self, chunk: &[u8], current_time_ns: i64) -> Result<(bool, Option<i64>, Option<i64>), MseError> {
        let (mut got_init, mut init_dur, mut max_end) = (false, None, None);
        match &mut self.demuxer {
            SbDemuxer::Chunks(_) => return Err(invalid_media("expected encoded chunks")),
            SbDemuxer::Fmp4(parser) => {
                let events = parser.push(chunk).map_err(map_mp4_err)?;
                for ev in events {
                    match ev {
                        MseParseEvent::InitSegment(init) => {
                            got_init = true;
                            self.check_init_tracks(
                                init.tracks.iter().any(|t| matches!(&t.codec, MseTrackCodec::Video { codec, .. }
                                    if !matches!(codec, MseVideoCodec::Other(_)))),
                                init.tracks.iter().any(|t| t.codec.is_audio()),
                            )?;
                            self.init_received = true;
                            if let Some(d) = init_duration_ns_mp4(&init) { init_dur = Some(d); }
                            self.apply_mp4_init(init);
                        }
                        MseParseEvent::Sidx { .. } => {}
                        MseParseEvent::Samples(samples) => {
                            let (mut vf, mut af) = (Vec::new(), Vec::new());
                            for s in samples {
                                self.batch_sample(u64::from(s.track_id), &mut vf, &mut af, |config_gen| CodedFrame {
                                    dts_ns: s.dts_ns, pts_ns: s.pts_ns, duration_ns: s.duration_ns,
                                    discard_padding_ns: 0, is_keyframe: s.is_keyframe, config_gen, bytes: s.bytes,
                                });
                            }
                            self.flush_track_batches(&mut vf, &mut af, current_time_ns, &mut max_end)?;
                        }
                    }
                }
            }
            SbDemuxer::Webm(parser) => {
                let events = parser.push(chunk).map_err(map_webm_err)?;
                let (mut vf, mut af) = (Vec::new(), Vec::new());
                for ev in events {
                    match ev {
                        WebmEvent::InitSegment(init) => {
                            self.flush_track_batches(&mut vf, &mut af, current_time_ns, &mut max_end)?;
                            got_init = true;
                            self.check_init_tracks(
                                init.tracks.iter().any(|t| matches!(t.codec, WebmCodec::Vp8 | WebmCodec::Vp9 | WebmCodec::Av1)),
                                init.tracks.iter().any(|t| matches!(t.codec, WebmCodec::Opus | WebmCodec::Vorbis)),
                            )?;
                            self.init_received = true;
                            if let Some(d) = init.duration_ns.filter(|&d| d > 0) { init_dur = Some(d); }
                            self.apply_webm_init(init);
                        }
                        WebmEvent::Packet(pkt) => {
                            if !self.webm_tracks.contains(&pkt.track_number) {
                                return Err(MseError::Malformed("a block names a track the initialization segment does not declare".into()));
                            }
                            self.batch_sample(pkt.track_number, &mut vf, &mut af, |config_gen| CodedFrame {
                                dts_ns: pkt.pts_ns, pts_ns: pkt.pts_ns, duration_ns: pkt.duration_ns,
                                discard_padding_ns: pkt.discard_padding_ns, is_keyframe: pkt.is_keyframe,
                                config_gen, bytes: pkt.bytes,
                            });
                        }
                    }
                }
                self.flush_track_batches(&mut vf, &mut af, current_time_ns, &mut max_end)?;
            }
            SbDemuxer::MpegAudio(parser) => {
                let events = parser.push(chunk)?;
                let (mut af, mut length_ns) = (Vec::new(), 0i64);
                for ev in events {
                    match ev {
                        MpegAudioEvent::Config(cfg) => {
                            self.flush_generated(&mut af, &mut length_ns, current_time_ns, &mut max_end)?;
                            got_init = true;
                            self.check_init_tracks(false, true)?;
                            self.init_received = true;
                            // The stream names no duration: unbounded.
                            init_dur = Some(i64::MAX);
                            self.audio_language = String::new();
                            self.configure_track(1, TrackConfig::Audio(cfg));
                        }
                        MpegAudioEvent::Frame { duration_ns, bytes } => {
                            let config_gen = self.audio_track.as_ref().map_or(1, |(_, t)| t.current_config_gen);
                            af.push(CodedFrame {
                                dts_ns: length_ns, pts_ns: length_ns, duration_ns,
                                discard_padding_ns: 0, is_keyframe: true, config_gen, bytes,
                            });
                            length_ns += duration_ns;
                        }
                    }
                }
                self.flush_generated(&mut af, &mut length_ns, current_time_ns, &mut max_end)?;
            }
        }
        Ok((got_init, init_dur, max_end))
    }

    /// Places frames timed from zero at `timestampOffset`, which then moves past them.
    fn flush_generated(
        &mut self, frames: &mut Vec<CodedFrame>, length_ns: &mut i64,
        current_time_ns: i64, max_end: &mut Option<i64>,
    ) -> Result<(), MseError> {
        if frames.is_empty() { return Ok(()); }
        self.flush_track_batches(&mut Vec::new(), frames, current_time_ns, max_end)?;
        self.timestamp_offset_ns = self.timestamp_offset_ns.saturating_add(std::mem::take(length_ns));
        Ok(())
    }

    /// MSE "initialization segment received": the first one holds something playable, and a
    /// later one the same kinds of track; anything else is an append error.
    fn check_init_tracks(&self, video: bool, audio: bool) -> Result<(), MseError> {
        let fits = if self.init_received {
            (video, audio) == (self.video_track.is_some(), self.audio_track.is_some())
        } else {
            video || audio
        };
        if fits { Ok(()) } else { Err(MseError::Malformed("the initialization segment's tracks do not fit the SourceBuffer".into())) }
    }

    /// Route selected tracks only. Audio samples are always random access
    /// points, regardless of the container's keyframe flag.
    fn batch_sample(
        &self, id: u64, video: &mut Vec<CodedFrame>, audio: &mut Vec<CodedFrame>,
        frame: impl FnOnce(u32) -> CodedFrame,
    ) {
        if let Some((_, track)) = self.video_track.as_ref().filter(|(tid, _)| *tid == id) {
            video.push(frame(track.current_config_gen));
        } else if let Some((_, track)) = self.audio_track.as_ref().filter(|(tid, _)| *tid == id) {
            let mut sample = frame(track.current_config_gen);
            sample.is_keyframe = true;
            audio.push(sample);
        }
    }

    fn flush_track_batches(
        &mut self, vf: &mut Vec<CodedFrame>, af: &mut Vec<CodedFrame>,
        current_time_ns: i64, max_end: &mut Option<i64>,
    ) -> Result<(), MseError> {
        // MSE discontinuity: a frame that steps back, or skips ahead, starts a new group. In
        // sequence mode it follows the last one, in segments mode it keeps its own time.
        if self.group_start_ns.is_none() {
            let jumps = |frames: &[CodedFrame], track: &Option<(u64, TrackBuffer)>| {
                let (Some(first), Some((dts, longest))) = (frames.first(), track.as_ref().and_then(|(_, t)| t.last_appended)) else { return false };
                let next = first.dts_ns.saturating_add(self.timestamp_offset_ns);
                next < dts || (longest > 0 && next.saturating_sub(dts) > longest.saturating_mul(2))
            };
            if jumps(vf, &self.video_track) || jumps(af, &self.audio_track) {
                match self.mode {
                    AppendMode::Sequence => self.group_start_ns = Some(self.group_end_ns),
                    AppendMode::Segments => self.start_new_group(),
                }
            }
        }
        if let Some(start) = self.group_start_ns {
            // Frames ahead of the first random access point are dropped, so
            // they do not place the group.
            if let Some(first) = vf.iter().find(|f| f.is_keyframe).into_iter().chain(af.first()).map(|f| f.pts_ns).min() {
                self.timestamp_offset_ns = start.saturating_sub(first);
                (self.group_start_ns, self.group_end_ns) = (None, start);
                self.start_new_group();
            }
        }
        let (off, ws, we) = (self.timestamp_offset_ns, self.append_window_start_ns, self.append_window_end_ns);
        for (frames, slot) in [(vf, &mut self.video_track), (af, &mut self.audio_track)] {
            if frames.is_empty() { continue; }
            let Some((_, track)) = slot else { continue };
            if let Some(end) = track.append_frames(std::mem::take(frames), off, ws, we, current_time_ns)? {
                *max_end = Some(max_end.map_or(end, |m| m.max(end)));
            }
        }
        if let Some(end) = *max_end { self.group_end_ns = self.group_end_ns.max(end); }
        Ok(())
    }

    fn configure_track(&mut self, tid: u64, cfg: TrackConfig) {
        let (slot, limit) = match &cfg {
            TrackConfig::Video(_) => (&mut self.video_track, self.max_video_bytes),
            TrackConfig::Audio(_) => (&mut self.audio_track, self.max_audio_bytes),
        };
        let (id, track) = slot.get_or_insert_with(|| (tid, TrackBuffer::new(limit)));
        *id = tid;
        // A new decoder configuration has no references from the previous
        // one. Keep the old frames readable, but admit new ones at a key.
        track.group_end_ns = None;
        track.current_config_gen = track.current_config_gen.saturating_add(1);
        Arc::make_mut(&mut track.configs).insert(track.current_config_gen, cfg);
    }

    fn apply_mp4_init(&mut self, init: MseInitSegment) {
        for tr in init.tracks {
            if tr.codec.is_video() { self.video_language = tr.language; } else { self.audio_language = tr.language; }
            let cfg = match tr.codec {
                MseTrackCodec::Video { codec, width, height, color, orientation } => {
                    let Some(video) = mp4_video_config(codec, width, height, color, orientation) else { continue };
                    TrackConfig::Video(video)
                }
                MseTrackCodec::Aac(aac) => TrackConfig::audio(AudioCodecKind::Aac, aac.sample_rate, aac.channels, aac.config),
                MseTrackCodec::Opus(opus) => TrackConfig::opus(opus.channels, opus.pre_skip.into(), opus.output_gain, opus.dops),
                MseTrackCodec::Pcm(pcm) => TrackConfig::audio(AudioCodecKind::Pcm, pcm.rate, pcm.channels as u8, Vec::new()),
                MseTrackCodec::Flac(flac) => TrackConfig::audio(AudioCodecKind::Flac, flac.sample_rate, flac.channels, flac.header),
                MseTrackCodec::Unsupported(_) => continue,
            };
            self.configure_track(u64::from(tr.id), cfg);
        }
    }

    fn apply_webm_init(&mut self, init: WebmInitSegment) {
        // Matroska's default for a track with no Language element.
        (self.audio_language, self.video_language) = ("eng".into(), "eng".into());
        self.webm_tracks = init.tracks.iter().map(|t| t.track_number).collect();
        for tr in init.tracks {
            let cfg = match tr.codec {
                WebmCodec::Vp8 | WebmCodec::Vp9 | WebmCodec::Av1 => {
                    let codec = match tr.codec {
                        WebmCodec::Vp8 => VideoCodecKind::Vp8,
                        WebmCodec::Vp9 => VideoCodecKind::Vp9,
                        _ => VideoCodecKind::Av1,
                    };
                    let (w, h) = (tr.pixel_width.max(2), tr.pixel_height.max(2));
                    let color = tr.color.map_or_else(|| VideoColorSpace::guess(w, h), |c| webm_color_space(c, w, h));
                    let bit_depth = if codec != VideoCodecKind::Vp8 && tr.color.is_some_and(|c| c.bits_per_channel == 10) { 10 } else { 8 };
                    TrackConfig::Video(VideoCodecConfig {
                        codec,
                        width: w, height: h, orientation: VideoOrientation::default(), bit_depth, color,
                        extra_data: if tr.codec == WebmCodec::Av1 {
                            makepad_mp4_index::parse_av1c(&tr.codec_private).map(|av1| av1.config_obus).unwrap_or_default()
                        } else { tr.codec_private }, nal_length_size: 0,
                    })
                }
                WebmCodec::Opus => {
                    let (pre_skip, gain) = parse_opus_head_meta(&tr.codec_private, tr.codec_delay_ns);
                    TrackConfig::opus(tr.channels, pre_skip, gain, tr.codec_private)
                }
                WebmCodec::Vorbis => TrackConfig::audio(
                    AudioCodecKind::Vorbis, tr.sampling_frequency.max(8_000), tr.channels.max(1), tr.codec_private,
                ),
                WebmCodec::Other => continue,
            };
            self.configure_track(tr.track_number, cfg);
        }
    }
}

pub struct MediaSourceState {
    pub id: u64,
    pub ready_state: MediaSourceReadyState,
    pub duration_ns: Option<i64>,
    pub attached_media: Option<NodeId>,
    pub source_buffers: Vec<SourceBufferState>,
    pub max_video_bytes: usize,
    pub max_audio_bytes: usize,
    pub live_seekable_range: Option<(f64, f64)>,
    /// Retains sub-nanosecond precision until a coded frame changes the duration.
    pub script_duration: Option<f64>,
}

pub(crate) struct DecoderFeed {
    pub video: bool,
    pub audio: bool,
    pub buffered_end: Option<i64>,
    pub read_video_until: Option<i64>,
    pub read_audio_until: Option<i64>,
}

impl MediaSourceState {
    pub fn new(id: u64, max_video_bytes: usize, max_audio_bytes: usize) -> Self {
        Self {
            id, ready_state: MediaSourceReadyState::Closed, duration_ns: None, attached_media: None,
            source_buffers: Vec::new(), max_video_bytes, max_audio_bytes, live_seekable_range: None, script_duration: None,
        }
    }

    pub fn all_inits_received(&self) -> bool {
        !self.source_buffers.is_empty() && self.source_buffers.iter().all(|sb| sb.init_received)
    }

    /// Script can set a more precise duration than the decoder clock stores.
    pub(crate) fn duration_secs(&self) -> f64 {
        if let Some(value) = self.script_duration { return value; }
        match self.duration_ns {
            None => f64::NAN,
            Some(i64::MAX) => f64::INFINITY,
            Some(ns) => ns as f64 / 1e9,
        }
    }

    pub(crate) fn set_buffered_duration(&mut self, ns: i64) -> bool {
        let old = self.duration_secs();
        self.duration_ns = Some(ns);
        self.script_duration = None;
        old != self.duration_secs()
    }

    /// W3C MSE §2.4.4 buffered range intersection across all active SourceBuffers.
    pub fn buffered_intersection(&self) -> Vec<(i64, i64)> {
        let ended = self.ready_state == MediaSourceReadyState::Ended;
        intersect_ranges(self.source_buffers.iter().filter(|sb| sb.is_active()).map(|sb| sb.buffered_in(ended)), ended).into_owned()
    }

    /// MSE §2.4.6 duration change: rejects a value below the highest buffered coded frame
    /// presentation timestamp (`InvalidStateError`), otherwise clamps up to `highest_end`.
    /// Returns `Ok(true)` when the duration changed.
    pub fn change_duration(&mut self, seconds: f64) -> Result<bool, ()> {
        if self.duration_secs() == seconds { return Ok(false); }
        let mut highest_pts: Option<i64> = None;
        let mut highest_end = 0;
        for sb in &self.source_buffers {
            for (_, track) in sb.video_track.iter().chain(sb.audio_track.iter()) {
                if let Some(pts) = track.frames.max_pts() {
                    highest_pts = Some(highest_pts.map_or(pts, |p| p.max(pts)));
                }
                highest_end = highest_end.max(track.buffered.last().map_or(0, |&(_, e)| e));
            }
        }
        if highest_pts.is_some_and(|pts| seconds < pts as f64 / 1e9) {
            return Err(());
        }
        if seconds < highest_end as f64 / 1e9 {
            return Ok(self.set_buffered_duration(highest_end));
        }
        // Keep huge finite numbers below the unbounded sentinel.
        self.duration_ns = Some(if seconds.is_infinite() { i64::MAX } else { ((seconds * 1e9).round() as i64).min(i64::MAX - 1) });
        self.script_duration = Some(seconds);
        Ok(true)
    }

    /// The highest end of any track buffer's ranges, which may lie past what every
    /// track covers.
    pub fn highest_buffered_end_ns(&self) -> Option<i64> {
        self.source_buffers.iter()
            .flat_map(|sb| sb.video_track.iter().chain(sb.audio_track.iter()))
            .filter_map(|(_, track)| track.buffered.last().map(|&(_, e)| e))
            .max()
    }

    /// Where the shortest buffered video ends, which audio may outlast.
    pub fn video_end_ns(&self) -> Option<i64> {
        self.source_buffers.iter().filter_map(SourceBufferState::selected_video)
            .filter_map(|track| track.buffered.last().map(|&(_, e)| e))
            .min()
    }

    pub fn seek_all(&mut self, target_ns: i64) {
        for sb in &mut self.source_buffers { sb.seek_to(target_ns); }
    }

    /// A range can cover the target even though its leading keyframe
    /// has not arrived. Append retries the cursor lookup when data changes.
    pub fn awaiting_seek_keyframe(&self) -> bool {
        self.source_buffers.iter().filter_map(SourceBufferState::selected_video).any(|track| {
            matches!(track.need_rap, Some(RandomAccess::Preroll(_))) && track.is_exhausted()
        })
    }

    pub fn has_video(&self) -> bool { self.source_buffers.iter().any(|sb| sb.selected_video().is_some()) }
    pub fn has_audio(&self) -> bool { self.source_buffers.iter().any(|sb| sb.enabled_audio().is_some()) }

    /// The size the current video track is shown at.
    pub fn video_dimensions(&self) -> Option<(u32, u32)> {
        for vt in self.source_buffers.iter().filter_map(SourceBufferState::selected_video) {
            if let Some(TrackConfig::Video(cfg)) = vt.configs.get(&vt.current_config_gen) {
                return Some(cfg.orientation.display_size(cfg.width, cfg.height));
            }
        }
        None
    }

    /// Feed compressed video/audio packets from this MediaSource into `session`, handling
    /// ABR config switches, H.264/HEVC Annex-B conversion, and EOS signaling.
    pub fn feed_decoder(
        &mut self,
        session: &mut dyn MediaDecoderSession,
        feed: DecoderFeed,
        video_eos_sent: &mut bool,
        audio_eos_sent: &mut bool,
    ) -> Result<(), String> {
        let (mut all_v_done, mut all_a_done) = (true, true);
        // Keep arbitration between multiple tracks of the same kind on the page.
        let video_end = feed.read_video_until.filter(|_| self.source_buffers.iter().filter_map(SourceBufferState::selected_video).count() == 1);
        let audio_end = feed.read_audio_until.filter(|_| self.source_buffers.iter().filter_map(SourceBufferState::enabled_audio).count() == 1);
        for sb in &mut self.source_buffers {
            if let Some((_, vt)) = &mut sb.video_track {
                let end = video_end.filter(|_| sb.video_selected);
                let reading = vt.decoder_reading(end);
                // A reordered reference may be ahead of the audio range. It
                // still belongs to the same contiguous video range. Crossing
                // into a later fragment would park that picture ahead of any
                // gap fill, blocking presentation after a backward seek.
                let video_limit = feed.buffered_end.map(|until| {
                    vt.buffered.iter().find(|&&(s, e)| s < until && until <= e).map_or(until, |&(_, e)| e)
                });
                while !reading && sb.video_selected && feed.video && session.wants_video_input() {
                    let Some((frame, cfg, changed)) = vt.pop_before(video_limit) else { break };
                    let video = if let Some(TrackConfig::Video(vc)) = cfg {
                        if changed { session.configure_video(vc.clone(), frame.config_gen).map_err(|e| e.to_string())?; }
                        Some(vc)
                    } else { None };
                    session.push_video(coded_frame_to_video_packet(frame, video)).map_err(|e| e.to_string())?;
                    // A reopened stream ends again after its new pictures.
                    *video_eos_sent = false;
                }
                if !reading && !*video_eos_sent { vt.read_ahead(session, end)?; }
                all_v_done &= !sb.video_selected || vt.is_exhausted();
            }
            if let Some((_, at)) = &mut sb.audio_track {
                let end = audio_end.filter(|_| sb.audio_enabled);
                let reading = at.decoder_reading(end);
                while !reading && sb.audio_enabled && feed.audio && session.wants_audio_input() {
                    // The mixer plays consecutive samples, even if their PTS jump.
                    // Leave a disjoint range in the source until it can play.
                    let Some((frame, cfg, changed)) = at.pop_before(feed.buffered_end) else { break };
                    if let (true, Some(TrackConfig::Audio(ac))) = (changed, cfg) {
                        session.configure_audio(ac.clone(), frame.config_gen).map_err(|e| e.to_string())?;
                    }
                    session.push_audio(coded_frame_to_audio_packet(frame, cfg)).map_err(|e| e.to_string())?;
                    *audio_eos_sent = false;
                }
                if !reading && !*audio_eos_sent { at.read_ahead(session, end)?; }
                all_a_done &= !sb.audio_enabled || at.is_exhausted();
            }
        }
        if self.ready_state == MediaSourceReadyState::Ended {
            if self.has_video() && all_v_done && !*video_eos_sent {
                session.end_video_input();
                *video_eos_sent = true;
            }
            if self.has_audio() && all_a_done && !*audio_eos_sent {
                session.end_audio_input();
                *audio_eos_sent = true;
            }
        }
        Ok(())
    }
}

/// Intersect sorted, disjoint ranges. At end of stream each pair of final
/// intervals reaches the later end. That end is carried into the next merge.
fn intersect_ranges<'a>(
    mut lists: impl Iterator<Item = Cow<'a, [(i64, i64)]>>,
    ended: bool,
) -> Cow<'a, [(i64, i64)]> {
    let Some(mut acc) = lists.next() else { return Cow::Borrowed(&[]) };
    for other in lists {
        let (Some(a), Some(b)) = (acc.last(), other.last()) else { return Cow::Borrowed(&[]) };
        let last = a.1.max(b.1);
        let mut next = Vec::new();
        let (mut i, mut j) = (0, 0);
        while i < acc.len() && j < other.len() {
            let (start_a, mut end_a) = acc[i];
            let (start_b, mut end_b) = other[j];
            if ended && i + 1 == acc.len() { end_a = last; }
            if ended && j + 1 == other.len() { end_b = last; }
            let (lo, hi) = (start_a.max(start_b), end_a.min(end_b));
            if lo < hi { next.push((lo, hi)); }
            if end_a < end_b { i += 1; } else { j += 1; }
        }
        acc = Cow::Owned(next);
    }
    acc
}

/// Keep the temporal delimiter first. An in-band sequence header takes
/// precedence over the sequence header from the initialization segment.
pub(crate) fn av1_key_unit(packet: &[u8], config: &[u8]) -> Vec<u8> {
    let mut at = 0;
    let mut prefix = 0;
    while let Some(&head) = packet.get(at) {
        let kind = (head >> 3) & 15;
        if kind == 1 { return packet.to_vec(); }
        if head & 2 == 0 { break; }
        at += 1 + usize::from(head & 4 != 0);
        let mut size = 0u64;
        for shift in (0..56).step_by(7) {
            let Some(&b) = packet.get(at) else { return packet.to_vec() };
            at += 1;
            size |= u64::from(b & 127) << shift;
            if b & 128 == 0 { break; }
        }
        let Some(next) = (at as u64).checked_add(size).filter(|&n| n <= packet.len() as u64) else { return packet.to_vec() };
        at = next as usize;
        if kind == 2 { prefix = at; }
    }
    [&packet[..prefix], config, &packet[prefix..]].concat()
}

pub fn coded_frame_to_video_packet(frame: &CodedFrame, cfg: Option<&VideoCodecConfig>) -> EncodedVideoPacket {
    let bytes = if let Some(c) = cfg {
        if matches!(c.codec, VideoCodecKind::H264 | VideoCodecKind::Hevc) && c.nal_length_size > 0 {
            let mut out = Vec::new();
            if frame.is_keyframe && !c.extra_data.is_empty() { out.extend_from_slice(&c.extra_data); }
            if makepad_mp4_index::sample_to_annex_b(&frame.bytes, c.nal_length_size, &mut out).is_err() {
                out.extend_from_slice(&frame.bytes);
            }
            out
        } else if c.codec == VideoCodecKind::Av1 && frame.is_keyframe && !c.extra_data.is_empty() {
            av1_key_unit(&frame.bytes, &c.extra_data)
        } else {
            frame.bytes.clone()
        }
    } else {
        frame.bytes.clone()
    };
    EncodedVideoPacket {
        pts_ns: frame.pts_ns, dts_ns: frame.dts_ns, duration_ns: frame.duration_ns,
        is_keyframe: frame.is_keyframe, config_gen: frame.config_gen, bytes,
    }
}

pub(crate) fn opus_packet_duration_ns(bytes: &[u8]) -> Option<i64> {
    makepad_opus::packet::duration(bytes).ok().map(|samples| i64::from(samples) * NS_PER_SEC / 48_000)
}

fn coded_frame_to_audio_packet(frame: &CodedFrame, cfg: Option<&TrackConfig>) -> EncodedAudioPacket {
    // WebM can omit both BlockDuration and DefaultDuration. Give the decoder
    // the Opus packet's duration for input credit without changing MSE ranges.
    let duration_ns = if frame.duration_ns == 0 && matches!(cfg, Some(TrackConfig::Audio(c)) if c.codec == AudioCodecKind::Opus) {
        opus_packet_duration_ns(&frame.bytes).unwrap_or(0)
    } else { frame.duration_ns };
    EncodedAudioPacket {
        pts_ns: frame.pts_ns, duration_ns,
        discard_padding_ns: frame.discard_padding_ns, config_gen: frame.config_gen, bytes: frame.bytes.clone(),
    }
}

/// Whether a file holds bare ADTS frames, maybe after an ID3 tag. MPEG audio shares their first
/// sync bits but never has layer 0.
fn is_adts(bytes: &[u8]) -> bool {
    let tag = match bytes {
        [b'I', b'D', b'3', _, _, flags, size @ ..] if size.len() >= 4 => {
            let size = size[..4].iter().fold(0usize, |size, &b| (size << 7) | usize::from(b & 0x7F));
            10 + size + if flags & 0x10 != 0 { 10 } else { 0 }
        }
        _ => 0,
    };
    matches!(bytes.get(tag..), Some([0xFF, b, ..]) if b & 0xF6 == 0xF0)
}

fn invalid_media(reason: &str) -> MseError {
    MseError::Malformed(reason.into())
}

fn media_ns(ticks: i128, scale: u32) -> Result<i64, MseError> {
    let v = (ticks * i128::from(NS_PER_SEC)).checked_div(i128::from(scale));
    v.and_then(|n| i64::try_from(n).ok()).ok_or_else(|| invalid_media("invalid media time"))
}

/// A sample stays in decode order. Its lifetime comes from the presentation
/// timeline. The next decode-order PTS can go backwards with B-frames.
struct SampleExtent {
    offset: u64,
    size: u32,
    dts: i64,
    pts: i64,
    duration: i64,
    sync: bool,
}

struct IndexedTrack {
    video: bool,
    samples: Vec<SampleExtent>,
    access: Vec<(i64, usize)>,
    cursor: usize,
    partial: Vec<u8>,
}

impl IndexedTrack {
    fn new(track: makepad_mp4_index::Track, shift: i64, size: u64) -> Result<Self, MseError> {
        let video = &track.handler == b"vide";
        let ns = |t| media_ns(t, track.timescale);
        let mut ticks = 0i128;
        let mut samples = Vec::with_capacity(track.samples.len());
        let mut first = i64::MAX;
        for s in track.samples {
            if s.size == 0 || s.offset.checked_add(u64::from(s.size)).is_none_or(|end| end > size) {
                return Err(invalid_media("MP4 sample extends beyond the resource"));
            }
            let dts = ns(ticks)?;
            let pts = ns(ticks + i128::from(s.cts))?;
            first = first.min(pts);
            ticks += i128::from(s.duration);
            samples.push(SampleExtent {
                offset: s.offset, size: s.size, dts, pts,
                duration: (ns(ticks)? - dts).max(1), sync: !video || s.sync,
            });
        }
        // An edit list maps media time into movie time, including empty
        // edits and AAC priming. With no edit, start at the first composition.
        let shift = if track.edits.is_empty() { first.saturating_neg() } else { shift };
        if video && samples.iter().any(|s| s.pts != s.dts) {
            // Variable frame rate streams may reorder samples with different
            // stts durations. Measure those intervals in presentation order.
            let mut order: Vec<_> = (0..samples.len()).collect();
            order.sort_unstable_by_key(|&i| (samples[i].pts, i));
            for pair in order.windows(2) {
                let delta = samples[pair[1]].pts.saturating_sub(samples[pair[0]].pts);
                if delta > 0 { samples[pair[0]].duration = delta; }
            }
            if let Some(&last) = order.last() {
                // The last presentation need not be the last decode. Preserve
                // the stts timeline length when assigning its remaining time.
                let tail = ns(ticks)?.saturating_sub(samples[last].pts.saturating_sub(first));
                if tail > 0 { samples[last].duration = tail; }
            }
        }
        let mut access = Vec::new();
        for (i, sample) in samples.iter_mut().enumerate() {
            sample.dts = sample.dts.saturating_add(shift);
            sample.pts = sample.pts.saturating_add(shift);
            if sample.sync {
                access.push((sample.pts, i));
            } else if let Some((start, _)) = access.last_mut() {
                *start = (*start).min(sample.pts);
            }
        }
        if access.is_empty() { return Err(invalid_media("MP4 has no random access sample")); }
        access.sort_unstable();
        Ok(Self { video, samples, access, cursor: 0, partial: Vec::new() })
    }

    fn access_at(&self, time: i64) -> (i64, usize) {
        let at = self.access.partition_point(|&(pts, _)| pts <= time).saturating_sub(1);
        self.access[at]
    }

    fn seek(&mut self, time: i64) {
        self.cursor = self.access_at(time).1;
        self.partial.clear();
    }

    fn next(&self) -> Option<(i64, u64)> {
        let sample = self.samples.get(self.cursor)?;
        Some((sample.dts, sample.offset + self.partial.len() as u64))
    }

    fn append_ranges(tracks: &mut [Self], sb: &mut SourceBufferState, time: i64, ranges: &[(u64, &[u8])]) -> Result<(), MseError> {
        let keep = time.saturating_sub(EVICT_BEHIND_KEEP_NS);
        // Keep audio covering the earliest retained GOP. Trimming to a later
        // audio packet would force a sparse seek to reload both tracks.
        let video_keep = tracks.iter().find(|t| t.video).map_or(keep, |t| t.access_at(keep).0.min(keep));
        let audio_keep = sb.video_track.as_ref().and_then(|(_, track)| {
            let at = track.buffered.partition_point(|&(_, end)| end <= keep);
            track.buffered.get(at)
        }).map_or(keep, |&(start, _)| video_keep.max(start).min(keep));
        for track in tracks {
            let cutoff = if track.video { video_keep } else { track.access_at(audio_keep).0.min(audio_keep) };
            for &(offset, bytes) in ranges {
                track.append(offset, bytes, sb, time, cutoff)?;
            }
        }
        Ok(())
    }

    fn append(&mut self, offset: u64, bytes: &[u8], sb: &mut SourceBufferState, time: i64, cutoff: i64) -> Result<(), MseError> {
        let track = if self.video { &mut sb.video_track } else { &mut sb.audio_track };
        let Some((_, track)) = track else { return Err(invalid_media("missing MP4 track")); };
        let mut frames = Vec::new();
        let mut total = 0usize;
        while let Some((_, next)) = self.next() {
            let Some(start) = next.checked_sub(offset).and_then(|n| usize::try_from(n).ok()) else { break };
            if start >= bytes.len() { break; }
            let s = &self.samples[self.cursor];
            if total.saturating_add(s.size as usize) > track.max_bytes {
                return Err(MseError::QuotaExceeded);
            }
            let n = (s.size as usize - self.partial.len()).min(bytes.len() - start);
            self.partial.extend_from_slice(&bytes[start..start + n]);
            if self.partial.len() < s.size as usize { break; }
            total += self.partial.len();
            frames.push(CodedFrame {
                pts_ns: s.pts, dts_ns: s.dts, duration_ns: s.duration, discard_padding_ns: 0,
                is_keyframe: s.sync, config_gen: track.current_config_gen,
                bytes: std::mem::take(&mut self.partial),
            });
            self.cursor += 1;
        }
        if !frames.is_empty() {
            if track.buffered.first().is_some_and(|&(start, _)| start < cutoff) {
                track.remove_range(i64::MIN, cutoff);
            }
            track.append_frames(frames, 0, i64::MIN, i64::MAX, time)?;
        }
        Ok(())
    }
}

/// A range load has one outstanding read. Only a split box, frame, or
/// packet survives the read, along with the MP4 seek table and coded data.
#[derive(Default)]
pub(crate) struct ProgressiveReader {
    state: ProgressiveState,
    next: u64,
    pending: Vec<u8>,
    prefix: Vec<u8>,
}

#[derive(Default)]
enum ProgressiveState {
    #[default]
    Sniff,
    Boxes,
    Indexed(Vec<IndexedTrack>),
    // Audio without a table records frame-aligned cursors as it plays.
    Sequential { audio_offsets: Vec<(i64, u64)> },
    Audio(ProgressiveAudio),
}

impl ProgressiveReader {
    /// Short reads for probing and sparse seeks. Larger reads amortize the
    /// HTTP round trip during sustained playback. Backpressure is in time.
    pub(crate) fn request(&self, ms: Option<&MediaSourceState>, time: i64, paused: bool) -> Option<std::ops::Range<u64>> {
        if let Some(ms) = ms {
            if ms.ready_state == MediaSourceReadyState::Ended { return None; }
            let lead = if paused { 250_000_000 } else { 2 * NS_PER_SEC };
            // A progressive stream owns one SourceBuffer. Query each cached
            // range directly so idle playback allocates nothing per tick.
            if ms.source_buffers.first().is_some_and(|sb| sb.init_received &&
                sb.video_track.iter().chain(sb.audio_track.iter()).all(|(_, t)| {
                    let at = t.buffered.partition_point(|&(_, end)| end < time.saturating_add(lead));
                    t.buffered.get(at).is_some_and(|&(start, _)| start <= time.saturating_add(BUFFER_START_TOLERANCE_NS))
                })) { return None; }
        }
        let block = if paused || matches!(self.state, ProgressiveState::Sniff | ProgressiveState::Boxes) {
            64 * 1024
        } else {
            256 * 1024
        };
        Some(self.next..self.next.saturating_add(block))
    }

    /// Discard the old compressed window on a sparse seek. The player
    /// flushes the decoder once on its next turn, after coalescing seeks.
    pub(crate) fn seek(&mut self, ms: &mut MediaSourceState, time: i64) {
        self.next = match &mut self.state {
            ProgressiveState::Indexed(tracks) => {
                for track in tracks.iter_mut() { track.seek(time); }
                tracks.iter().filter_map(IndexedTrack::next).min().unwrap().1
            }
            ProgressiveState::Audio(audio) => {
                let Some(offset) = audio.seek(time) else { return };
                offset
            }
            ProgressiveState::Sequential { audio_offsets } => {
                let Some(sb) = ms.source_buffers.first_mut() else { return };
                let SbDemuxer::MpegAudio(parser) = &mut sb.demuxer else { return };
                let at = audio_offsets.partition_point(|&(pts, _)| pts <= time);
                let (pts, offset) = if at > 0 { audio_offsets[at - 1] } else { (0, 0) };
                if time >= sb.timestamp_offset_ns && pts <= sb.timestamp_offset_ns { return; }
                parser.input.clear();
                parser.config = None;
                sb.set_timestamp_offset(pts);
                offset
            }
            _ => return,
        };
        self.pending.clear();
        let sb = &mut ms.source_buffers[0];
        sb.remove_range(i64::MIN, i64::MAX);
        sb.start_new_group();
        ms.ready_state = MediaSourceReadyState::Open;
    }

    fn index(&mut self, ms: &mut MediaSourceState, moov: &[u8], header: usize, size: u64) -> Result<(), MseError> {
        let mut sb = SourceBufferState::new(1, "video/mp4".into(), ContainerKind::Fmp4, ms.max_video_bytes, ms.max_audio_bytes);
        let (_, duration, _) = sb.push_chunk(moov, 0)?;
        ms.duration_ns = duration;
        match makepad_mp4_index::tracks(&moov[header..]) {
            Err(Mp4Error::Fragmented) => self.state = ProgressiveState::Sequential { audio_offsets: Vec::new() },
            Err(e) => return Err(map_mp4_err(e)),
            Ok(tables) => {
                let SbDemuxer::Fmp4(parser) = &sb.demuxer else { unreachable!() };
                let init = parser.init_segment().ok_or_else(|| invalid_media("missing MP4 initialization"))?;
                let mut tracks = Vec::new();
                let mut end = 0;
                for (table, info) in tables.into_iter().zip(&init.tracks) {
                    let id = u64::from(info.id);
                    if !sb.audio_track.as_ref().is_some_and(|t| t.0 == id) &&
                        !sb.video_track.as_ref().is_some_and(|t| t.0 == id) { continue; }
                    let track = IndexedTrack::new(table, info.edit_shift_ns, size)?;
                    for s in &track.samples { end = end.max(s.pts.saturating_add(s.duration)); }
                    tracks.push(track);
                }
                if tracks.is_empty() { return Err(invalid_media("no playable MP4 tracks")); }
                ms.duration_ns = duration.or(Some(end));
                self.state = ProgressiveState::Indexed(tracks);
            }
        }
        ms.source_buffers.push(sb);
        Ok(())
    }

    pub(crate) fn push(&mut self, ms: &mut MediaSourceState, offset: u64, bytes: &[u8], size: u64, time: i64) -> Result<(), MseError> {
        if offset != self.next { return Ok(()); } // a seek overtook the outstanding read
        self.next = offset.checked_add(bytes.len() as u64).filter(|&v| v <= size)
            .ok_or_else(|| invalid_media("invalid media extent"))?;
        let eof = self.next == size;
        ms.ready_state = MediaSourceReadyState::Open;
        if let ProgressiveState::Indexed(tracks) = &mut self.state {
            IndexedTrack::append_ranges(tracks, &mut ms.source_buffers[0], time, &[(offset, bytes)])?;
            return self.advance_index(ms);
        }
        let incoming = if self.pending.is_empty() {
            std::borrow::Cow::Borrowed(bytes)
        } else {
            self.pending.extend_from_slice(bytes);
            std::borrow::Cow::Owned(std::mem::take(&mut self.pending))
        };
        let base = self.next - incoming.len() as u64;
        let mut data = incoming.as_ref();
        if matches!(self.state, ProgressiveState::Sniff) {
            if data.len() < 12 && !eof { self.pending = incoming.into_owned(); return Ok(()); }
            if data.get(4..8) == Some(b"ftyp") {
                self.state = ProgressiveState::Boxes;
            } else {
                let (mime, kind) = if data.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
                    ("video/webm", ContainerKind::Webm)
                } else if is_adts(data) {
                    ("audio/aac", ContainerKind::Adts)
                } else if data.starts_with(b"ID3") || matches!(data, [0xff, b, ..] if *b & 0xe0 == 0xe0) {
                    ("audio/mpeg", ContainerKind::Mpeg)
                } else if data.starts_with(b"fLaC") {
                    ("audio/flac", ContainerKind::Fmp4)
                } else if data.starts_with(b"OggS") {
                    ("audio/ogg", ContainerKind::Fmp4)
                } else if data.starts_with(b"RIFF") && data.get(8..12) == Some(b"WAVE") {
                    ("audio/wav", ContainerKind::Fmp4)
                } else {
                    return Err(invalid_media("unrecognized progressive media container"));
                };
                if kind == ContainerKind::Mpeg {
                    ms.duration_ns = makepad_audio_decode::probe_ends(data, &[], size).ok()
                        .and_then(|(_, d)| d).map(|d| (d * 1e9).round() as i64);
                }
                self.state = if kind == ContainerKind::Fmp4 {
                    ProgressiveState::Audio(ProgressiveAudio::default())
                } else { ProgressiveState::Sequential { audio_offsets: Vec::new() } };
                ms.source_buffers.push(SourceBufferState::new(1, mime.into(), kind, ms.max_video_bytes, ms.max_audio_bytes));
            }
        }
        while matches!(self.state, ProgressiveState::Boxes) {
            let at = self.next - data.len() as u64;
            if data.len() < 8 || (data.starts_with(&1u32.to_be_bytes()) && data.len() < 16) {
                if eof { return Err(invalid_media("missing MP4 movie box")); }
                self.pending.extend_from_slice(data);
                return Ok(());
            }
            let header = makepad_mp4_index::parse_box_header(data, at).map_err(map_mp4_err)?;
            let len = header.size.unwrap_or(size - at);
            if len > size - at { return Err(invalid_media("truncated MP4 box")); }
            if &header.kind == b"moov" {
                if len > makepad_mp4_index::MAX_MOOV_BYTES { return Err(MseError::QuotaExceeded); }
                if len > data.len() as u64 {
                    self.pending = if base == at { incoming.into_owned() } else { data.to_vec() };
                    return Ok(());
                }
                self.index(ms, &data[..len as usize], header.header_len as usize, size)?;
                data = &data[len as usize..];
            } else if len <= data.len() as u64 {
                data = &data[len as usize..];
            } else {
                // In a tail-indexed MP4, skip the mdat payload. Keep only
                // the already fetched leading samples to start playback.
                self.next = at + len;
                if self.next >= size { return Err(invalid_media("missing MP4 movie box")); }
                if base == 0 && &header.kind == b"mdat" { self.prefix = incoming.into_owned(); }
                return Ok(());
            }
        }
        let sb = &mut ms.source_buffers[0];
        match &mut self.state {
            ProgressiveState::Indexed(tracks) => {
                let prefix = std::mem::take(&mut self.prefix);
                IndexedTrack::append_ranges(tracks, sb, time, &[(0, &prefix), (base, &incoming)])?;
                return self.advance_index(ms);
            }
            ProgressiveState::Sequential { audio_offsets } => {
                let (_, duration, _) = sb.push_chunk(data, time)?;
                if duration != Some(i64::MAX) { ms.duration_ns = ms.duration_ns.or(duration); }
                if let SbDemuxer::MpegAudio(parser) = &sb.demuxer {
                    if parser.input.len() > ms.max_audio_bytes { return Err(MseError::QuotaExceeded); }
                    let pts = sb.timestamp_offset_ns;
                    if audio_offsets.last().is_none_or(|&(prev, _)| pts.saturating_sub(prev) >= NS_PER_SEC) {
                        audio_offsets.push((pts, self.next - parser.input.len() as u64));
                    }
                }
            }
            ProgressiveState::Audio(audio) => {
                let consumed = audio.push(data, sb, time, size, self.next, &mut ms.duration_ns)?;
                self.pending.extend_from_slice(&data[consumed..]);
                if self.pending.len() > ms.max_audio_bytes { return Err(MseError::QuotaExceeded); }
            }
            _ => unreachable!(),
        }
        if sb.generates_timestamps() || matches!(self.state, ProgressiveState::Audio(_)) {
            let keep = time.saturating_sub(EVICT_BEHIND_KEEP_NS);
            if let Some((_, track)) = &mut sb.audio_track {
                if track.buffered.first().is_some_and(|&(start, _)| start < keep) {
                    track.remove_range(i64::MIN, keep);
                }
            }
        }
        if eof {
            if !sb.init_received || sb.buffered_in(false).is_empty() || !self.pending.is_empty() {
                return Err(invalid_media("incomplete media stream"));
            }
            if ms.duration_ns.is_none_or(|d| d == i64::MAX) || sb.generates_timestamps() {
                ms.duration_ns = ms.highest_buffered_end_ns();
            }
            ms.ready_state = MediaSourceReadyState::Ended;
        } else if sb.init_received && ms.duration_ns.is_none() {
            ms.duration_ns = Some(i64::MAX);
        }
        Ok(())
    }

    fn advance_index(&mut self, ms: &mut MediaSourceState) -> Result<(), MseError> {
        let ProgressiveState::Indexed(tracks) = &self.state else { unreachable!() };
        match tracks.iter().filter_map(IndexedTrack::next).min() {
            Some((_, offset)) => self.next = offset,
            None if ms.buffered_intersection().is_empty() => return Err(invalid_media("no overlapping MP4 samples")),
            None => ms.ready_state = MediaSourceReadyState::Ended,
        }
        Ok(())
    }
}

pub fn build_progressive_ms(bytes: &[u8], max_v: usize, max_a: usize) -> Result<MediaSourceState, MseError> {
    let mut ms = MediaSourceState::new(0, max_v, max_a);
    ProgressiveReader::default().push(&mut ms, 0, bytes, bytes.len() as u64, 0)?;
    if ms.ready_state != MediaSourceReadyState::Ended { return Err(invalid_media("incomplete progressive media")); }
    Ok(ms)
}

/// A progressive audio demuxer emits complete codec packets. Time is
/// accumulated in source samples to avoid rounding drift between reads.
#[derive(Default)]
struct ProgressiveAudio {
    samples: u64,
    format: Option<AudioFormatState>,
}

enum AudioFormatState {
    Flac {
        info: makepad_audio_decode::flac::metadata::StreamInfo,
        first: u64,
        seektable: Vec<makepad_audio_decode::flac::metadata::SeekPoint>,
    },
    Wave { rate: u32, align: usize, first: u64, length: u64 },
    Ogg(OggStream),
}

impl ProgressiveAudio {
    fn seek(&mut self, time: i64) -> Option<u64> {
        let sample = |rate: u32| (i128::from(time.max(0)) * i128::from(rate) / i128::from(NS_PER_SEC)) as u64;
        match self.format.as_mut()? {
            AudioFormatState::Wave { rate, align, first, length } => {
                self.samples = sample(*rate).min((*length / *align as u64).checked_sub(1)?);
                Some(*first + self.samples * *align as u64)
            }
            AudioFormatState::Flac { info, first, seektable } => {
                let target = sample(info.sample_rate);
                let at = seektable.partition_point(|p| p.sample <= target);
                let (samples, offset) = if at > 0 {
                    (seektable[at - 1].sample, seektable[at - 1].offset)
                } else if target < self.samples {
                    (0, 0)
                } else { return None };
                self.samples = samples;
                Some(*first + offset)
            }
            AudioFormatState::Ogg(ogg) => {
                let target = sample(ogg.rate).saturating_add(ogg.pre_skip.into());
                let at = ogg.pages.partition_point(|&(granule, _)| granule <= target);
                let &(granule, offset) = ogg.pages.get(at.checked_sub(1)?)?;
                if target >= ogg.granule && granule <= ogg.granule { return None; }
                ogg.granule = granule;
                ogg.sequence = None;
                ogg.partial.clear();
                Some(offset)
            }
        }
    }

    fn push(&mut self, data: &[u8], sb: &mut SourceBufferState, time: i64, size: u64,
        end: u64, duration: &mut Option<i64>) -> Result<usize, MseError> {
        use makepad_audio_decode::flac::{frame, metadata};
        let eof = end == size;
        let mut at = 0;
        if self.format.is_none() {
            if data.starts_with(b"fLaC") {
                let meta = match metadata::parse_metadata(data, 8) {
                    Ok(meta) => meta,
                    Err(makepad_audio_decode::AudioError::Truncated) if !eof => return Ok(0),
                    Err(e) => return Err(invalid_media(&e.to_string())),
                };
                at = meta.first_frame;
                let info = meta.info;
                if info.total_samples > 0 { *duration = Some(media_ns(info.total_samples.into(), info.sample_rate)?); }
                // The decoder only needs STREAMINFO. Do not retain tags or pictures.
                let mut header = data[..42].to_vec();
                header[4] |= 0x80;
                sb.configure_track(1, TrackConfig::audio(AudioCodecKind::Flac, info.sample_rate, info.channels, header));
                let mut seektable = meta.seektable;
                seektable.retain(|p| p.sample != u64::MAX && p.offset < size - at as u64
                    && (info.total_samples == 0 || p.sample < info.total_samples));
                self.format = Some(AudioFormatState::Flac { info, first: at as u64, seektable });
            } else if data.starts_with(b"RIFF") {
                let mut fmt: &[u8] = &[];
                at = 12;
                loop {
                    let Some(header) = data.get(at..at + 8) else { return Ok(0) };
                    let len = u32::from_le_bytes(header[4..8].try_into().unwrap());
                    at += 8;
                    if &header[..4] == b"data" {
                        if fmt.len() < 16 { return Err(invalid_media("missing WAV format")); }
                        let rate = u32::from_le_bytes(fmt[4..8].try_into().unwrap());
                        let channels = u16::from_le_bytes(fmt[2..4].try_into().unwrap());
                        let align = u16::from_le_bytes(fmt[12..14].try_into().unwrap());
                        let bits = u16::from_le_bytes(fmt[14..16].try_into().unwrap());
                        let encoding = match u16::from_le_bytes([fmt[0], fmt[1]]) {
                            0xfffe if fmt.len() >= 26 => u16::from_le_bytes([fmt[24], fmt[25]]),
                            encoding => encoding,
                        };
                        if !(1..=8).contains(&channels) || !(1..=384_000).contains(&rate)
                            || !matches!((encoding, bits), (1, 8 | 16 | 24 | 32) | (3, 32 | 64))
                            || align != channels * (bits / 8)
                        { return Err(invalid_media("invalid WAV format")); }
                        let remaining = u64::from(len).min(size.saturating_sub(at as u64));
                        *duration = Some(media_ns(i128::from(remaining / u64::from(align)), rate)?);
                        let extra_data = fmt[..fmt.len().min(40)].to_vec();
                        sb.configure_track(1, TrackConfig::audio(AudioCodecKind::Pcm, rate, channels as u8, extra_data));
                        self.format = Some(AudioFormatState::Wave { rate, align: align.into(), first: at as u64, length: remaining });
                        break;
                    }
                    let Some(body) = data[at..].get(..len as usize) else { return Ok(0) };
                    if &header[..4] == b"fmt " { fmt = body; }
                    at = at.saturating_add(body.len() + (body.len() & 1));
                    if at > data.len() { return Ok(0); }
                }
            } else {
                self.format = Some(AudioFormatState::Ogg(OggStream::default()));
            }
        }
        let mut frames = Vec::new();
        let samples = self.samples;
        let mut packet = |rate: u32, count: u64, bytes: Vec<u8>| -> Result<(), MseError> {
            let start = media_ns(self.samples.into(), rate)?;
            self.samples = self.samples.saturating_add(count);
            let end = media_ns(self.samples.into(), rate)?;
            frames.push(CodedFrame {
                pts_ns: start, dts_ns: start, duration_ns: end - start,
                discard_padding_ns: 0, is_keyframe: true, config_gen: 1, bytes,
            });
            Ok(())
        };
        match self.format.as_mut().unwrap() {
            AudioFormatState::Flac { info, .. } => {
                while at < data.len() {
                    let rest = &data[at..];
                    let header = match frame::parse_header(rest, info) {
                        Ok(h) => h,
                        Err(makepad_audio_decode::AudioError::Truncated) if !eof => break,
                        Err(e) => return Err(invalid_media(&e.to_string())),
                    };
                    let mut search = header.bytes;
                    let len = loop {
                        let Some(next) = rest[search..].windows(2)
                            .position(|w| w[0] == 0xff && w[1] & 0xfe == 0xf8).map(|p| p + search) else {
                            break if eof { Some(rest.len()) } else { None };
                        };
                        if frame::parse_header(&rest[next..], info).is_ok() && frame::crc16(&rest[..next]) == 0 {
                            break Some(next);
                        }
                        search = next + 1;
                    };
                    let Some(len) = len else { break };
                    if frame::crc16(&rest[..len]) != 0 { return Err(invalid_media("invalid FLAC frame")); }
                    packet(info.sample_rate, header.blocksize.into(), rest[..len].to_vec())?;
                    at += len;
                }
            }
            AudioFormatState::Wave { rate, align, length, .. } => {
                let mut remaining = *length - samples * *align as u64;
                while remaining > 0 {
                    let frames = ((data.len() - at).min(remaining as usize) / *align).min((*rate / 50).max(1) as usize);
                    if frames == 0 { break; }
                    let end = at + frames * *align;
                    packet(*rate, frames as u64, data[at..end].to_vec())?;
                    remaining -= (end - at) as u64;
                    at = end;
                }
                if remaining == 0 { at = data.len(); }
            }
            AudioFormatState::Ogg(ogg) => {
                at = ogg.push(data, end - data.len() as u64, sb, duration, &mut frames)?;
                // An Ogg page has at most 255 segments of 255 bytes each.
                if data.len() - at >= 27 + 255 + 255 * 255 || (eof && !ogg.partial.is_empty()) {
                    return Err(invalid_media("invalid Ogg page"));
                }
            }
        }
        if let Some((_, track)) = &mut sb.audio_track {
            sb.init_received = true;
            track.append_frames(frames, 0, i64::MIN, i64::MAX, time)?;
        }
        Ok(at)
    }
}

/// Keep incomplete lacing across pages and HTTP reads. Headers become the
/// same codec configuration used for WebM packets.
#[derive(Default)]
struct OggStream {
    serial: Option<u32>,
    sequence: Option<u32>,
    pages: Vec<(u64, u64)>,
    partial: Vec<u8>,
    headers: Vec<Vec<u8>>,
    rate: u32,
    pre_skip: u32,
    granule: u64,
}

impl OggStream {
    fn configure(&mut self, sb: &mut SourceBufferState) -> Result<(), MseError> {
        let head = &self.headers[0];
        let (codec, channels, gain, extra_data) = if head.starts_with(b"OpusHead") && head.len() >= 19 {
            if self.headers.len() < 2 { return Ok(()); }
            if !self.headers[1].starts_with(b"OpusTags") { return Err(invalid_media("missing OpusTags")); }
            self.rate = 48_000;
            self.pre_skip = u16::from_le_bytes([head[10], head[11]]).into();
            (AudioCodecKind::Opus, head[9], i16::from_le_bytes([head[16], head[17]]), head.clone())
        } else if head.starts_with(b"\x01vorbis") && head.len() >= 30 {
            if self.headers.len() < 3 { return Ok(()); }
            let mut setup = vec![2];
            for header in &self.headers[..2] {
                setup.resize(setup.len() + header.len() / 255, 255);
                setup.push((header.len() % 255) as u8);
            }
            for header in &self.headers { setup.extend_from_slice(header); }
            self.rate = u32::from_le_bytes(head[12..16].try_into().unwrap());
            (AudioCodecKind::Vorbis, head[11], 0, setup)
        } else { return Err(invalid_media("unknown Ogg codec")); };
        if self.rate == 0 || channels == 0 { return Err(invalid_media("invalid Ogg audio format")); }
        sb.configure_track(1, TrackConfig::Audio(AudioCodecConfig {
            codec, sample_rate: self.rate, channels, pre_skip_frames: self.pre_skip, output_gain_q8: gain, extra_data,
        }));
        self.headers.clear();
        Ok(())
    }

    fn push(&mut self, data: &[u8], base: u64, sb: &mut SourceBufferState, duration: &mut Option<i64>,
        frames: &mut Vec<CodedFrame>) -> Result<usize, MseError> {
        use makepad_audio_decode::ogg::{parse_page, GRANULE_NONE, MAX_PACKET};
        let mut at = 0;
        while let Some(page) = parse_page(data, at) {
            at = page.end;
            if *self.serial.get_or_insert(page.serial) != page.serial { continue; }
            if self.sequence.is_some_and(|seq| page.sequence != seq) || page.continued() != !self.partial.is_empty() {
                return Err(invalid_media("discontinuous Ogg page"));
            }
            self.sequence = Some(page.sequence.wrapping_add(1));
            if self.rate > 0 && !page.continued()
                && self.pages.last().is_none_or(|&(prev, _)| self.granule.saturating_sub(prev) >= u64::from(self.rate))
            {
                self.pages.push((self.granule, base + page.start as u64));
            }
            let mut pos = page.body;
            let mut packets = Vec::new();
            for &segment in &data[page.seg_table..page.body] {
                let end = pos + usize::from(segment);
                if self.partial.len() + usize::from(segment) > MAX_PACKET { return Err(MseError::QuotaExceeded); }
                self.partial.extend_from_slice(&data[pos..end]);
                pos = end;
                if segment == 255 { continue; }
                let packet = std::mem::take(&mut self.partial);
                if self.rate == 0 {
                    self.headers.push(packet);
                    self.configure(sb)?;
                } else {
                    packets.push(packet);
                }
            }
            if packets.is_empty() { continue; }
            if page.granule == GRANULE_NONE || page.granule < self.granule {
                return Err(invalid_media("invalid Ogg granule"));
            }
            let pts = |granule: u64| media_ns(i128::from(granule) - i128::from(self.pre_skip), self.rate);
            let opus = sb.audio_track.as_ref().is_some_and(|(_, track)| matches!(
                &track.configs[&1], TrackConfig::Audio(c) if c.codec == AudioCodecKind::Opus));
            let mut start = self.granule;
            let count = packets.len();
            for (i, bytes) in packets.into_iter().enumerate() {
                let end = if opus {
                    let length = makepad_opus::packet::duration(&bytes).map_err(|_| invalid_media("invalid Opus packet"))?;
                    start.saturating_add(length.into())
                } else {
                    // Vorbis granules timestamp completed pages. Interpolate
                    // the coded packet positions inside this page.
                    self.granule + ((u128::from(page.granule - self.granule) * (i + 1) as u128) / count as u128) as u64
                };
                let trim = if i + 1 == count { end.saturating_sub(page.granule) } else { 0 };
                frames.push(CodedFrame {
                    pts_ns: pts(start)?, dts_ns: pts(start)?, duration_ns: pts(end - trim)?.saturating_sub(pts(start)?).max(1),
                    discard_padding_ns: media_ns(trim.into(), self.rate)?, is_keyframe: true, config_gen: 1, bytes,
                });
                start = end;
            }
            self.granule = page.granule;
            if page.end_of_stream() { *duration = Some(pts(page.granule)?); }
        }
        Ok(at)
    }
}

fn map_mp4_err(err: Mp4Error) -> MseError {
    match err { Mp4Error::Encrypted => MseError::Encrypted, other => MseError::Malformed(other.to_string()) }
}
fn map_webm_err(err: WebmError) -> MseError {
    match err { WebmError::Encrypted => MseError::Encrypted, other => MseError::Malformed(other.to_string()) }
}
fn init_duration_ns_mp4(init: &MseInitSegment) -> Option<i64> {
    let ticks = init.duration_ticks?;
    if init.movie_timescale == 0 || ticks == 0 { return None; }
    i64::try_from((i128::from(ticks) * 1_000_000_000) / i128::from(init.movie_timescale)).ok()
}

/// A track's `tkhd` orientation as the frames decoded from it carry it.
fn video_orientation(track: TrackOrientation) -> VideoOrientation {
    VideoOrientation {
        rotation: match track.rotation {
            Rotation::Deg0 => VideoRotation::Deg0,
            Rotation::Deg90 => VideoRotation::Deg90,
            Rotation::Deg180 => VideoRotation::Deg180,
            Rotation::Deg270 => VideoRotation::Deg270,
        },
        mirrored: track.mirrored,
    }
}

fn mp4_video_config(codec: MseVideoCodec, width: u32, height: u32, color: Option<ColorBox>, orientation: TrackOrientation) -> Option<VideoCodecConfig> {
    let orientation = video_orientation(orientation);
    let nal_length_size = codec.nal_length_size();
    let mut cs = color.map_or_else(
        || VideoColorSpace::guess(width, height),
        |c| VideoColorSpace::from_h273(c.primaries, c.transfer, c.matrix, c.full_range, width, height),
    );
    let (codec, bit_depth, extra_data) = match codec {
        MseVideoCodec::H264 { .. } => (VideoCodecKind::H264, 8, codec.parameter_sets_annex_b()),
        MseVideoCodec::Hevc { .. } => (VideoCodecKind::Hevc, 8, codec.parameter_sets_annex_b()),
        MseVideoCodec::Vp9(vp9) => {
            if color.is_none() {
                cs = VideoColorSpace::from_h273(
                    u16::from(vp9.colour_primaries), u16::from(vp9.transfer_characteristics),
                    u16::from(vp9.matrix_coefficients), vp9.full_range, width, height,
                );
            }
            (VideoCodecKind::Vp9, vp9.bit_depth, vp9.vpcc_payload)
        }
        MseVideoCodec::Av1(av1) => (VideoCodecKind::Av1, av1.bit_depth, av1.config_obus),
        MseVideoCodec::Other(_) => return None,
    };
    Some(VideoCodecConfig { codec, width, height, orientation, bit_depth, color: cs, extra_data, nal_length_size })
}

fn webm_color_space(c: WebmColor, width: u32, height: u32) -> VideoColorSpace {
    VideoColorSpace::from_h273(u16::from(c.primaries), u16::from(c.transfer), u16::from(c.matrix_coefficients), c.range == 2, width, height)
}

pub(crate) fn parse_opus_head_meta(codec_private: &[u8], codec_delay_ns: u64) -> (u32, i16) {
    if codec_private.len() >= 18 && &codec_private[0..8] == b"OpusHead" {
        return (
            u32::from(u16::from_le_bytes([codec_private[10], codec_private[11]])),
            i16::from_le_bytes([codec_private[16], codec_private[17]]),
        );
    }
    (((u128::from(codec_delay_ns) * 48_000) / 1_000_000_000) as u32, 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn audio_frame(at_s: i64) -> CodedFrame {
        CodedFrame {
            dts_ns: at_s * NS_PER_SEC, pts_ns: at_s * NS_PER_SEC, duration_ns: NS_PER_SEC,
            discard_padding_ns: 0, is_keyframe: true, config_gen: 1, bytes: vec![0; 10],
        }
    }

    #[test]
    fn buffered_decoder_returns_the_exact_cursor_before_seek_or_splice() {
        let mut sb = SourceBufferState::new(1, "audio/aac".into(), ContainerKind::Adts, 0, 1000);
        sb.configure_track(1, TrackConfig::audio(AudioCodecKind::Aac, 48_000, 2, Vec::new()));
        let track = &mut sb.audio_track.as_mut().unwrap().1;
        track.append_frames((0..8).map(audio_frame).collect(), 0, 0, i64::MAX, 0).unwrap();
        assert!(track.lend_cursor(i64::MAX).is_none(), "configure and preroll on the page");
        assert_eq!(track.pop_for_decode().unwrap().0.pts_ns, 0);
        let lend = |track: &mut TrackBuffer| {
            let BufferedInput::Audio(reader) = track.lend_cursor(i64::MAX).unwrap() else { panic!() };
            reader.upgrade().unwrap()
        };
        let reader = lend(track);
        let snapshot = sb.snapshot();
        assert_eq!(reader.next_packet().unwrap().pts_ns, NS_PER_SEC);
        assert_eq!(snapshot.audio.as_ref().unwrap().1.cursor.position(), 1);
        sb.accept(snapshot, 0);
        assert!(reader.next_packet().is_none());
        let track = &mut sb.audio_track.as_mut().unwrap().1;
        let reader = lend(track);
        assert_eq!(reader.next_packet().unwrap().pts_ns, 2 * NS_PER_SEC);
        track.remove_range(NS_PER_SEC, 4 * NS_PER_SEC);
        assert!(reader.next_packet().is_none());
        assert_eq!(track.pop_for_decode().unwrap().0.pts_ns, 4 * NS_PER_SEC);
        let reader = lend(track);
        track.seek_to(0);
        assert!(reader.next_packet().is_none());
        assert_eq!(track.pop_for_decode().unwrap().0.pts_ns, 0);
        let reader = lend(track);
        track.append_frames(vec![audio_frame(8)], 0, 0, i64::MAX, 0).unwrap();
        assert!(reader.next_packet().is_none());
        assert_eq!(track.pop_for_decode().unwrap().0.pts_ns, 4 * NS_PER_SEC);
    }

    #[test]
    fn removal_across_an_equal_timestamp_cut_resumes_at_the_first_unread_survivor() {
        let mut sb = SourceBufferState::new(1, "audio/aac".into(), ContainerKind::Adts, 0, 1000);
        sb.configure_track(1, TrackConfig::audio(AudioCodecKind::Aac, 48_000, 2, Vec::new()));
        let track = &mut sb.audio_track.as_mut().unwrap().1;
        let packets = (0..5).rev().map(|i| CodedFrame { dts_ns: 0, ..audio_frame(i) }).collect();
        track.append_frames(packets, 0, 0, i64::MAX, 0).unwrap();
        for i in 0..2 { assert_eq!(track.pop_for_decode().unwrap().0.pts_ns, i * NS_PER_SEC); }
        let mut edited = sb.snapshot();
        edited.audio.as_mut().unwrap().1.remove_range(NS_PER_SEC, 3 * NS_PER_SEC);
        sb.accept(edited, 0);
        let track = &mut sb.audio_track.as_mut().unwrap().1;
        let input = track.lend_cursor(i64::MAX).unwrap();
        assert!(track.decoder_reading(Some(i64::MAX)));
        drop(input);
        assert!(!track.decoder_reading(Some(i64::MAX)), "the decoder returned the unread input");
        assert_eq!(track.pop_for_decode().unwrap().0.pts_ns, 3 * NS_PER_SEC);
        assert_eq!(track.pop_for_decode().unwrap().0.pts_ns, 4 * NS_PER_SEC);
    }

    #[test]
    fn replacement_group_resumes_from_a_random_access_point() {
        let group = |start, count, config_gen| (start..start + count).map(|i| CodedFrame {
            is_keyframe: i == start, config_gen, ..audio_frame(i)
        }).collect();
        let mut sb = SourceBufferState::new(1, String::new(), ContainerKind::Fmp4, 1000, 0);
        let mut track = TrackBuffer::new(1000);
        track.append_frames(group(0, 2, 1), 0, 0, i64::MAX, 0).unwrap();
        track.append_frames(group(2, 3, 1), 0, 0, i64::MAX, 0).unwrap();
        for _ in 0..4 { track.pop_for_decode().unwrap(); }
        sb.video_track = Some((1, track));
        let mut edited = sb.snapshot();
        edited.video.as_mut().unwrap().1.append_frames(group(2, 3, 2), 0, 0, i64::MAX, NS_PER_SEC).unwrap();
        sb.accept(edited, NS_PER_SEC);
        let (key, _, changed) = sb.video_track.as_mut().unwrap().1.pop_for_decode().unwrap();
        assert!(key.is_keyframe && changed);
        assert_eq!((key.config_gen, key.pts_ns), (2, 2 * NS_PER_SEC));
    }

    #[test]
    fn configuration_splice_keeps_each_gop_in_its_own_decode_order() {
        let frame = |config_gen, dts: i64, pts, is_keyframe| CodedFrame {
            dts_ns: dts * NS_PER_SEC, config_gen, is_keyframe, ..audio_frame(pts)
        };
        let mut track = TrackBuffer::new(1000);
        track.append_frames(vec![frame(1, 0, 0, true), frame(1, 1, 1, false),
            frame(1, 2, 2, false), frame(1, 3, 3, false)], 0, 0, i64::MAX, 0).unwrap();
        // The second group's key presents at 3 but decodes at 1. Its predicted
        // pictures must stay together, after all retained pictures of group 1.
        track.append_frames(vec![frame(2, 1, 3, true), frame(2, 2, 5, false)], 0, 0, i64::MAX, 0).unwrap();
        let original = track.clone();
        track.append_frames(vec![frame(2, 3, 4, false)], 0, 0, i64::MAX, 0).unwrap();
        assert_eq!(original.resume_in(&track.frames, 3), 3);
        assert_eq!(original.resume_in(&track.frames, 4), 4);
        for expected in [(1, 0, 0), (1, 1, 1), (1, 2, 2), (2, 1, 3), (2, 2, 5), (2, 3, 4)] {
            let (packet, _, changed) = track.pop_for_decode().unwrap();
            assert_eq!((packet.config_gen, packet.dts_ns / NS_PER_SEC, packet.pts_ns / NS_PER_SEC), expected);
            assert_eq!(changed, packet.is_keyframe);
        }
        assert!(track.is_exhausted());
        track.seek_to(4 * NS_PER_SEC);
        assert_eq!(track.pop_for_decode().unwrap().0.pts_ns, 3 * NS_PER_SEC);
    }

    #[test]
    fn same_dts_boundary_gap_and_config_switch_do_not_skip_packets() {
        let mut sb = SourceBufferState::new(1, "audio/aac".into(), ContainerKind::Adts, 0, 1000);
        sb.configure_track(1, TrackConfig::audio(AudioCodecKind::Aac, 48_000, 2, Vec::new()));
        let track = &mut sb.audio_track.as_mut().unwrap().1;
        let packets = vec![CodedFrame { dts_ns: 0, ..audio_frame(1) }, audio_frame(0),
            audio_frame(2), CodedFrame { config_gen: 2, ..audio_frame(3) }];
        track.append_frames(packets, 0, 0, i64::MAX, 0).unwrap();
        assert_eq!(track.pop_for_decode().unwrap().0.pts_ns, 0);
        let mut edited = sb.snapshot();
        edited.audio.as_mut().unwrap().1.remove_range(0, NS_PER_SEC);
        sb.accept(edited, 0);
        sb.accept(sb.snapshot(), 0);
        let track = &mut sb.audio_track.as_mut().unwrap().1;
        let BufferedInput::Audio(reader) = track.lend_cursor(2 * NS_PER_SEC).unwrap() else { panic!() };
        let reader = reader.upgrade().unwrap();
        assert_eq!(reader.next_packet().unwrap().pts_ns, NS_PER_SEC);
        assert!(reader.next_packet().is_none(), "stop at the buffered range boundary");
        assert!(!track.decoder_reading(Some(i64::MAX)));
        let BufferedInput::Audio(reader) = track.lend_cursor(i64::MAX).unwrap() else { panic!() };
        let reader = reader.upgrade().unwrap();
        assert_eq!(reader.next_packet().unwrap().pts_ns, 2 * NS_PER_SEC);
        assert!(reader.next_packet().is_none(), "only the page changes configuration");
        assert!(!track.decoder_reading(Some(i64::MAX)));
        let (frame, _, changed) = track.pop_for_decode().unwrap();
        assert!(changed);
        assert_eq!(frame.pts_ns, 3 * NS_PER_SEC);
        assert!(track.is_exhausted());
    }

    #[test]
    fn decoder_credit_uses_opus_duration_only_when_missing() {
        let opus = TrackConfig::opus(2, 0, 0, Vec::new());
        let vorbis = TrackConfig::audio(AudioCodecKind::Vorbis, 48_000, 2, Vec::new());
        let duration = |cfg, bytes: &[u8], duration_ns| {
            let frame = CodedFrame { duration_ns, bytes: bytes.to_vec(), discard_padding_ns: 500_000, ..audio_frame(1) };
            let packet = coded_frame_to_audio_packet(&frame, cfg);
            assert_eq!((packet.pts_ns, packet.discard_padding_ns, packet.config_gen), (NS_PER_SEC, 500_000, 1));
            assert_eq!(packet.bytes, bytes);
            packet.duration_ns
        };
        let one = &[0xfc, 0xff, 0xfe];
        assert_eq!(duration(Some(&opus), one, 0), 20_000_000);
        assert_eq!(duration(Some(&opus), &[0xf9, 0xff, 0xfe, 0xff, 0xfe], 0), 40_000_000);
        assert_eq!(duration(Some(&opus), &[3], 0), 0);
        assert_eq!(duration(Some(&opus), one, 12_000_000), 12_000_000);
        assert_eq!(duration(Some(&vorbis), one, 0), 0);
        assert_eq!(duration(None, one, 0), 0);
    }

    #[test]
    fn only_the_last_ranges_extend_to_the_longest_ended_track() {
        let a = [(0, 5), (9, 12)];
        let b = [(2, 4), (8, 11)];
        let c = [(3, 6), (20, 25)];
        for tracks in [[&a, &b, &c], [&b, &c, &a], [&c, &a, &b]] {
            let ranges = tracks.into_iter().map(|r| Cow::Borrowed(r.as_slice()));
            assert_eq!(intersect_ranges(ranges.clone(), false).as_ref(), &[(3, 4)]);
            assert_eq!(intersect_ranges(ranges, true).as_ref(), &[(3, 4), (20, 25)]);
        }
        let one = Cow::Borrowed(a.as_slice());
        assert!(matches!(intersect_ranges(std::iter::once(one.clone()), false), Cow::Borrowed(_)));
        assert!(intersect_ranges([one, Cow::Borrowed(&[])].into_iter(), true).is_empty());
    }

    #[test]
    fn a_keyframe_before_the_window_does_not_unlock_its_delta_frames() {
        let mut track = TrackBuffer::new(10);
        let mut delta = audio_frame(1);
        delta.is_keyframe = false;
        let frames = vec![audio_frame(0), delta, audio_frame(2)];
        track.append_frames(frames, 0, NS_PER_SEC, i64::MAX, 0).unwrap();
        assert_eq!(track.buffered, [(2 * NS_PER_SEC, 3 * NS_PER_SEC)]);
        assert_eq!(track.frames.len(), 1);
    }

    #[test]
    fn worker_snapshot_shares_the_physical_index_and_evicts_by_gop() {
        let mut worker = SourceBufferState::new(1, "audio/aac".into(), ContainerKind::Adts, 0, 40960);
        let mut document = SourceBufferState::new(1, "audio/aac".into(), ContainerKind::Adts, 0, 40960);
        let mut track = TrackBuffer::new(40960);
        track.append_frames((0..4096).map(audio_frame).collect(), 0, 0, i64::MAX, 0).unwrap();
        worker.audio_track = Some((1, track));
        let snapshot = std::thread::scope(|scope| scope.spawn(|| worker.snapshot()).join().unwrap());
        document.accept(snapshot, 0);
        let doc = &mut document.audio_track.as_mut().unwrap().1;
        let src = &mut worker.audio_track.as_mut().unwrap().1;
        assert!(src.frames.ptr_eq(&doc.frames));
        let mut duplicate_alloc_bytes = 0;
        let mut shared_coded_bytes = 0;
        for i in 0..src.frames.len() {
            let payload = &src.frames[i].bytes;
            if payload.as_ptr() == doc.frames[i].bytes.as_ptr() { shared_coded_bytes += payload.len(); }
            else { duplicate_alloc_bytes += payload.len(); }
        }
        assert_eq!((duplicate_alloc_bytes, shared_coded_bytes), (0, 40960));
        doc.seek_to(200 * NS_PER_SEC);
        assert_eq!(doc.pop_for_decode().unwrap().0.pts_ns, 200 * NS_PER_SEC);
        assert_eq!(src.cursor.position(), 0);
        src.evict_for_incoming(1000, 200 * NS_PER_SEC).unwrap();
        assert_eq!(src.frames.bytes(), 39960);
        assert!(src.frames.height() <= 2 * src.frames.len().ilog2() + 1);
        assert_eq!(doc.frames.bytes(), 40960);
        assert!(std::ptr::eq(&doc.frames[100], &src.frames[0]));
        document.accept(worker.snapshot(), 201 * NS_PER_SEC);
        let doc = &mut document.audio_track.as_mut().unwrap().1;
        assert_eq!(doc.pop_for_decode().unwrap().0.pts_ns, 201 * NS_PER_SEC);
        assert_eq!(doc.buffered, [(100 * NS_PER_SEC, 4096 * NS_PER_SEC)]);
    }

    #[test]
    fn bulk_eviction_keeps_gop_boundaries_across_splices_and_reordering() {
        let mut track = TrackBuffer::new(1270);
        let frames: Vec<_> = (0..127).map(|i| {
            let mut f = audio_frame(i);
            f.is_keyframe = i % 8 == 0;
            if i == 31 { f.pts_ns = 40 * NS_PER_SEC; }
            f
        }).collect();
        track.append_frames(frames, 0, 0, i64::MAX, 0).unwrap();
        for i in 1..127 {
            let (left, right) = track.frames.split(i);
            track.frames = FrameIndex::join(left, right);
            assert!(track.frames.is_balanced());
        }
        // The picture decoded at 31 is still needed at the playhead.
        assert_eq!(track.evict_for_incoming(320, 40 * NS_PER_SEC), Err(MseError::QuotaExceeded));
        assert_eq!(track.frames[0].dts_ns, 24 * NS_PER_SEC);
        track.evict_for_incoming(890, 110 * NS_PER_SEC).unwrap();
        assert_eq!(track.frames[0].dts_ns, 96 * NS_PER_SEC);
        assert!(track.frames[0].is_keyframe);
        assert!(track.frames.is_balanced());
    }

    #[test]
    fn ram_policy_and_av1_out_of_band_sequence_header() {
        assert_eq!(budget_for_ram(2 << 30), 256 << 20);
        assert_eq!(budget_for_ram(12 << 30), 384 << 20);
        assert_eq!(budget_for_ram(32 << 30), 512 << 20);
        let sequence = [10, 1, 21];
        let unit = [18, 0, 10, 1, 21, 50, 1, 34];
        assert_eq!(av1_key_unit(&[18, 0, 50, 1, 34], &sequence), unit);
        assert_eq!(av1_key_unit(&unit, &sequence), unit);
    }

    #[test]
    fn a_full_buffer_keeps_what_the_current_group_appended() {
        // Room for 50 frames: far-future frames of this group are not evicted to make more.
        let mut track = TrackBuffer::new(500);
        track.append_frames((0..50).map(audio_frame).collect(), 0, 0, i64::MAX, 0).unwrap();
        assert_eq!(track.append_frames(vec![audio_frame(50)], 0, 0, i64::MAX, 0), Err(MseError::QuotaExceeded));
        assert_eq!(track.buffered, [(0, 50 * NS_PER_SEC)]);
    }

    #[test]
    fn sequence_mode_places_a_discontinuity_after_the_group_and_duration_covers_every_track() {
        let mut sb = SourceBufferState::new(1, String::new(), ContainerKind::Fmp4, 0, 0);
        sb.audio_track = Some((1, TrackBuffer::new(1000)));
        sb.video_track = Some((2, TrackBuffer::new(1000)));
        sb.set_mode(AppendMode::Sequence);
        let mut max_end = None;
        sb.flush_track_batches(&mut vec![audio_frame(10)], &mut vec![audio_frame(10), audio_frame(11)], 0, &mut max_end).unwrap();
        // Frames that step back continue where the group ended, at two seconds.
        sb.flush_track_batches(&mut Vec::new(), &mut vec![audio_frame(3)], 0, &mut max_end).unwrap();
        assert_eq!(sb.audio_track.as_ref().unwrap().1.buffered, [(0, 3 * NS_PER_SEC)]);
        let mut ms = MediaSourceState::new(1, 0, 0);
        ms.source_buffers.push(sb);
        assert_eq!(ms.highest_buffered_end_ns(), Some(3 * NS_PER_SEC));
    }

    /// A seek without `abort()`: the page appends the segment at the new position right after one
    /// far from it.
    #[test]
    fn a_jump_in_segments_mode_starts_a_new_coded_frame_group() {
        let append = |sb: &mut SourceBufferState, frames: &mut Vec<CodedFrame>, now| {
            sb.flush_track_batches(frames, &mut Vec::new(), now, &mut None)
        };
        let buffer = |room| {
            let mut sb = SourceBufferState::new(1, String::new(), ContainerKind::Webm, 0, 0);
            sb.video_track = Some((1, TrackBuffer::new(room)));
            sb
        };
        let ranges = |sb: &SourceBufferState| sb.video_track.as_ref().unwrap().1.buffered.clone();
        let delta = |i| CodedFrame { is_keyframe: false, ..audio_frame(i) };

        // The buffer is full of what the old position read ahead, which makes room for the new.
        let mut sb = buffer(500);
        append(&mut sb, &mut (100..150).map(audio_frame).collect(), 100 * NS_PER_SEC).unwrap();
        append(&mut sb, &mut (0..5).map(audio_frame).collect(), 0).unwrap();
        assert_eq!(ranges(&sb), [(0, 5 * NS_PER_SEC), (100 * NS_PER_SEC, 145 * NS_PER_SEC)]);

        // Pictures after the jump whose references never came wait for a random access point.
        for start in [20, 60] {
            let mut sb = buffer(1000);
            append(&mut sb, &mut (40..44).map(audio_frame).collect(), 0).unwrap();
            append(&mut sb, &mut vec![delta(start), delta(start + 1), audio_frame(start + 2), delta(start + 3)], 0).unwrap();
            assert!(ranges(&sb).contains(&((start + 2) * NS_PER_SEC, (start + 4) * NS_PER_SEC)), "{:?}", ranges(&sb));
        }

        // A WebM block may name no duration: pictures at an even pace are no jump.
        let mut sb = buffer(1000);
        for i in 0..8 {
            append(&mut sb, &mut vec![CodedFrame { is_keyframe: i == 0, duration_ns: 0, ..audio_frame(i) }], 0).unwrap();
        }
        assert_eq!(sb.video_track.as_ref().unwrap().1.frames.len(), 8);
    }

    #[test]
    fn parser_reset_requires_fresh_random_access_on_both_tracks() {
        let mut sb = SourceBufferState::new(1, String::new(), ContainerKind::Fmp4, 0, 0);
        sb.video_track = Some((1, TrackBuffer::new(0)));
        sb.audio_track = Some((2, TrackBuffer::new(0)));
        for (_, track) in sb.video_track.iter_mut().chain(sb.audio_track.iter_mut()) {
            track.need_rap = None;
            track.group_end_ns = Some(NS_PER_SEC);
        }
        sb.reset_parser_state();
        for (_, track) in sb.video_track.iter().chain(sb.audio_track.iter()) {
            assert!(matches!(track.need_rap, Some(RandomAccess::Next)));
            assert_eq!(track.group_end_ns, None);
        }
    }

    #[test]
    fn pending_seek_rechecks_the_keyframe_after_a_splice_on_either_thread() {
        let mut worker = SourceBufferState::new(1, String::new(), ContainerKind::Fmp4, 1000, 0);
        let mut doc = SourceBufferState::new(1, String::new(), ContainerKind::Fmp4, 1000, 0);
        let mut track = TrackBuffer::new(1000);
        track.append_frames([0, 3, 8, 9].into_iter().map(audio_frame).collect(), 0, 0, i64::MAX, 0).unwrap();
        worker.video_track = Some((1, track));
        doc.accept(worker.snapshot(), 0);
        let target = 8 * NS_PER_SEC;
        worker.seek_to(target);
        doc.seek_to(target);
        let delta = CodedFrame { is_keyframe: false, ..audio_frame(8) };
        worker.video_track.as_mut().unwrap().1.append_frames(vec![delta], 0, 0, i64::MAX, target).unwrap();
        doc.accept(worker.snapshot(), target);
        for sb in [&mut worker, &mut doc] {
            let track = &mut sb.video_track.as_mut().unwrap().1;
            assert!(track.pop_for_decode().is_none(), "neither adjacent GOP can satisfy the seek");
            track.append_frames(vec![audio_frame(7)], 0, 0, i64::MAX, target).unwrap();
            assert_eq!(track.pop_for_decode().unwrap().0.pts_ns, 7 * NS_PER_SEC);
        }
    }

    #[test]
    fn parser_reset_keeps_buffered_decode_and_missing_seek_preroll() {
        let mut sb = SourceBufferState::new(1, String::new(), ContainerKind::Fmp4, 1000, 0);
        let mut track = TrackBuffer::new(1000);
        let delta = |s| CodedFrame { is_keyframe: false, ..audio_frame(s) };
        track.append_frames(vec![audio_frame(0), delta(1), delta(7), audio_frame(8)], 0, 0, i64::MAX, 0).unwrap();
        assert_eq!(track.pop_for_decode().unwrap().0.pts_ns, 0);
        sb.video_track = Some((1, track));
        sb.reset_parser_state();
        let track = &mut sb.video_track.as_mut().unwrap().1;
        assert_eq!(track.pop_for_decode().unwrap().0.pts_ns, NS_PER_SEC, "the current GOP is intact");
        let target = 7 * NS_PER_SEC;
        track.seek_to(target);
        assert!(track.is_exhausted(), "the target's keyframe is absent");
        sb.reset_parser_state();
        let track = &mut sb.video_track.as_mut().unwrap().1;
        track.append_frames(vec![audio_frame(9)], 0, 0, i64::MAX, target).unwrap();
        assert!(track.pop_for_decode().is_none(), "a later GOP cannot satisfy the seek");
        track.append_frames(vec![audio_frame(6)], 0, 0, i64::MAX, target).unwrap();
        assert_eq!(track.pop_for_decode().unwrap().0.pts_ns, 6 * NS_PER_SEC);
    }

    #[test]
    fn a_new_decoder_configuration_starts_at_a_random_access_point() {
        let mut sb = SourceBufferState::new(1, String::new(), ContainerKind::Webm, 1000, 0);
        let config = |width| TrackConfig::Video(VideoCodecConfig {
            codec: VideoCodecKind::Vp9, width, height: 360, orientation: VideoOrientation::default(),
            bit_depth: 8, color: VideoColorSpace::guess(width, 360), extra_data: Vec::new(), nal_length_size: 0,
        });
        sb.configure_track(1, config(640));
        let track = &mut sb.video_track.as_mut().unwrap().1;
        track.append_frames(vec![audio_frame(0)], 0, 0, i64::MAX, 0).unwrap();
        sb.configure_track(1, config(480));
        let track = &mut sb.video_track.as_mut().unwrap().1;
        let delta = CodedFrame { config_gen: 2, is_keyframe: false, ..audio_frame(1) };
        let key = CodedFrame { config_gen: 2, ..audio_frame(2) };
        track.append_frames(vec![delta, key], 0, 0, i64::MAX, 0).unwrap();
        assert_eq!(track.pop_for_decode().unwrap().0.pts_ns, 0);
        let (first, _, changed) = track.pop_for_decode().unwrap();
        assert!(changed && first.is_keyframe);
        assert_eq!(first.pts_ns, 2 * NS_PER_SEC);
    }

    #[test]
    fn seek_prerolls_a_leading_keyframe_presented_after_its_b_frames() {
        let start = 188 * NS_PER_SEC;
        let frame = |dts: i64, pts: i64, is_keyframe| CodedFrame {
            dts_ns: start + dts * 1_000_000, pts_ns: start + pts * 1_000_000,
            duration_ns: 41_000_000, discard_padding_ns: 0, is_keyframe, config_gen: 1, bytes: Vec::new(),
        };
        let mut track = TrackBuffer::new(0);
        let gop = vec![
            frame(0, 83, true), frame(41, 0, false), frame(83, 41, false),
            frame(124, 207, true), frame(165, 124, false), frame(207, 165, false),
        ];
        track.append_frames(gop, 0, 0, i64::MAX, 0).unwrap();
        let mut sb = SourceBufferState::new(1, String::new(), ContainerKind::Fmp4, 0, 0);
        sb.video_track = Some((1, track));
        let mut ms = MediaSourceState::new(1, 0, 0);
        ms.source_buffers.push(sb);
        for target in [start - BUFFER_START_TOLERANCE_NS, start, start + 41_000_000] {
            ms.seek_all(target);
            assert!(!ms.awaiting_seek_keyframe());
            assert_eq!(ms.source_buffers[0].video_track.as_ref().unwrap().1.cursor.position(), 0);
        }
        ms.seek_all(start + 125_000_000);
        assert_eq!(ms.source_buffers[0].video_track.as_ref().unwrap().1.cursor.position(), 3);
    }

    #[test]
    fn mpeg_audio_frames_follow_on_between_metadata() {
        // A 48 kHz stereo AAC-LC ADTS frame with two payload bytes.
        const FRAME: [u8; 9] = [0xFF, 0xF1, 0x4C, 0x80, 0x01, 0x3F, 0xFC, 0xAA, 0xBB];
        const FRAME_NS: i64 = 1024 * NS_PER_SEC / 48_000;
        let mut sb = SourceBufferState::new(1, "audio/aac".into(), ContainerKind::Adts, 1000, 1000);
        assert_eq!(sb.mode, AppendMode::Sequence);
        let mut input = b"ID3\x04\0\0\0\0\0\x02..".to_vec();
        input.extend_from_slice(&FRAME);
        input.extend_from_slice(&FRAME[..4]);
        let (got_init, duration, _) = sb.push_chunk(&input, 0).unwrap();
        assert_eq!((got_init, duration), (true, Some(i64::MAX)));
        assert!(sb.demuxer.in_media_segment());
        let track = &sb.audio_track.as_ref().unwrap().1;
        assert!(matches!(&track.configs[&1], TrackConfig::Audio(c) if c.sample_rate == 48_000 && c.channels == 2 && c.extra_data == [0x11, 0x90]));
        sb.push_chunk(&FRAME[4..], 0).unwrap();
        assert!(!sb.demuxer.in_media_segment());
        assert_eq!(sb.buffered_in(false).as_ref(), &[(0, 2 * FRAME_NS)]);
        assert_eq!(sb.timestamp_offset_ns, 2 * FRAME_NS);
        assert_eq!(sb.audio_track.as_ref().unwrap().1.frames[1].bytes, [0xAA, 0xBB]);
        assert!(sb.push_chunk(b"junk", 0).is_err());
    }
    #[test]
    fn whole_files_of_bare_frames_and_ogg_opus_tell_their_length() {
        // A 48 kHz stereo AAC-LC ADTS frame with two payload bytes.
        const FRAME: [u8; 9] = [0xFF, 0xF1, 0x4C, 0x80, 0x01, 0x3F, 0xFC, 0xAA, 0xBB];
        for tag in [&b""[..], b"ID3\x04\0\0\0\0\0\x02.."] {
            let ms = build_progressive_ms(&[tag, &FRAME, &FRAME].concat(), 1000, 1000).unwrap();
            assert_eq!(ms.duration_ns, Some(2 * (1024 * NS_PER_SEC / 48_000)));
            let track = &ms.source_buffers[0].audio_track.as_ref().unwrap().1;
            assert!(matches!(&track.configs[&1], TrackConfig::Audio(c) if c.codec == AudioCodecKind::Aac));
        }
        assert!(!is_adts(&[0xFF, 0xFB, 0x90, 0x00]), "MPEG audio layer 3");
        let page = |flags: u8, granule: u64, sequence: u32, packet: &[u8]| {
            let mut page = b"OggS\0".to_vec();
            page.push(flags);
            page.extend(granule.to_le_bytes());
            page.extend([1, 0, 0, 0]);
            page.extend(sequence.to_le_bytes());
            page.extend([0, 0, 0, 0, 1, packet.len() as u8]);
            page.extend(packet);
            let crc = page.iter().fold(0u32, |crc, &b| (0..8).fold(crc ^ (u32::from(b) << 24), |c, _| (c << 1) ^ if c >> 31 != 0 { 0x04C1_1DB7 } else { 0 }));
            page[22..26].copy_from_slice(&crc.to_le_bytes());
            page
        };
        let head = b"OpusHead\x01\x02\x38\x01\x80\xbb\0\0\0\0\0";
        let file = [page(2, 0, 0, head), page(0, 0, 1, b"OpusTags\0\0\0\0\0\0\0\0"), page(4, 3 * 48_000 + 312, 2, &[0xFC; 8])].concat();
        assert_eq!(build_progressive_ms(&file, 1000, 1000).unwrap().duration_ns, Some(3 * NS_PER_SEC));
    }

    #[test]
    fn progressive_b_frames_keep_decode_order_and_edit_timing() {
        let track = makepad_mp4_index::Track {
            handler: *b"vide", timescale: 1_000, movie_timescale: 1_000,
            edits: vec![(140, 40)],
            samples: [40, 80, 0].into_iter().enumerate().map(|(i, cts)| makepad_mp4_index::TrackSample {
                offset: i as u64, size: 1, duration: if i == 2 { 60 } else { 40 }, cts, sync: i == 0,
            }).collect(), ..Default::default()
        };
        let mut index = IndexedTrack::new(track, -40_000_000, 3).unwrap();
        let times: Vec<_> = index.samples.iter().map(|s| (s.dts, s.pts, s.duration)).collect();
        assert_eq!(times, [
            (-40_000_000, 0, 40_000_000), (0, 80_000_000, 60_000_000),
            (40_000_000, 40_000_000, 40_000_000),
        ]);
        index.seek(50_000_000);
        assert_eq!(index.next(), Some((-40_000_000, 0)));
        let track = makepad_mp4_index::Track {
            handler: *b"soun", timescale: 48_000, movie_timescale: 1_000,
            edits: vec![(140, 1024)],
            samples: (0..8).map(|offset| makepad_mp4_index::TrackSample {
                offset, size: 1, duration: 1024, cts: 0, sync: true,
            }).collect(), ..Default::default()
        };
        let mut audio = IndexedTrack::new(track, -21_333_333, 8).unwrap();
        assert_eq!(audio.samples[1].pts, index.samples[0].pts, "AAC priming precedes the movie");
        audio.seek(50_000_000);
        assert_eq!(audio.next(), Some((42_666_667, 3)));
    }

    #[derive(Clone, Copy, PartialEq)]
    enum TrackKind { Video, Audio }

    // Two pictures and four audio packets per second, one GOP per second.
    // A final range arrives after the back buffer has started to move.
    fn indexed_tail(kinds: &[TrackKind], time: i64, audio_limit: usize) -> (ProgressiveReader, MediaSourceState) {
        let file = [0; 48];
        let mut ms = MediaSourceState::new(1, file.len(), audio_limit);
        let mut sb = SourceBufferState::new(1, String::new(), ContainerKind::Fmp4, file.len(), audio_limit);
        let mut tracks = Vec::new();
        for &kind in kinds {
            let video = kind == TrackKind::Video;
            let per_second = if video { 2 } else { 4 };
            let track = makepad_mp4_index::Track {
                handler: if video { *b"vide" } else { *b"soun" }, timescale: per_second, movie_timescale: 1_000,
                samples: (0..8 * per_second).map(|i| makepad_mp4_index::TrackSample {
                    offset: u64::from(if video { 3 * i } else { 3 * (i / 2) + 1 + i % 2 }),
                    size: 1, duration: 1, cts: 0, sync: !video || i % 2 == 0,
                }).collect(), ..Default::default()
            };
            tracks.push(IndexedTrack::new(track, 0, file.len() as u64).unwrap());
            if video { sb.video_track = Some((1, TrackBuffer::new(file.len()))); }
            else { sb.audio_track = Some((2, TrackBuffer::new(audio_limit))); }
        }
        sb.init_received = true;
        ms.source_buffers.push(sb);
        let mut reader = ProgressiveReader { state: ProgressiveState::Indexed(tracks), ..Default::default() };
        reader.push(&mut ms, 0, &file[..42], 48, 0).unwrap();
        let next = reader.next;
        reader.push(&mut ms, next, &file[next as usize..], 48, time).unwrap();
        assert_eq!(ms.ready_state, MediaSourceReadyState::Ended);
        (reader, ms)
    }

    #[test]
    fn progressive_loop_keeps_audio_for_the_first_retained_video_group() {
        use TrackKind::{Audio, Video};
        for kinds in [[Audio, Video], [Video, Audio]] {
            let (reader, mut ms) = indexed_tail(&kinds, 5_500_000_000, 32);
            assert_eq!(ms.buffered_intersection(), [(0, 8 * NS_PER_SEC)]);
            ms.seek_all(0);
            let sb = &mut ms.source_buffers[0];
            for (_, track) in sb.video_track.iter_mut().chain(sb.audio_track.iter_mut()) {
                assert_eq!(track.pop_for_decode().unwrap().0.pts_ns, 0);
            }
            assert!(reader.request(Some(&ms), 0, false).is_none());
        }
    }

    #[test]
    fn progressive_eviction_respects_track_boundaries_seeks_and_byte_pressure() {
        use TrackKind::{Audio, Video};
        for (kinds, start) in [(&[Audio][..], 1_750_000_000), (&[Video][..], NS_PER_SEC), (&[Video, Audio][..], NS_PER_SEC)] {
            let (mut reader, mut ms) = indexed_tail(kinds, 6_750_000_000, 32);
            assert_eq!(ms.buffered_intersection(), [(start, 8 * NS_PER_SEC)]);
            reader.seek(&mut ms, 0);
            assert!(ms.buffered_intersection().is_empty());
            assert_eq!(reader.request(Some(&ms), 0, false).unwrap().start, u64::from(!kinds.contains(&Video)));
        }
        let (_, ms) = indexed_tail(&[Audio, Video], 5_500_000_000, 28);
        let sb = &ms.source_buffers[0];
        assert!(sb.audio_track.as_ref().unwrap().1.frames.bytes() <= 28);
        assert_eq!(ms.buffered_intersection(), [(NS_PER_SEC, 8 * NS_PER_SEC)]);
    }

    #[test]
    fn progressive_audio_packet_boundaries_survive_short_reads() {
        use makepad_audio_decode::flac::frame::{crc8, crc16};
        let mut mp3 = vec![0xff, 0xfb, 0x94, 0]; // 48 kHz, 128 kbit/s
        mp3.resize(384, 0);
        let mut wav = b"RIFF".to_vec();
        wav.extend_from_slice(&(36u32 + 800).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        for word in [16u32, 0x0001_0001, 8000, 16000, 0x0010_0002] { wav.extend(word.to_le_bytes()); }
        wav.extend_from_slice(b"data");
        wav.extend(800u32.to_le_bytes());
        wav.extend([1; 800]);
        let mut flac = b"fLaC\x80\0\0\x22\x10\0\x10\0\0\0\0\0\0\0".to_vec();
        flac.extend(((48_000u32 << 12) | (1 << 9) | (15 << 4)).to_be_bytes());
        flac.resize(42, 0);
        flac[4] = 0;
        flac.extend([0x83, 0, 0, 18]); // one SEEKTABLE point at the second frame
        flac.extend(4096u64.to_be_bytes());
        flac.extend(14u64.to_be_bytes());
        flac.extend(4096u16.to_be_bytes());
        for i in 0..3 {
            let mut frame = vec![0xff, 0xf8, 0xc0, 0x10, i];
            frame.push(crc8(&frame));
            frame.extend([0, 0x20, 0, 0, 0xe0, 0]);
            frame.extend(crc16(&frame).to_be_bytes());
            flac.extend(frame);
        }
        let ogg = include_bytes!("../../../audio_decode/testdata/button-press.ogg").to_vec();
        for (file, codec, expected) in [
            (mp3.repeat(3), AudioCodecKind::Mp3, 72_000_000),
            (wav, AudioCodecKind::Pcm, 50_000_000),
            (flac, AudioCodecKind::Flac, 256_000_000),
            (ogg, AudioCodecKind::Vorbis, 0),
        ] {
            let mut reader = ProgressiveReader::default();
            let mut ms = MediaSourceState::new(0, 1 << 20, 1 << 20);
            for (i, chunk) in file.chunks(37).enumerate() {
                reader.push(&mut ms, (i * 37) as u64, chunk, file.len() as u64, 0).unwrap();
            }
            assert_eq!(ms.ready_state, MediaSourceReadyState::Ended);
            let track = &ms.source_buffers[0].audio_track.as_ref().unwrap().1;
            assert!(matches!(&track.configs[&1], TrackConfig::Audio(c) if c.codec == codec));
            assert!(track.frames.len() > 1 && track.frames[0].bytes.len() < file.len());
            if expected > 0 { assert_eq!(ms.duration_ns, Some(expected), "{codec:?}"); }
            assert!(ms.duration_ns.is_some_and(|t| t > 0 && t < i64::MAX));
            let (time, offset, pts) = match codec {
                AudioCodecKind::Pcm => (20_000_000, 44 + 160 * 2, 20_000_000),
                AudioCodecKind::Flac => (100_000_000, 64 + 14, 85_333_333),
                _ => continue,
            };
            reader.seek(&mut ms, time);
            assert_eq!(reader.request(Some(&ms), time, true).unwrap().start, offset);
            reader.push(&mut ms, offset, &file[offset as usize..], file.len() as u64, time).unwrap();
            assert_eq!(ms.buffered_intersection(), [(pts, expected)]);
        }
    }
}
