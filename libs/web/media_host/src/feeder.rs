#![forbid(unsafe_code)]

//! Autonomous playback on the media worker. The page publishes what it buffered as a
//! [`CodedSnapshot`] (an O(1) clone of its `FrameIndex` roots) after every append, removal or end
//! of stream. The worker reads coded frames from the newest snapshot itself, decodes video as far
//! as the placement's sink gives credit and audio to a lead of [`AUDIO_LEAD_NS`], and publishes
//! pictures in presentation order. The page thread is never on the data path: a long script or
//! layout task stalls neither pictures nor sound.
//!
//! The worker sleeps between steps. It wakes for a new snapshot, a new playback or pacing (from
//! the control end), returned sink credit, or when the audio it queued runs down to
//! [`AUDIO_LOW_NS`]; never more than four times a second for audio alone, and not at all while
//! paused with everything decoded.

use crate::reorder::PresentationOrder;
use crate::sink::SurfaceSink;
use makepad_lock_free::{triple_buffer, Reader, Writer};
use makepad_web_types::media::{
    MediaDecodeError, SinkClockMode, VideoFrameStamp, VideoFrameSurface, VideoSinkRefusal, VideoSurfaceSink,
};
use makepad_web_types::media_store::{CodedFrame, FrameIndex};
use std::collections::VecDeque;
use std::sync::Arc;

/// Decoded audio the worker keeps queued ahead of the output.
pub const AUDIO_LEAD_NS: i64 = 1_500_000_000;
/// The queued audio at which the worker wakes to top it up.
pub const AUDIO_LOW_NS: i64 = 500_000_000;
/// The shortest sleep while only audio needs topping up: at most four wakes a second.
pub const IDLE_WAKE_NS: u64 = 250_000_000;
/// The most pictures a stream can hold back to put them in presentation order: the frames of the
/// largest H.264 and HEVC decoded picture buffer.
pub const REORDER_DEPTH: usize = 16;
/// Packets inside the video decoder at once. A decoder that puts its pictures in order itself gives the
/// first only once it has [`REORDER_DEPTH`] more, so fewer would wait for it forever.
pub const DECODER_DEPTH: usize = REORDER_DEPTH + 8;

/// The coded media a page has buffered, as one consistent cut. Cloning is O(1).
pub struct CodedSnapshot<C> {
    pub revision: u64,
    pub video: FrameIndex<C>,
    pub audio: FrameIndex<C>,
    /// No frame will be appended after these (MSE `endOfStream`, or the end of a file).
    pub ended: bool,
}

impl<C> Clone for CodedSnapshot<C> {
    fn clone(&self) -> Self {
        Self { revision: self.revision, video: self.video.clone(), audio: self.audio.clone(), ended: self.ended }
    }
}

impl<C> Default for CodedSnapshot<C> {
    fn default() -> Self {
        Self { revision: 0, video: FrameIndex::default(), audio: FrameIndex::default(), ended: false }
    }
}

/// The page's end of the snapshot handoff. Publishing never waits; the snapshot it replaces is
/// dropped here, on the page thread, where its storage is charged.
pub struct CodedSource<C> {
    writer: Writer<CodedSnapshot<C>>,
    wake: Arc<dyn Fn() + Send + Sync>,
}

impl<C: Send + Sync> CodedSource<C> {
    pub fn publish(&mut self, snapshot: CodedSnapshot<C>) {
        self.writer.publish(snapshot);
        (self.wake)();
    }
}

/// A page's snapshot handoff to one worker; `wake` reaches the worker.
pub fn coded_source<C: Send + Sync>(wake: Arc<dyn Fn() + Send + Sync>) -> (CodedSource<C>, Reader<CodedSnapshot<C>>) {
    let (writer, reader) = triple_buffer(CodedSnapshot::default());
    (CodedSource { writer, wake }, reader)
}

/// A read position in one track that survives new snapshots: frames are found again by decode
/// time, so appends and removals around the position never move it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TrackCursor {
    /// The decode time of the last frame fed, and how many fed frames share it.
    last: Option<(i64, usize)>,
}

impl TrackCursor {
    /// Positions the cursor at the random access point for `target_ns`: the keyframe at or
    /// before the first frame (in decode order) that covers it. `false` while nothing buffered
    /// covers the target.
    pub fn seek<C>(&mut self, index: &FrameIndex<C>, target_ns: i64) -> bool {
        let Some(covering) = index.first_overlap(target_ns, target_ns.saturating_add(1), false) else {
            return false;
        };
        let key = index.preceding_key(covering);
        self.last = (key > 0).then(|| {
            let before = &index[key - 1];
            (before.dts_ns, 1 + Self::same_dts_before(index, key - 1))
        });
        true
    }

    fn same_dts_before<C>(index: &FrameIndex<C>, rank: usize) -> usize {
        let dts = index[rank].dts_ns;
        rank - index.lower_bound(dts)
    }

    fn rank<C>(&self, index: &FrameIndex<C>) -> usize {
        self.last.map_or(0, |(dts, fed)| index.lower_bound(dts) + fed)
    }

    /// The next frame to feed, if the snapshot has it.
    pub fn peek<'a, C>(&self, index: &'a FrameIndex<C>) -> Option<&'a CodedFrame> {
        let rank = self.rank(index);
        (rank < index.len()).then(|| &index[rank])
    }

    pub fn advance(&mut self, fed: &CodedFrame) {
        self.last = Some(match self.last {
            Some((dts, n)) if dts == fed.dts_ns => (dts, n + 1),
            _ => (fed.dts_ns, 1),
        });
    }
}

/// The decoders and the audio output of one placement, as the worker drives them.
pub trait PlaybackDecoder {
    /// Decodes one video frame. Pictures that come out (in any order) go to `out`.
    fn push_video(&mut self, frame: &CodedFrame, out: &mut Vec<VideoFrameSurface>) -> Result<(), MediaDecodeError>;
    /// Takes the presentation times of the frames that the last push settled without a picture.
    fn take_lost_video(&mut self, _out: &mut Vec<i64>) {}
    /// Takes the pictures a decoder finished since the last call: a platform decoder gives a
    /// picture some time after the push that fed it. `true` while pushed frames have not come
    /// out yet, so the worker looks again soon.
    fn collect_video(&mut self, _out: &mut Vec<VideoFrameSurface>) -> Result<bool, MediaDecodeError> {
        Ok(false)
    }
    /// Ends the video input and takes every picture the decoder still holds.
    fn finish_video(&mut self, out: &mut Vec<VideoFrameSurface>) -> Result<(), MediaDecodeError>;
    /// Drops what the video decoder holds, for a new playback.
    fn reset_video(&mut self);
    /// Decodes one audio frame into the output. `Ok(false)` when the output has no room: the
    /// frame was not taken.
    fn push_audio(&mut self, frame: &CodedFrame) -> Result<bool, MediaDecodeError>;
    /// The audio track ended: what is queued plays out and the clock reports the end. `false`
    /// while decoded audio still waits for room in the output; the worker asks again later.
    fn finish_audio(&mut self) -> Result<bool, MediaDecodeError>;
    /// Drops queued audio for a new playback of seek generation `generation` starting at `target_ns`.
    fn reset_audio(&mut self, generation: u64, target_ns: i64);
    /// Decoded audio still ahead of the output, in media nanoseconds.
    fn audio_queued_ns(&self) -> i64;
}

/// The first look at a decoder that still holds pushed frames, and the longest gap between looks.
pub const PICTURE_POLL_FIRST_NS: u64 = 1_000_000;
pub const PICTURE_POLL_MAX_NS: u64 = 32_000_000;
/// How long a decoder that gives nothing is looked at before only a wake brings the worker back.
pub const PICTURE_POLL_LIMIT_NS: u64 = 1_000_000_000;

/// What the worker did, for tests and diagnostics.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PlaybackStats {
    pub steps: u64,
    pub video_fed: u64,
    pub audio_fed: u64,
    /// Pictures published to the sink.
    pub published: u64,
    /// Decoded pictures before a seek target, never published.
    pub preroll_dropped: u64,
    /// Pictures of an earlier playback dropped before publishing.
    pub stale_dropped: u64,
    /// Steps that only looked for pictures a decoder still held.
    pub polls: u64,
}

/// When to run the next step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NextStep {
    /// Only a wake (snapshot, control, credit) brings more work.
    Wait,
    /// At this host time, unless woken earlier.
    At(u64),
}

impl NextStep {
    fn sooner(self, at: Option<u64>) -> Self {
        match (self, at) {
            (NextStep::At(a), Some(b)) => NextStep::At(a.min(b)),
            (NextStep::Wait, Some(b)) => NextStep::At(b),
            (step, None) => step,
        }
    }
}

/// Pictures on their way from a decoder to a placement's sink. They leave in presentation order,
/// stamped for the sink's current playback with the seek generation they were decoded for;
/// pictures that end before the playback's start (preroll) never leave. What the sink has no room
/// for waits here, never published, so a new playback is the only thing that drops it.
pub struct SinkPublisher {
    sink: SurfaceSink,
    order: PresentationOrder<(u64, u32, VideoFrameSurface)>,
    held: VecDeque<(VideoFrameStamp, u32, Arc<VideoFrameSurface>)>,
    playback: VideoFrameStamp,
    epoch: u64,
    /// The playback's start; pictures that end before it are preroll.
    target_ns: i64,
    next_presentation_id: u64,
    published: u64,
    preroll_dropped: u64,
    stale_dropped: u64,
}

impl SinkPublisher {
    pub fn new(mut sink: SurfaceSink) -> Self {
        let (playback, epoch, target_ns) = sink.playback_start();
        Self {
            sink, order: PresentationOrder::new(REORDER_DEPTH), held: VecDeque::new(), playback, epoch, target_ns,
            next_presentation_id: 0, published: 0, preroll_dropped: 0, stale_dropped: 0,
        }
    }

    pub fn sink(&mut self) -> &mut SurfaceSink {
        &mut self.sink
    }

    pub fn playback(&self) -> VideoFrameStamp {
        self.playback
    }

    pub(crate) fn epoch(&self) -> u64 {
        self.epoch
    }

    pub fn target_ns(&self) -> i64 {
        self.target_ns
    }

    /// Follows a load, seek or reconfiguration the control end started: what is on order or held
    /// belongs to the playback before. `true` when one started.
    pub fn follow(&mut self) -> bool {
        let (playback, epoch, target_ns) = self.sink.playback_start();
        if epoch == self.epoch {
            return false;
        }
        (self.playback, self.epoch, self.target_ns) = (playback, epoch, target_ns);
        self.clear();
        true
    }

    /// Drops what is on order and held: the decoder starts over (a seek).
    pub fn clear(&mut self) {
        self.stale_dropped += (self.order.clear() + self.held.len()) as u64;
        self.held.clear();
        self.next_presentation_id = 0;
    }

    /// A packet of presentation time `pts_ns` went into the decoder.
    pub fn submitted(&mut self, pts_ns: i64) {
        self.order.submitted(pts_ns);
    }

    /// The packet of `pts_ns` gave a picture the caller dropped: nothing waits for it.
    pub fn skipped(&mut self, pts_ns: i64) {
        self.order.forget(pts_ns);
    }

    /// A picture decoded for seek generation `seek_gen` came out of the decoder.
    pub fn decoded(&mut self, seek_gen: u64, picture: VideoFrameSurface) {
        self.decoded_with_config(seek_gen, self.playback.config_gen, picture);
    }

    /// A seamless track switch can be decoded ahead of the last picture of the old
    /// format. Carry the actual decoder configuration through reordering and credit waits.
    pub(crate) fn decoded_with_config(&mut self, seek_gen: u64, config_gen: u32, picture: VideoFrameSurface) {
        self.order.decoded(picture.pts_ns, (seek_gen, config_gen, picture));
    }

    /// Releases what nothing can precede any more; `horizon_ns` is the decode time of the next
    /// packet to go in.
    pub fn release(&mut self, horizon_ns: i64) {
        self.leave(Some(horizon_ns));
    }

    /// The decoder was drained: everything leaves, in order.
    pub fn drain(&mut self) {
        self.leave(None);
    }

    fn leave(&mut self, horizon_ns: Option<i64>) {
        let (target, playback) = (self.target_ns, self.playback);
        let (held, preroll, next_id) = (&mut self.held, &mut self.preroll_dropped, &mut self.next_presentation_id);
        let mut take = |_: i64, (seek_gen, config_gen, frame): (u64, u32, VideoFrameSurface)| {
            if frame.pts_ns.saturating_add(frame.duration_ns.max(1)) <= target {
                *preroll += 1;
                return;
            }
            held.push_back((VideoFrameStamp { seek_gen, presentation_id: *next_id, ..playback }, config_gen, Arc::new(frame)));
            *next_id += 1;
        };
        match horizon_ns {
            Some(horizon_ns) => self.order.release(horizon_ns, &mut take),
            None => self.order.drain(&mut take),
        }
        self.publish_held();
    }

    /// Hands held pictures to the sink, in order, while it takes them.
    pub fn publish_held(&mut self) {
        while let Some((stamp, config_gen, frame)) = self.held.pop_front() {
            match self.sink.publish_at(self.epoch, stamp, config_gen, frame) {
                Ok(()) => self.published += 1,
                Err(VideoSinkRefusal::Full(frame)) => {
                    self.held.push_front((stamp, config_gen, frame));
                    return;
                }
                Err(VideoSinkRefusal::Stale(_)) => self.stale_dropped += 1,
            }
        }
    }

    /// The decoder has no further picture for seek generation `seek_gen` of the playback.
    pub fn finish(&mut self, seek_gen: u64) {
        self.sink.finish_at(self.epoch, VideoFrameStamp { seek_gen, ..self.playback });
    }

    /// Pictures the sink had no room for yet.
    pub fn held(&self) -> usize {
        self.held.len()
    }

    /// Packets inside the decoder.
    pub fn inside(&self) -> usize {
        self.order.inside()
    }

    pub(crate) fn decode_credit(&self) -> usize {
        // A refused picture already armed a wake. Give it the returned
        // slot before a second credit probe can disarm that wake.
        if !self.held.is_empty() { return 0; }
        self.sink.decode_credit(self.order.held())
    }

    /// Published, preroll dropped and stale dropped pictures.
    pub fn counts(&self) -> (u64, u64, u64) {
        (self.published, self.preroll_dropped, self.stale_dropped)
    }
}

/// One placement's autonomous playback.
pub struct AutonomousPlayback<C, D: PlaybackDecoder> {
    decoder: D,
    publisher: SinkPublisher,
    snapshots: Reader<CodedSnapshot<C>>,
    video: TrackCursor,
    audio: TrackCursor,
    /// The decode time of the last video frame fed.
    last_video_dts: Option<i64>,
    /// The cursors found the playback's start in a snapshot.
    positioned: bool,
    video_finished: bool,
    audio_finished: bool,
    decoded: Vec<VideoFrameSurface>,
    lost: Vec<i64>,
    /// Pictures taken from the decoder after their push returned.
    collected: u64,
    /// The gap to the next look at a decoder that still holds frames, and how long it gave nothing.
    poll_ns: u64,
    quiet_ns: u64,
    stats: PlaybackStats,
}

impl<C: Send + Sync, D: PlaybackDecoder> AutonomousPlayback<C, D> {
    /// The audio output starts at the sink's playback.
    pub fn new(mut decoder: D, sink: SurfaceSink, snapshots: Reader<CodedSnapshot<C>>) -> Self {
        let publisher = SinkPublisher::new(sink);
        decoder.reset_audio(publisher.playback().seek_gen, publisher.target_ns());
        Self {
            decoder, publisher, snapshots, video: TrackCursor::default(),
            audio: TrackCursor::default(), last_video_dts: None, positioned: false, video_finished: false,
            audio_finished: false, decoded: Vec::new(), lost: Vec::new(), collected: 0, poll_ns: PICTURE_POLL_FIRST_NS, quiet_ns: 0,
            stats: PlaybackStats::default(),
        }
    }

    pub fn stats(&self) -> PlaybackStats {
        let (published, preroll_dropped, stale_dropped) = self.publisher.counts();
        PlaybackStats { published, preroll_dropped, stale_dropped, ..self.stats }
    }

    pub fn decoder(&self) -> &D {
        &self.decoder
    }

    pub fn decoder_mut(&mut self) -> &mut D {
        &mut self.decoder
    }

    /// Follows a load, seek or reconfiguration the control end started.
    fn follow_playback(&mut self) {
        if !self.publisher.follow() {
            return;
        }
        let (playback, target_ns) = (self.publisher.playback(), self.publisher.target_ns());
        self.decoder.reset_video();
        self.decoder.reset_audio(playback.seek_gen, target_ns);
        (self.positioned, self.video_finished, self.audio_finished, self.last_video_dts) = (false, false, false, None);
        (self.poll_ns, self.quiet_ns) = (PICTURE_POLL_FIRST_NS, 0);
    }

    /// The decode time of the next frame to go in.
    fn horizon(&self, snapshot: &CodedSnapshot<C>) -> i64 {
        match self.video.peek(&snapshot.video) {
            Some(next) => next.dts_ns,
            None if snapshot.ended => i64::MAX,
            // The next frame is not appended yet; its decode time follows the last one fed.
            None => self.last_video_dts.map_or(i64::MIN, |dts| dts.saturating_add(1)),
        }
    }

    fn take_decoded(&mut self) {
        let seek_gen = self.publisher.playback().seek_gen;
        for picture in self.decoded.drain(..) {
            self.publisher.decoded(seek_gen, picture);
        }
    }

    /// Takes what the decoder finished since the last step. `true` while it holds more.
    fn collect_video(&mut self, snapshot: &CodedSnapshot<C>) -> Result<bool, MediaDecodeError> {
        let holding = self.decoder.collect_video(&mut self.decoded)?;
        if !self.decoded.is_empty() {
            self.collected += self.decoded.len() as u64;
            (self.poll_ns, self.quiet_ns) = (PICTURE_POLL_FIRST_NS, 0);
            self.take_decoded();
            self.publisher.release(self.horizon(snapshot));
        }
        Ok(holding)
    }

    fn feed_video(&mut self, snapshot: &CodedSnapshot<C>) -> Result<(), MediaDecodeError> {
        while self.publisher.held() == 0 && self.publisher.sink().credit() > 0 && self.publisher.inside() < DECODER_DEPTH {
            let Some(frame) = self.video.peek(&snapshot.video) else { break };
            self.publisher.submitted(frame.pts_ns);
            self.decoder.push_video(frame, &mut self.decoded)?;
            self.decoder.take_lost_video(&mut self.lost);
            for pts_ns in self.lost.drain(..) { self.publisher.skipped(pts_ns); }
            self.video.advance(frame);
            self.last_video_dts = Some(frame.dts_ns);
            self.stats.video_fed += 1;
            (self.poll_ns, self.quiet_ns) = (PICTURE_POLL_FIRST_NS, 0);
            self.take_decoded();
            self.publisher.release(self.horizon(snapshot));
        }
        let exhausted = self.video.peek(&snapshot.video).is_none();
        if snapshot.ended && exhausted && !self.video_finished && self.publisher.held() == 0 {
            self.decoder.finish_video(&mut self.decoded)?;
            self.take_decoded();
            self.publisher.drain();
            if self.publisher.held() == 0 {
                let seek_gen = self.publisher.playback().seek_gen;
                self.publisher.finish(seek_gen);
                self.video_finished = true;
            }
        }
        Ok(())
    }

    fn feed_audio(&mut self, snapshot: &CodedSnapshot<C>, playing: bool) -> Result<(), MediaDecodeError> {
        // A paused voice drains nothing: fill only what a resume needs at once.
        let lead = if playing { AUDIO_LEAD_NS } else { AUDIO_LOW_NS };
        while self.decoder.audio_queued_ns() < lead {
            let Some(frame) = self.audio.peek(&snapshot.audio) else { break };
            if !self.decoder.push_audio(frame)? {
                break;
            }
            self.audio.advance(frame);
            self.stats.audio_fed += 1;
        }
        if snapshot.ended && !self.audio_finished && self.audio.peek(&snapshot.audio).is_none() {
            self.audio_finished = self.decoder.finish_audio()?;
        }
        Ok(())
    }

    /// Runs one step at host time `now_ns` and says when the next one is due.
    pub fn step(&mut self, now_ns: u64) -> Result<NextStep, MediaDecodeError> {
        self.stats.steps += 1;
        self.follow_playback();
        let snapshot = self.snapshots.latest().clone();
        if !self.positioned {
            let has_video = !snapshot.video.is_empty();
            let has_audio = !snapshot.audio.is_empty();
            let video = !has_video || self.video.seek(&snapshot.video, self.publisher.target_ns());
            let audio = !has_audio || self.audio.seek(&snapshot.audio, self.publisher.target_ns());
            self.positioned = (has_video || has_audio) && video && audio;
            if !self.positioned {
                return Ok(NextStep::Wait);
            }
        }
        let progress = self.stats.video_fed + self.collected;
        self.collect_video(&snapshot)?;
        self.publisher.publish_held();
        self.feed_video(&snapshot)?;
        let clock = self.publisher.sink().clock();
        let rate = match clock {
            SinkClockMode::Audio { rate } | SinkClockMode::Host { rate, .. } => rate,
            SinkClockMode::Held { .. } => 0.0,
            SinkClockMode::Live => 1.0,
        };
        let playing = rate > 0.0 && rate.is_finite();
        self.feed_audio(&snapshot, playing)?;
        if self.publisher.held() != 0 || (self.publisher.sink().credit() == 0 && self.video.peek(&snapshot.video).is_some()) {
            // Credit returning wakes the worker; if it returned meanwhile, step again now.
            if self.publisher.sink().wait_for_credit() {
                return Ok(NextStep::At(now_ns));
            }
        }
        // A decoder still holding frames is looked at again soon, backing off while it gives nothing.
        let poll = if !self.collect_video(&snapshot)? || self.quiet_ns >= PICTURE_POLL_LIMIT_NS {
            None
        } else {
            if self.stats.video_fed + self.collected == progress {
                self.stats.polls += 1;
                (self.quiet_ns, self.poll_ns) = (self.quiet_ns + self.poll_ns, (self.poll_ns * 2).min(PICTURE_POLL_MAX_NS));
            }
            Some(now_ns.saturating_add(self.poll_ns))
        };
        let queued = self.decoder.audio_queued_ns();
        if !playing || self.audio_finished || queued <= 0 && self.audio.peek(&snapshot.audio).is_none() {
            return Ok(NextStep::Wait.sooner(poll));
        }
        let until_low = (queued - AUDIO_LOW_NS).max(0) as f64 / rate;
        Ok(NextStep::At(now_ns.saturating_add((until_low as u64).max(IDLE_WAKE_NS))).sooner(poll))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sink::{SinkWakes, VideoSurface};
    use makepad_web_types::media::{
        AudioClockSnapshot, VideoColorSpace, VideoFrameBacking, VideoPixelLayout, VideoSurfaceControl, VideoSurfaceSource,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    const MS: i64 = 1_000_000;
    const FRAME_NS: i64 = 40 * MS;
    const AUDIO_FRAME_NS: i64 = 20 * MS;
    const RING_NS: i64 = 680 * MS;

    /// 25 fps video in GOPs of 12 with B-frames (I P B B ... in decode order), 50 packets/s audio.
    fn media(seconds: i64) -> CodedSnapshot<()> {
        let frames = seconds * 25;
        let mut video = Vec::new();
        let mut d = 0;
        while d < frames {
            // One GOP: I(0) P(3) B(1) B(2) P(6) B(4) B(5) ... in decode order.
            let len = 12.min(frames - d);
            let mut order = vec![0];
            let mut i = 3;
            while i < len {
                order.extend([i, i - 2, i - 1]);
                i += 3;
            }
            order.extend(i - 2..len);
            for (n, k) in order.into_iter().enumerate() {
                video.push(CodedFrame {
                    dts_ns: (d + n as i64 - 1) * FRAME_NS, pts_ns: (d + k) * FRAME_NS, duration_ns: FRAME_NS,
                    discard_padding_ns: 0, is_keyframe: k == 0, config_gen: 1, bytes: vec![0; 64],
                });
            }
            d += 12;
        }
        let audio: Vec<_> = (0..seconds * 50).map(|i| CodedFrame {
            dts_ns: i * AUDIO_FRAME_NS, pts_ns: i * AUDIO_FRAME_NS, duration_ns: AUDIO_FRAME_NS,
            discard_padding_ns: 0, is_keyframe: true, config_gen: 1, bytes: vec![0; 16],
        }).collect();
        let index = |frames: Vec<CodedFrame>| {
            let n = frames.len();
            FrameIndex::from_sorted(&mut frames.into_iter(), &mut |_| (), n)
        };
        CodedSnapshot { revision: 1, video: index(video), audio: index(audio), ended: true }
    }

    /// A decoder that gives pictures `depth` packets late in decode order, and an audio output whose
    /// ring holds 680 ms and drains at the playback rate.
    #[derive(Default)]
    struct Fake {
        depth: usize,
        late: VecDeque<VideoFrameSurface>,
        next_id: u64,
        /// Media time queued in the ring, played position, and ring state.
        queued_ns: i64,
        played_ns: i64,
        generation: u64,
        audio_ended: bool,
        underruns: u64,
        resets: u64,
    }

    impl Fake {
        fn picture(&mut self, frame: &CodedFrame) -> VideoFrameSurface {
            self.next_id += 1;
            VideoFrameSurface {
                frame_id: self.next_id, pts_ns: frame.pts_ns, duration_ns: frame.duration_ns, width: 1920, height: 1080,
                orientation: Default::default(), layout: VideoPixelLayout::GpuBiplanarNv12, color: VideoColorSpace::BT709,
                backing: VideoFrameBacking::HostRef(self.next_id), lease: None,
            }
        }

        /// The realtime callback: plays `ns` of media.
        fn play(&mut self, ns: i64) {
            if self.queued_ns < ns && !self.audio_ended {
                self.underruns += 1;
            }
            let played = ns.min(self.queued_ns);
            self.queued_ns -= played;
            self.played_ns += played;
        }

        fn clock(&self, host_ns: u64) -> AudioClockSnapshot {
            AudioClockSnapshot {
                played_pts_ns: self.played_ns, host_time_ns: host_ns, buffered_frames: 0, generation: self.generation,
                drained_eos: self.audio_ended && self.queued_ns == 0,
            }
        }
    }

    impl PlaybackDecoder for Fake {
        fn push_video(&mut self, frame: &CodedFrame, out: &mut Vec<VideoFrameSurface>) -> Result<(), MediaDecodeError> {
            let picture = self.picture(frame);
            self.late.push_back(picture);
            if self.late.len() > self.depth { out.extend(self.late.pop_front()); }
            Ok(())
        }
        fn finish_video(&mut self, out: &mut Vec<VideoFrameSurface>) -> Result<(), MediaDecodeError> {
            out.extend(self.late.drain(..));
            Ok(())
        }
        fn reset_video(&mut self) {
            self.late.clear();
            self.resets += 1;
        }
        fn push_audio(&mut self, frame: &CodedFrame) -> Result<bool, MediaDecodeError> {
            if self.queued_ns + frame.duration_ns > RING_NS {
                return Ok(false);
            }
            self.queued_ns += frame.duration_ns;
            Ok(true)
        }
        fn finish_audio(&mut self) -> Result<bool, MediaDecodeError> {
            self.audio_ended = true;
            Ok(true)
        }
        fn reset_audio(&mut self, generation: u64, target_ns: i64) {
            (self.generation, self.queued_ns, self.played_ns, self.audio_ended) = (generation, 0, target_ns, false);
        }
        fn audio_queued_ns(&self) -> i64 {
            self.queued_ns
        }
    }

    fn playback(seek_gen: u64) -> VideoFrameStamp {
        VideoFrameStamp { placement_id: 3, load_gen: 1, seek_gen, config_gen: 1, presentation_id: 0 }
    }

    struct Rig {
        player: AutonomousPlayback<(), Fake>,
        source: crate::sink::SurfaceSource,
        control: crate::sink::SurfaceControl,
        page: CodedSource<()>,
        worker_wakes: Arc<AtomicUsize>,
    }

    fn rig(clock: SinkClockMode) -> Rig {
        let worker_wakes = Arc::new(AtomicUsize::new(0));
        let wake = {
            let n = worker_wakes.clone();
            Arc::new(move || { n.fetch_add(1, Ordering::Relaxed); }) as Arc<dyn Fn() + Send + Sync>
        };
        let wakes = SinkWakes { decoder: wake.clone(), ..SinkWakes::none() };
        let VideoSurface { sink, source, control } = VideoSurface::new(playback(1), clock, wakes);
        let (page, snapshots) = coded_source(wake);
        let fake = Fake { depth: 1, generation: 1, ..Fake::default() };
        Rig { player: AutonomousPlayback::new(fake, sink, snapshots), source, control, page, worker_wakes }
    }

    /// Runs the worker, the realtime audio callback (every 10 ms) and the display (every vsync)
    /// on one simulated timeline from `from` to `to`. The worker runs when its deadline passes or
    /// a wake arrived. Returns the worker's wakes taken while nothing changed (timer wakes).
    fn run(rig: &mut Rig, from: u64, to: u64, vsync_ns: u64, shown: &mut Vec<i64>) -> u64 {
        let mut deadline = Some(from);
        let mut seen_wakes = rig.worker_wakes.load(Ordering::Relaxed);
        let mut timer_wakes = 0;
        let mut now = from;
        let mut next_vsync = from;
        let mut next_audio = from;
        while now < to {
            let woken = rig.worker_wakes.load(Ordering::Relaxed) != seen_wakes;
            if woken || deadline.is_some_and(|at| at <= now) {
                if !woken {
                    timer_wakes += 1;
                }
                seen_wakes = rig.worker_wakes.load(Ordering::Relaxed);
                deadline = match rig.player.step(now).unwrap() {
                    NextStep::Wait => None,
                    NextStep::At(at) => Some(at.max(now + 1)),
                };
                continue;
            }
            if now >= next_audio {
                if matches!(rig.control.clock(), SinkClockMode::Audio { .. }) {
                    rig.player.decoder_mut().play(10 * MS);
                }
                next_audio += 10 * MS as u64;
            }
            if now >= next_vsync {
                let audio = Some(rig.player.decoder().clock(now));
                if let Some((stamp, frame)) = rig.source.take_due(now, audio) {
                    shown.push(frame.pts_ns / MS);
                    rig.source.presented(makepad_web_types::media::VideoPresentedMeta {
                        stamp, presented_host_ns: now, expected_display_host_ns: now + vsync_ns, media_time_ns: frame.pts_ns,
                        width: frame.width, height: frame.height, presented_frames: 0, skipped_frames: 0,
                        processing_ns: None, rtp: None,
                    });
                }
                next_vsync += vsync_ns;
            }
            now = next_audio.min(next_vsync).min(deadline.unwrap_or(u64::MAX)).min(to);
        }
        timer_wakes
    }

    #[test]
    fn a_stalled_page_drops_no_frame_and_starves_no_audio() {
        let mut rig = rig(SinkClockMode::Held { media_ns: 0 });
        // The page publishes two seconds once, then runs a 500 ms task during which it calls nothing.
        rig.page.publish(media(2));
        rig.control.set_clock(SinkClockMode::Audio { rate: 1.0 });
        let mut shown = Vec::new();
        let vsync = 16_666_667;
        run(&mut rig, 0, 2_100 * MS as u64, vsync, &mut shown);
        let expected: Vec<i64> = (0..50).map(|i| i * 40).collect();
        assert_eq!(shown, expected, "every frame shown once, in presentation order");
        let counts = rig.source.counts();
        assert_eq!((counts.skipped, counts.discarded), (0, 0), "no frame dropped");
        assert_eq!(rig.player.decoder().underruns, 0, "the audio never ran dry");
        assert!(rig.control.ended(), "drained, shown and played out");
        assert_eq!(rig.player.stats().preroll_dropped, 0);
    }

    /// The decoder says nothing of what it holds, as one that decodes within the push, and has the
    /// whole picture buffer waiting before it gives the first picture.
    #[test]
    fn a_decoder_that_holds_a_full_picture_buffer_back_never_stalls() {
        let mut rig = rig(SinkClockMode::Held { media_ns: 0 });
        rig.player.decoder_mut().depth = REORDER_DEPTH;
        rig.page.publish(media(4));
        rig.control.set_clock(SinkClockMode::Audio { rate: 1.0 });
        let mut shown = Vec::new();
        run(&mut rig, 0, 4_100 * MS as u64, 16_666_667, &mut shown);
        assert_eq!(shown, (0..100).map(|i| i * 40).collect::<Vec<_>>(), "every frame shown once, in presentation order");
        let counts = rig.source.counts();
        assert_eq!((counts.skipped, counts.discarded, rig.player.decoder().underruns), (0, 0, 0));
        assert!(rig.control.ended());
    }

    #[test]
    fn a_paused_worker_sleeps_and_a_playing_one_wakes_at_most_four_times_a_second_for_audio() {
        let mut rig = rig(SinkClockMode::Held { media_ns: 0 });
        rig.page.publish(CodedSnapshot { ended: false, ..media(30) });
        let mut shown = Vec::new();
        let vsync = 16_666_667;
        let paused_timer_wakes = run(&mut rig, 0, 2_000 * MS as u64, vsync, &mut shown);
        assert_eq!(shown, [0], "paused: the first frame previews");
        assert_eq!(paused_timer_wakes, 1, "paused: only the first step ran by timer");
        rig.control.set_clock(SinkClockMode::Audio { rate: 1.0 });
        let start = 2_000 * MS as u64;
        let playing_timer_wakes = run(&mut rig, start, start + 10_000 * MS as u64, vsync, &mut shown);
        assert!(playing_timer_wakes <= 40, "{playing_timer_wakes} timer wakes in 10 s");
        assert_eq!(rig.player.decoder().underruns, 0);
        assert_eq!(rig.source.counts().skipped, 0);
    }

    #[test]
    fn a_seek_starts_at_the_keyframe_and_publishes_from_the_covering_frame() {
        let mut rig = rig(SinkClockMode::Held { media_ns: 0 });
        rig.page.publish(media(4));
        let mut shown = Vec::new();
        run(&mut rig, 0, 100 * MS as u64, 16_666_667, &mut shown);
        assert_eq!(shown, [0]);
        // 1.25 s is frame 31 (of the GOP starting at frame 24): seven preroll frames are decoded.
        rig.control.start(playback(2), SinkClockMode::Held { media_ns: 1_250 * MS });
        run(&mut rig, 100 * MS as u64, 300 * MS as u64, 16_666_667, &mut shown);
        assert_eq!(shown, [0, 1_240], "the frame covering 1250 ms previews");
        let stats = rig.player.stats();
        assert_eq!(stats.preroll_dropped, 7, "frames 24..31 end before the target and are never published");
        assert_eq!(rig.player.decoder().resets, 1);
        rig.control.set_clock(SinkClockMode::Audio { rate: 1.0 });
        run(&mut rig, 300 * MS as u64, 500 * MS as u64, 16_666_667, &mut shown);
        assert_eq!(&shown[..4], &[0, 1_240, 1_280, 1_320], "playback continues from the target");
        assert_eq!(rig.source.counts().skipped, 0);
    }

    #[test]
    fn a_cursor_keeps_its_place_across_appends_and_finds_keyframes_by_time() {
        let whole = media(2).video;
        let (head, _) = whole.split(20);
        let mut cursor = TrackCursor::default();
        assert!(cursor.seek(&head, 500 * MS), "frame 12 covers 500 ms; its GOP starts at decode rank 12");
        assert_eq!(cursor.peek(&head).map(|f| f.pts_ns), Some(480 * MS));
        let first = cursor.peek(&head).unwrap().clone();
        cursor.advance(&first);
        let next = cursor.peek(&head).unwrap().dts_ns;
        // The rest of the stream is appended: the cursor resumes where it was.
        assert_eq!(cursor.peek(&whole).unwrap().dts_ns, next);
        assert!(!cursor.seek(&head, 1_500 * MS), "nothing buffered covers 1.5 s yet");
    }
}
