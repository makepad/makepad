//! Pure-Rust W3C Media Source Extensions (MSE) coded-frame engine:
//! `MediaSourceState`, `SourceBufferState`, `TrackBuffer`, coded-frame splicing,
//! bounded GOP eviction, `SourceBuffer.remove`, `TimeRanges` intersection,
//! decoder feeding, and progressive container sniffing.

use crate::media_codecs::ContainerKind;
use makepad_mp4_index::{
    ColorBox, Mp4Error, MseInitSegment, MseMp4Parser, MseParseEvent, MseTrackCodec, MseVideoCodec,
};
use makepad_web_dom::NodeId;
use makepad_web_types::media::{
    AudioCodecConfig, AudioCodecKind, EncodedAudioPacket, EncodedVideoPacket, MediaDecoderSession,
    VideoCodecConfig, VideoCodecKind, VideoColorSpace,
};
use makepad_webm_demux::{
    WebmCodec, WebmColor, WebmError, WebmEvent, WebmInitSegment, WebmStreamParser,
};
use std::collections::HashMap;

pub const MAX_VIDEO_BUFFER_BYTES: usize = 150 * 1024 * 1024;
pub const MAX_AUDIO_BUFFER_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_SOURCE_BUFFERS_PER_MS: usize = 4;

const NS_PER_SEC: i64 = 1_000_000_000;
const EVICT_BEHIND_KEEP_NS: i64 = 5 * NS_PER_SEC;
const EVICT_AHEAD_KEEP_NS: i64 = 30 * NS_PER_SEC;
const PINNED_BEHIND_NS: i64 = 500_000_000;
const PINNED_AHEAD_NS: i64 = 2 * NS_PER_SEC;
const ADJACENCY_FUDGE_MIN_NS: i64 = 100_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppendMode { Segments, Sequence }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaSourceReadyState { Closed, Open, Ended }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrackKind { Video, Audio }

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MseError { Encrypted, QuotaExceeded, Malformed(String) }

#[derive(Clone, Debug)]
pub enum TrackConfig { Video(VideoCodecConfig), Audio(AudioCodecConfig) }

#[derive(Clone, Debug)]
pub struct CodedFrame {
    pub dts_ns: i64,
    pub pts_ns: i64,
    pub duration_ns: i64,
    pub discard_padding_ns: i64,
    pub is_keyframe: bool,
    pub config_gen: u32,
    pub bytes: Vec<u8>,
}

impl CodedFrame {
    #[inline]
    pub fn end_pts_ns(&self) -> i64 { self.pts_ns.saturating_add(self.duration_ns.max(1)) }
}

pub struct TrackBuffer {
    pub frames: Vec<CodedFrame>,
    pub total_bytes: usize,
    pub max_bytes: usize,
    /// Coalesced presentation ranges `[(start_ns, end_ns)]`, sorted ascending.
    pub buffered: Vec<(i64, i64)>,
    pub decode_cursor: usize,
    pub need_rap: bool,
    pub active_config_gen: u32,
    pub current_config_gen: u32,
    pub configs: HashMap<u32, TrackConfig>,
    pub highest_end_pts_ns: Option<i64>,
    pub group_end_ns: i64,
    pub sequence_offset_ns: Option<i64>,
}

impl TrackBuffer {
    pub fn new(_kind: TrackKind, max_bytes: usize) -> Self {
        Self {
            frames: Vec::new(), total_bytes: 0, max_bytes, buffered: Vec::new(),
            decode_cursor: 0, need_rap: true, active_config_gen: 0, current_config_gen: 0,
            configs: HashMap::new(), highest_end_pts_ns: None, group_end_ns: 0, sequence_offset_ns: None,
        }
    }

    pub fn set_config(&mut self, cfg: TrackConfig) -> u32 {
        self.current_config_gen = self.current_config_gen.saturating_add(1).max(1);
        self.configs.insert(self.current_config_gen, cfg);
        self.current_config_gen
    }

    fn gop_ranges(&self) -> Vec<(usize, usize, i64, i64)> {
        let mut gops = Vec::new();
        let mut i = 0;
        while i < self.frames.len() {
            let start = i;
            let (mut min_pts, mut max_end) = (self.frames[i].pts_ns, self.frames[i].end_pts_ns());
            i += 1;
            while i < self.frames.len() && !self.frames[i].is_keyframe {
                min_pts = min_pts.min(self.frames[i].pts_ns);
                max_end = max_end.max(self.frames[i].end_pts_ns());
                i += 1;
            }
            gops.push((start, i, min_pts, max_end));
        }
        gops
    }

    fn remove_slice(&mut self, start: usize, end: usize) {
        if start >= end || end > self.frames.len() { return; }
        let removed_bytes: usize = self.frames[start..end].iter().map(|f| f.bytes.len()).sum();
        self.total_bytes = self.total_bytes.saturating_sub(removed_bytes);
        let count = end - start;
        self.frames.drain(start..end);
        if self.decode_cursor >= end {
            self.decode_cursor -= count;
        } else if self.decode_cursor > start {
            self.decode_cursor = start;
            self.need_rap = true;
        }
    }

    /// Bounded W3C MSE §3.5.12 GOP eviction before inserting `incoming_bytes`.
    pub fn evict_for_incoming(&mut self, incoming_bytes: usize, current_time_ns: i64) -> Result<(), MseError> {
        let (pin_lo, pin_hi) = (current_time_ns.saturating_sub(PINNED_BEHIND_NS), current_time_ns.saturating_add(PINNED_AHEAD_NS));
        let (behind_cut, ahead_cut) = (current_time_ns.saturating_sub(EVICT_BEHIND_KEEP_NS), current_time_ns.saturating_add(EVICT_AHEAD_KEEP_NS));
        let mut evicted = false;
        while self.total_bytes.saturating_add(incoming_bytes) > self.max_bytes {
            let gops = self.gop_ranges();
            let overlaps_pin = |lo: i64, hi: i64| hi > pin_lo && lo < pin_hi;
            // Step 1: evict oldest GOP strictly behind `current_time_ns - 5s`.
            if let Some((s, e, _, _)) = gops.iter().copied().find(|&(_, _, lo, hi)| hi <= behind_cut && !overlaps_pin(lo, hi)) {
                self.remove_slice(s, e); evicted = true; continue;
            }
            // Step 2: evict farthest-future GOP strictly ahead of `current_time_ns + 30s`.
            if let Some((s, e, _, _)) = gops.iter().copied().rev().find(|&(_, _, lo, hi)| lo >= ahead_cut && !overlaps_pin(lo, hi)) {
                self.remove_slice(s, e); evicted = true; continue;
            }
            // Step 3: under tight budget, evict oldest GOP strictly behind the pinned window `[currentTime - 2s, currentTime + 5s]`.
            if let Some((s, e, _, _)) = gops.iter().copied().find(|&(_, _, lo, hi)| hi <= pin_lo && !overlaps_pin(lo, hi)) {
                self.remove_slice(s, e); evicted = true; continue;
            }
            if evicted { self.recompute_buffered(); }
            return Err(MseError::QuotaExceeded);
        }
        if evicted { self.recompute_buffered(); }
        Ok(())
    }

    /// Coded-frame processing + overlap splice (W3C MSE §3.5.8).
    #[allow(clippy::too_many_arguments)]
    pub fn append_frames(
        &mut self, raw_frames: Vec<CodedFrame>, mode: AppendMode, timestamp_offset_ns: i64,
        window_start_ns: i64, window_end_ns: i64, current_time_ns: i64,
    ) -> Result<Option<i64>, MseError> {
        if raw_frames.is_empty() { return Ok(None); }
        let mut prepared = Vec::with_capacity(raw_frames.len());
        let mut incoming_bytes = 0usize;
        for mut f in raw_frames {
            let offset = if mode == AppendMode::Sequence {
                *self.sequence_offset_ns.get_or_insert_with(|| self.group_end_ns.saturating_sub(f.pts_ns))
            } else {
                timestamp_offset_ns
            };
            f.pts_ns = f.pts_ns.saturating_add(offset);
            f.dts_ns = f.dts_ns.saturating_add(offset);
            if f.end_pts_ns() <= window_start_ns || f.pts_ns >= window_end_ns { continue; }
            incoming_bytes = incoming_bytes.saturating_add(f.bytes.len());
            prepared.push(f);
        }
        if prepared.is_empty() { return Ok(None); }
        self.evict_for_incoming(incoming_bytes, current_time_ns)?;

        let mut max_end_pts = i64::MIN;
        for inc in &prepared {
            max_end_pts = max_end_pts.max(inc.end_pts_ns());
            let (lo, hi) = (inc.pts_ns, inc.end_pts_ns());
            let mut idx = 0;
            while idx < self.frames.len() {
                if self.frames[idx].end_pts_ns() > lo && self.frames[idx].pts_ns < hi {
                    let mut end = idx + 1;
                    while end < self.frames.len() && !self.frames[end].is_keyframe { end += 1; }
                    self.remove_slice(idx, end);
                } else {
                    idx += 1;
                }
            }
        }
        let mut inserted_near_cursor = false;
        for f in prepared {
            self.total_bytes = self.total_bytes.saturating_add(f.bytes.len());
            let pos = self.frames.binary_search_by_key(&f.dts_ns, |x| x.dts_ns).unwrap_or_else(|i| i);
            if pos < self.decode_cursor {
                if f.pts_ns >= current_time_ns.saturating_sub(250_000_000) {
                    inserted_near_cursor = true;
                } else {
                    self.decode_cursor += 1;
                }
            }
            self.frames.insert(pos, f);
        }
        if inserted_near_cursor { self.seek_to(current_time_ns); }
        self.group_end_ns = self.group_end_ns.max(max_end_pts);
        self.highest_end_pts_ns = Some(self.highest_end_pts_ns.map_or(max_end_pts, |h| h.max(max_end_pts)));
        self.recompute_buffered();
        Ok(Some(max_end_pts))
    }

    /// W3C MSE §3.5.9 coded frame removal: remove `[start_ns, end_ns)` extended to next keyframe.
    pub fn remove_range(&mut self, start_ns: i64, end_ns: i64) {
        if start_ns >= end_ns { return; }
        let mut i = 0;
        while i < self.frames.len() {
            if self.frames[i].pts_ns >= start_ns && self.frames[i].pts_ns < end_ns {
                let mut end = i + 1;
                while end < self.frames.len() && (self.frames[end].pts_ns < end_ns || !self.frames[end].is_keyframe) {
                    end += 1;
                }
                self.remove_slice(i, end);
            } else {
                i += 1;
            }
        }
        self.recompute_buffered();
    }

    pub fn recompute_buffered(&mut self) {
        self.buffered.clear();
        if self.frames.is_empty() { return; }
        let mut spans: Vec<(i64, i64, i64)> = self.frames.iter().map(|f| (f.pts_ns, f.end_pts_ns(), f.duration_ns.max(1))).collect();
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
        self.need_rap = true;
        let (mut best_before, mut first_after) = (None, None);
        for (i, f) in self.frames.iter().enumerate() {
            if f.is_keyframe {
                if f.pts_ns <= target_ns { best_before = Some(i); }
                else if first_after.is_none() { first_after = Some(i); }
            }
        }
        self.decode_cursor = best_before.or(first_after).unwrap_or(self.frames.len());
    }

    pub fn pop_for_decode(&mut self, target_ns: i64) -> Option<(CodedFrame, Option<TrackConfig>)> {
        if self.need_rap {
            if self.decode_cursor >= self.frames.len() { self.seek_to(target_ns); }
            while self.decode_cursor < self.frames.len() && !self.frames[self.decode_cursor].is_keyframe {
                self.decode_cursor += 1;
            }
            if self.decode_cursor >= self.frames.len() { return None; }
            self.need_rap = false;
        }
        if self.decode_cursor >= self.frames.len() { return None; }
        let frame = self.frames[self.decode_cursor].clone();
        self.decode_cursor += 1;
        let cfg = if frame.config_gen != self.active_config_gen {
            self.active_config_gen = frame.config_gen;
            self.configs.get(&frame.config_gen).cloned()
        } else {
            None
        };
        Some((frame, cfg))
    }

    pub fn is_exhausted(&self) -> bool { self.decode_cursor >= self.frames.len() }
}

pub enum SbDemuxer { Fmp4(MseMp4Parser), Webm(WebmStreamParser) }

impl SbDemuxer {
    pub fn new(kind: ContainerKind) -> Self {
        match kind {
            ContainerKind::Fmp4 => Self::Fmp4(MseMp4Parser::new()),
            ContainerKind::Webm => Self::Webm(WebmStreamParser::new()),
        }
    }
    pub fn reset_parser_state(&mut self) {
        match self { Self::Fmp4(p) => p.reset_parser_state(), Self::Webm(p) => p.reset_parser_state() }
    }
}

#[derive(Clone, Debug)]
pub enum PendingSbOp { Append(Vec<u8>), Remove { start_ns: i64, end_ns: i64 } }

pub struct SourceBufferState {
    pub id: u64,
    pub demuxer: SbDemuxer,
    pub mode: AppendMode,
    pub updating: bool,
    pub timestamp_offset_ns: i64,
    pub append_window_start_ns: i64,
    pub append_window_end_ns: i64,
    pub video_track: Option<(u64, TrackBuffer)>,
    pub audio_track: Option<(u64, TrackBuffer)>,
    pub init_received: bool,
    pub max_video_bytes: usize,
    pub max_audio_bytes: usize,
    pub pending_op: Option<PendingSbOp>,
}

impl SourceBufferState {
    pub fn new(id: u64, _mime_type: String, container: ContainerKind, max_video_bytes: usize, max_audio_bytes: usize) -> Self {
        Self {
            id, demuxer: SbDemuxer::new(container), mode: AppendMode::Segments, updating: false,
            timestamp_offset_ns: 0, append_window_start_ns: 0, append_window_end_ns: i64::MAX,
            video_track: None, audio_track: None, init_received: false, max_video_bytes, max_audio_bytes, pending_op: None,
        }
    }

    pub fn buffered(&self) -> Vec<(i64, i64)> {
        match (&self.video_track, &self.audio_track) {
            (Some((_, v)), Some((_, a))) => intersect_ranges(&[&v.buffered, &a.buffered]),
            (Some((_, v)), None) => v.buffered.clone(),
            (None, Some((_, a))) => a.buffered.clone(),
            (None, None) => Vec::new(),
        }
    }

    pub fn seek_to(&mut self, target_ns: i64) {
        if let Some((_, v)) = &mut self.video_track { v.seek_to(target_ns); }
        if let Some((_, a)) = &mut self.audio_track { a.seek_to(target_ns); }
    }

    pub fn remove_range(&mut self, start_ns: i64, end_ns: i64) {
        if let Some((_, v)) = &mut self.video_track { v.remove_range(start_ns, end_ns); }
        if let Some((_, a)) = &mut self.audio_track { a.remove_range(start_ns, end_ns); }
    }

    pub fn push_chunk(&mut self, chunk: &[u8], current_time_ns: i64) -> Result<(bool, Option<i64>, Option<i64>), MseError> {
        let (mut got_init, mut init_dur, mut max_end) = (false, None, None);
        match &mut self.demuxer {
            SbDemuxer::Fmp4(parser) => {
                let events = parser.push(chunk).map_err(map_mp4_err)?;
                for ev in events {
                    match ev {
                        MseParseEvent::InitSegment(init) => {
                            got_init = true;
                            self.init_received = true;
                            if let Some(d) = init_duration_ns_mp4(&init) { init_dur = Some(d); }
                            self.apply_mp4_init(&init);
                        }
                        MseParseEvent::Sidx { .. } => {}
                        MseParseEvent::Samples(samples) => {
                            let (mut vf, mut af) = (Vec::new(), Vec::new());
                            let v_id = self.video_track.as_ref().map(|(id, _)| *id);
                            let a_id = self.audio_track.as_ref().map(|(id, _)| *id);
                            let v_gen = self.video_track.as_ref().map_or(1, |(_, t)| t.current_config_gen);
                            let a_gen = self.audio_track.as_ref().map_or(1, |(_, t)| t.current_config_gen);
                            for s in samples {
                                let tid = u64::from(s.track_id);
                                if Some(tid) == v_id {
                                    vf.push(CodedFrame {
                                        dts_ns: s.dts_ns, pts_ns: s.pts_ns, duration_ns: s.duration_ns,
                                        discard_padding_ns: 0, is_keyframe: s.is_keyframe, config_gen: v_gen, bytes: s.bytes,
                                    });
                                } else if Some(tid) == a_id {
                                    af.push(CodedFrame {
                                        dts_ns: s.dts_ns, pts_ns: s.pts_ns, duration_ns: s.duration_ns,
                                        discard_padding_ns: 0, is_keyframe: true, config_gen: a_gen, bytes: s.bytes,
                                    });
                                }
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
                            self.init_received = true;
                            if let Some(d) = init.duration_ns.filter(|&d| d > 0) { init_dur = Some(d); }
                            self.apply_webm_init(&init);
                        }
                        WebmEvent::Packet(pkt) => {
                            let v_id = self.video_track.as_ref().map(|(id, _)| *id);
                            let a_id = self.audio_track.as_ref().map(|(id, _)| *id);
                            let v_gen = self.video_track.as_ref().map_or(1, |(_, t)| t.current_config_gen);
                            let a_gen = self.audio_track.as_ref().map_or(1, |(_, t)| t.current_config_gen);
                            if Some(pkt.track_number) == v_id {
                                vf.push(CodedFrame {
                                    dts_ns: pkt.pts_ns, pts_ns: pkt.pts_ns, duration_ns: pkt.duration_ns,
                                    discard_padding_ns: pkt.discard_padding_ns, is_keyframe: pkt.is_keyframe,
                                    config_gen: v_gen, bytes: pkt.bytes,
                                });
                            } else if Some(pkt.track_number) == a_id {
                                af.push(CodedFrame {
                                    dts_ns: pkt.pts_ns, pts_ns: pkt.pts_ns, duration_ns: pkt.duration_ns,
                                    discard_padding_ns: pkt.discard_padding_ns, is_keyframe: true,
                                    config_gen: a_gen, bytes: pkt.bytes,
                                });
                            }
                        }
                    }
                }
                self.flush_track_batches(&mut vf, &mut af, current_time_ns, &mut max_end)?;
            }
        }
        Ok((got_init, init_dur, max_end))
    }

    fn flush_track_batches(
        &mut self, vf: &mut Vec<CodedFrame>, af: &mut Vec<CodedFrame>,
        current_time_ns: i64, max_end: &mut Option<i64>,
    ) -> Result<(), MseError> {
        let (mode, off, ws, we) = (self.mode, self.timestamp_offset_ns, self.append_window_start_ns, self.append_window_end_ns);
        if !vf.is_empty() {
            if let Some((_, vt)) = &mut self.video_track {
                if let Some(end) = vt.append_frames(std::mem::take(vf), mode, off, ws, we, current_time_ns)? {
                    *max_end = Some(max_end.map_or(end, |m| m.max(end)));
                }
            }
        }
        if !af.is_empty() {
            if let Some((_, at)) = &mut self.audio_track {
                if let Some(end) = at.append_frames(std::mem::take(af), mode, off, ws, we, current_time_ns)? {
                    *max_end = Some(max_end.map_or(end, |m| m.max(end)));
                }
            }
        }
        Ok(())
    }

    fn upsert_video(&mut self, tid: u64, cfg: VideoCodecConfig) {
        let max_v = self.max_video_bytes;
        let (id_slot, tb) = self.video_track.get_or_insert_with(|| (tid, TrackBuffer::new(TrackKind::Video, max_v)));
        *id_slot = tid;
        tb.set_config(TrackConfig::Video(cfg));
    }

    fn upsert_audio(&mut self, tid: u64, cfg: AudioCodecConfig) {
        let max_a = self.max_audio_bytes;
        let (id_slot, tb) = self.audio_track.get_or_insert_with(|| (tid, TrackBuffer::new(TrackKind::Audio, max_a)));
        *id_slot = tid;
        tb.set_config(TrackConfig::Audio(cfg));
    }

    fn apply_mp4_init(&mut self, init: &MseInitSegment) {
        for tr in &init.tracks {
            let tid = u64::from(tr.id);
            match &tr.codec {
                MseTrackCodec::Video { codec, width, height, color } => {
                    if let Some(cfg) = mp4_video_config(codec, *width, *height, *color) { self.upsert_video(tid, cfg); }
                }
                MseTrackCodec::Aac(aac) => self.upsert_audio(tid, AudioCodecConfig {
                    codec: AudioCodecKind::Aac, sample_rate: aac.sample_rate, channels: aac.channels,
                    pre_skip_frames: 0, output_gain_q8: 0, extra_data: aac.config.clone(),
                }),
                MseTrackCodec::Opus(opus) => self.upsert_audio(tid, AudioCodecConfig {
                    codec: AudioCodecKind::Opus, sample_rate: 48_000, channels: opus.channels.max(1),
                    pre_skip_frames: u32::from(opus.pre_skip), output_gain_q8: opus.output_gain, extra_data: opus.dops.clone(),
                }),
                MseTrackCodec::Pcm(pcm) => self.upsert_audio(tid, AudioCodecConfig {
                    codec: AudioCodecKind::Pcm, sample_rate: pcm.rate, channels: pcm.channels as u8,
                    pre_skip_frames: 0, output_gain_q8: 0, extra_data: Vec::new(),
                }),
                MseTrackCodec::Unsupported(_) => {}
            }
        }
    }

    fn apply_webm_init(&mut self, init: &WebmInitSegment) {
        for tr in &init.tracks {
            let tid = tr.track_number;
            match tr.codec {
                WebmCodec::Vp9 | WebmCodec::Av1 => {
                    let (w, h) = (tr.pixel_width.max(2), tr.pixel_height.max(2));
                    let color = tr.color.map_or_else(|| VideoColorSpace::guess(w, h), |c| webm_color_space(c, w, h));
                    let bit_depth = tr.color.map_or(8, |c| if c.bits_per_channel == 10 { 10 } else { 8 });
                    self.upsert_video(tid, VideoCodecConfig {
                        codec: if tr.codec == WebmCodec::Vp9 { VideoCodecKind::Vp9 } else { VideoCodecKind::Av1 },
                        width: w, height: h, bit_depth, color, extra_data: tr.codec_private.clone(), nal_length_size: 0,
                    });
                }
                WebmCodec::Opus => {
                    let (pre_skip, gain) = parse_opus_head_meta(&tr.codec_private, tr.codec_delay_ns);
                    self.upsert_audio(tid, AudioCodecConfig {
                        codec: AudioCodecKind::Opus, sample_rate: 48_000, channels: tr.channels.max(1),
                        pre_skip_frames: pre_skip, output_gain_q8: gain, extra_data: tr.codec_private.clone(),
                    });
                }
                WebmCodec::Vorbis => self.upsert_audio(tid, AudioCodecConfig {
                    codec: AudioCodecKind::Vorbis, sample_rate: tr.sampling_frequency.max(8_000), channels: tr.channels.max(1),
                    pre_skip_frames: 0, output_gain_q8: 0, extra_data: tr.codec_private.clone(),
                }),
                WebmCodec::Vp8 | WebmCodec::Other => {}
            }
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
}

impl MediaSourceState {
    pub fn new(id: u64, max_video_bytes: usize, max_audio_bytes: usize) -> Self {
        Self {
            id, ready_state: MediaSourceReadyState::Closed, duration_ns: None, attached_media: None,
            source_buffers: Vec::new(), max_video_bytes, max_audio_bytes, live_seekable_range: None,
        }
    }

    pub fn all_inits_received(&self) -> bool {
        !self.source_buffers.is_empty() && self.source_buffers.iter().all(|sb| sb.init_received)
    }

    /// W3C MSE §2.4.4 buffered range intersection across all active SourceBuffers.
    pub fn buffered_intersection(&self) -> Vec<(i64, i64)> {
        if self.source_buffers.is_empty() { return Vec::new(); }
        let mut per_sb: Vec<Vec<(i64, i64)>> = self.source_buffers.iter().map(|sb| sb.buffered()).collect();
        if per_sb.iter().any(|r| r.is_empty()) { return Vec::new(); }
        if self.ready_state == MediaSourceReadyState::Ended {
            let max_end = per_sb.iter().filter_map(|r| r.last().map(|&(_, e)| e)).max().unwrap_or(0);
            for r in &mut per_sb {
                if let Some(last) = r.last_mut() { last.1 = last.1.max(max_end); }
            }
        }
        let refs: Vec<&[(i64, i64)]> = per_sb.iter().map(|v| v.as_slice()).collect();
        intersect_ranges(&refs)
    }

    pub fn highest_buffered_end_ns(&self) -> Option<i64> {
        self.source_buffers.iter().filter_map(|sb| sb.buffered().last().map(|&(_, e)| e)).max()
    }

    pub fn seek_all(&mut self, target_ns: i64) {
        for sb in &mut self.source_buffers { sb.seek_to(target_ns); }
    }

    pub fn has_video(&self) -> bool { self.source_buffers.iter().any(|sb| sb.video_track.is_some()) }
    pub fn has_audio(&self) -> bool { self.source_buffers.iter().any(|sb| sb.audio_track.is_some()) }

    pub fn video_dimensions(&self) -> Option<(u32, u32)> {
        for sb in &self.source_buffers {
            if let Some((_, vt)) = &sb.video_track {
                if let Some(TrackConfig::Video(cfg)) = vt.configs.get(&vt.current_config_gen) {
                    return Some((cfg.width, cfg.height));
                }
            }
        }
        None
    }

    /// Feed compressed video/audio packets from this MediaSource into `session`, handling
    /// ABR config switches, H.264/HEVC Annex-B conversion, and EOS signaling.
    pub fn feed_decoder(
        &mut self,
        session: &mut dyn MediaDecoderSession,
        target_ns: i64,
        video_eos_sent: &mut bool,
        audio_eos_sent: &mut bool,
    ) -> Result<(), String> {
        let (mut all_v_done, mut all_a_done) = (true, true);
        for sb in &mut self.source_buffers {
            if let Some((_, vt)) = &mut sb.video_track {
                while session.wants_video_input() {
                    let Some((frame, cfg)) = vt.pop_for_decode(target_ns) else { break };
                    if let Some(TrackConfig::Video(vc)) = cfg {
                        session.configure_video(vc, frame.config_gen).map_err(|e| e.to_string())?;
                    }
                    let cur_vc = match vt.configs.get(&frame.config_gen) {
                        Some(TrackConfig::Video(vc)) => Some(vc),
                        _ => None,
                    };
                    session.push_video(coded_frame_to_video_packet(&frame, cur_vc)).map_err(|e| e.to_string())?;
                }
                all_v_done &= vt.is_exhausted();
            }
            if let Some((_, at)) = &mut sb.audio_track {
                while session.wants_audio_input() {
                    let Some((frame, cfg)) = at.pop_for_decode(target_ns) else { break };
                    if let Some(TrackConfig::Audio(ac)) = cfg {
                        session.configure_audio(ac, frame.config_gen).map_err(|e| e.to_string())?;
                    }
                    session.push_audio(coded_frame_to_audio_packet(&frame)).map_err(|e| e.to_string())?;
                }
                all_a_done &= at.is_exhausted();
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

pub fn intersect_ranges(lists: &[&[(i64, i64)]]) -> Vec<(i64, i64)> {
    let Some((&first, rest)) = lists.split_first() else { return Vec::new() };
    let mut acc = first.to_vec();
    for &other in rest {
        let mut next = Vec::new();
        let (mut i, mut j) = (0, 0);
        while i < acc.len() && j < other.len() {
            let (lo, hi) = (acc[i].0.max(other[j].0), acc[i].1.min(other[j].1));
            if lo < hi { next.push((lo, hi)); }
            if acc[i].1 < other[j].1 { i += 1; } else { j += 1; }
        }
        acc = next;
    }
    acc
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

pub fn coded_frame_to_audio_packet(frame: &CodedFrame) -> EncodedAudioPacket {
    EncodedAudioPacket {
        pts_ns: frame.pts_ns, duration_ns: frame.duration_ns,
        discard_padding_ns: frame.discard_padding_ns, config_gen: frame.config_gen, bytes: frame.bytes.clone(),
    }
}

/// Sniff a progressive `<video src>` / `<audio src>` payload into an internal ended `MediaSourceState`.
pub fn build_progressive_ms(bytes: &[u8], max_v: usize, max_a: usize) -> Result<MediaSourceState, MseError> {
    let mut ms = MediaSourceState::new(0, max_v, max_a);
    ms.ready_state = MediaSourceReadyState::Open;
    if bytes.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        let mut sb = SourceBufferState::new(1, "video/webm".into(), ContainerKind::Webm, max_v, max_a);
        let (_, dur, max_end) = sb.push_chunk(bytes, 0)?;
        ms.duration_ns = dur.or(max_end);
        ms.source_buffers.push(sb);
        ms.ready_state = MediaSourceReadyState::Ended;
        return Ok(ms);
    }
    if bytes.get(4..8) == Some(b"ftyp") {
        let mut sb = SourceBufferState::new(1, "video/mp4".into(), ContainerKind::Fmp4, max_v, max_a);
        match sb.push_chunk(bytes, 0) {
            Ok((_, dur, max_end)) if !sb.buffered().is_empty() => {
                ms.duration_ns = dur.or(max_end);
                ms.source_buffers.push(sb);
                ms.ready_state = MediaSourceReadyState::Ended;
                return Ok(ms);
            }
            Err(MseError::Encrypted) => return Err(MseError::Encrypted),
            _ => {}
        }
        if let Ok(index) = makepad_mp4_index::parse_file(bytes) {
            let mut sb = SourceBufferState::new(1, "video/mp4".into(), ContainerKind::Fmp4, max_v, max_a);
            let mut vt = TrackBuffer::new(TrackKind::Video, max_v);
            let (kind, nls) = match &index.codec {
                makepad_mp4_index::VideoCodec::H264 { nal_length_size, .. } => (VideoCodecKind::H264, *nal_length_size),
                makepad_mp4_index::VideoCodec::Hevc { nal_length_size, .. } => (VideoCodecKind::Hevc, *nal_length_size),
                makepad_mp4_index::VideoCodec::Other(s) => return Err(MseError::Malformed(format!("unsupported mp4 codec {s}"))),
            };
            let gen = vt.set_config(TrackConfig::Video(VideoCodecConfig {
                codec: kind, width: index.width, height: index.height, bit_depth: 8,
                color: VideoColorSpace::guess(index.width, index.height),
                extra_data: makepad_mp4_index::parameter_sets_annex_b(&index.codec), nal_length_size: nls,
            }));
            let mut frames = Vec::with_capacity(index.samples.len());
            for (i, s) in index.samples.iter().enumerate() {
                let (start, end) = (s.offset as usize, (s.offset as usize).saturating_add(s.size as usize));
                if end > bytes.len() { break; }
                let next_pts = index.samples.get(i + 1).map_or(index.duration_100ns, |n| n.pts_100ns);
                frames.push(CodedFrame {
                    dts_ns: s.dts_100ns * 100, pts_ns: s.pts_100ns * 100,
                    duration_ns: ((next_pts - s.pts_100ns).max(1)) * 100, discard_padding_ns: 0,
                    is_keyframe: s.sync, config_gen: gen, bytes: bytes[start..end].to_vec(),
                });
            }
            let _ = vt.append_frames(frames, AppendMode::Segments, 0, 0, i64::MAX, 0)?;
            sb.video_track = Some((1, vt));
            sb.init_received = true;
            ms.duration_ns = Some(index.duration_100ns * 100);
            ms.source_buffers.push(sb);
            ms.ready_state = MediaSourceReadyState::Ended;
            return Ok(ms);
        }
    }
    let audio_kind = if bytes.starts_with(b"fLaC") { Some(AudioCodecKind::Flac) }
        else if bytes.starts_with(b"ID3") || (bytes.len() >= 2 && bytes[0] == 0xFF && (bytes[1] & 0xE0) == 0xE0) { Some(AudioCodecKind::Mp3) }
        else if bytes.starts_with(b"OggS") { Some(AudioCodecKind::Vorbis) }
        else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WAVE") { Some(AudioCodecKind::Pcm) }
        else { None };
    let Some(codec) = audio_kind else { return Err(MseError::Malformed("unrecognized progressive media container".into())) };
    let mut sb = SourceBufferState::new(1, "audio/mpeg".into(), ContainerKind::Fmp4, max_v, max_a);
    let mut at = TrackBuffer::new(TrackKind::Audio, max_a);
    let gen = at.set_config(TrackConfig::Audio(AudioCodecConfig {
        codec, sample_rate: 48_000, channels: 2, pre_skip_frames: 0, output_gain_q8: 0, extra_data: Vec::new(),
    }));
    let _ = at.append_frames(vec![CodedFrame {
        dts_ns: 0, pts_ns: 0, duration_ns: NS_PER_SEC, discard_padding_ns: 0,
        is_keyframe: true, config_gen: gen, bytes: bytes.to_vec(),
    }], AppendMode::Segments, 0, 0, i64::MAX, 0)?;
    sb.audio_track = Some((1, at));
    sb.init_received = true;
    ms.duration_ns = Some(NS_PER_SEC);
    ms.source_buffers.push(sb);
    ms.ready_state = MediaSourceReadyState::Ended;
    Ok(ms)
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

fn mp4_video_config(codec: &MseVideoCodec, width: u32, height: u32, color: Option<ColorBox>) -> Option<VideoCodecConfig> {
    let cs = color.map_or_else(
        || VideoColorSpace::guess(width, height),
        |c| VideoColorSpace::from_h273(c.primaries, c.transfer, c.matrix, c.full_range, width, height),
    );
    match codec {
        MseVideoCodec::H264 { nal_length_size, .. } => Some(VideoCodecConfig {
            codec: VideoCodecKind::H264, width, height, bit_depth: 8, color: cs,
            extra_data: codec.parameter_sets_annex_b(), nal_length_size: *nal_length_size,
        }),
        MseVideoCodec::Hevc { nal_length_size, .. } => Some(VideoCodecConfig {
            codec: VideoCodecKind::Hevc, width, height, bit_depth: 8, color: cs,
            extra_data: codec.parameter_sets_annex_b(), nal_length_size: *nal_length_size,
        }),
        MseVideoCodec::Vp9(vp9) => {
            let cs = if color.is_some() { cs } else {
                VideoColorSpace::from_h273(
                    u16::from(vp9.colour_primaries), u16::from(vp9.transfer_characteristics),
                    u16::from(vp9.matrix_coefficients), vp9.full_range, width, height,
                )
            };
            Some(VideoCodecConfig {
                codec: VideoCodecKind::Vp9, width, height, bit_depth: vp9.bit_depth, color: cs,
                extra_data: vp9.vpcc_payload.clone(), nal_length_size: 0,
            })
        }
        MseVideoCodec::Av1(av1) => Some(VideoCodecConfig {
            codec: VideoCodecKind::Av1, width, height, bit_depth: av1.bit_depth, color: cs,
            extra_data: av1.config_obus.clone(), nal_length_size: 0,
        }),
        MseVideoCodec::Other(_) => None,
    }
}

fn webm_color_space(c: WebmColor, width: u32, height: u32) -> VideoColorSpace {
    VideoColorSpace::from_h273(u16::from(c.primaries), u16::from(c.transfer), u16::from(c.matrix_coefficients), c.range == 2, width, height)
}

fn parse_opus_head_meta(codec_private: &[u8], codec_delay_ns: u64) -> (u32, i16) {
    if codec_private.len() >= 18 && &codec_private[0..8] == b"OpusHead" {
        return (
            u32::from(u16::from_le_bytes([codec_private[10], codec_private[11]])),
            i16::from_le_bytes([codec_private[16], codec_private[17]]),
        );
    }
    (((u128::from(codec_delay_ns) * 48_000) / 1_000_000_000) as u32, 0)
}
