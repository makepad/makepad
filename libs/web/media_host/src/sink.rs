#![forbid(unsafe_code)]

//! One placement's queue of decoded frames, shared by three threads: the decoder publishes
//! frames (the sink end), the compositor takes the one that is due and reports what it handed
//! to composition (the source end), and the page loads, seeks and paces playback (the control
//! end).
//!
//! - Frames travel through a bounded single-producer single-consumer ring as immutable
//!   `Arc<VideoFrameSurface>`s; the presenter keeps the next future frame in a slot of its own,
//!   so it never peeks into the ring and knows when that frame comes due.
//! - Every frame carries the [`VideoFrameStamp`] of its playback. A load, seek or reconfiguration
//!   starts another playback: the decoder's publish refuses an earlier playback's frames, and the
//!   presenter drops those already queued (and its pending frame) when it next takes.
//! - Control descriptors, the decoder's end-of-stream record and presentation records each cross
//!   in a triple buffer: one writer, one reader, the newest value wins, nobody waits.
//! - Wakes are armed and rechecked: a side that finds nothing to do sets its flag, fences, and
//!   looks again, so a wake is never lost between the look and the flag. No end spins or locks.

use makepad_lock_free::{ring, triple_buffer, Consumer, Producer, Reader, Writer};
use makepad_web_types::media::{
    AudioClockSnapshot, SinkClockMode, VideoFrameStamp, VideoFrameSurface, VideoPixelLayout, VideoPresentedMeta,
    VideoSinkRefusal, VideoSurfaceControl, VideoSurfaceEnds, VideoSurfaceSink, VideoSurfaceSource, VIDEO_TEXTURES_IN_FLIGHT,
};
pub use makepad_web_types::media::VideoSurfaceCounts as SinkCounts;
use std::cell::RefCell;
use std::sync::atomic::{fence, AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, Weak};

/// Physical slots of a placement's queue. A [`SurfaceEnvelope`] admits fewer for large formats.
pub const SINK_RING_SLOTS: usize = 8;

/// Surfaces a placement holds outside its queue: the presenter's pending frame, the frame on
/// screen, and the compositor's in-flight texture ring (at most three until their GPU reads
/// complete).
pub const SURFACES_OUTSIDE_QUEUE: u32 = 2 + VIDEO_TEXTURES_IN_FLIGHT as u32;

/// How many decoded surfaces one placement may queue, by format. Estimated picture bytes
/// with five decoder references and [`SURFACES_OUTSIDE_QUEUE`], before row padding or
/// additional surfaces retained by a codec during reordering:
///
/// | format | per surface | queued | placement total |
/// |---|---:|---:|---:|
/// | up to 1080p NV12 | 3.11 MB | 6 | 16 surfaces, 49.8 MB |
/// | up to 4K NV12 | 12.44 MB | 4 | 14 surfaces, 174.2 MB |
/// | up to 4K P010 | 24.88 MB | 3 | 13 surfaces, 323.5 MB |
/// | larger | — | 2 | — |
///
/// A full queue throttles decoding: the decoder keeps what it decoded and feeds no further
/// packets until the presenter returns credit. Nothing that reached composition is ever
/// retired early; only frames never published may be discarded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SurfaceEnvelope {
    pub queued: u32,
}

impl SurfaceEnvelope {
    pub fn for_format(width: u32, height: u32, layout: VideoPixelLayout) -> Self {
        let pixels = u64::from(width) * u64::from(height);
        // Bytes per pixel, doubled to stay integral: NV12 1.5, P010 3, RGBA 4.
        let doubled = match layout {
            VideoPixelLayout::GpuBiplanarP010 => 6,
            VideoPixelLayout::CpuRgba8 => 8,
            VideoPixelLayout::CpuNv12 | VideoPixelLayout::GpuBiplanarNv12 | VideoPixelLayout::GpuExternalVideo => 3,
        };
        let bytes = pixels.saturating_mul(doubled) / 2;
        let nv12 = |w: u64, h: u64| w * h * 3 / 2;
        let queued = if bytes <= nv12(1920, 1088) {
            6
        } else if bytes <= nv12(3840, 2160) {
            4
        } else if bytes <= nv12(3840, 2160) * 2 {
            3
        } else {
            2
        };
        Self { queued }
    }

    /// Every surface of the placement this envelope allows, apart from the decoder's own.
    pub fn surfaces(self) -> u32 {
        self.queued + SURFACES_OUTSIDE_QUEUE
    }
}

impl Default for SurfaceEnvelope {
    fn default() -> Self {
        Self::for_format(1920, 1080, VideoPixelLayout::GpuBiplanarNv12)
    }
}

/// Who to wake. Each is called from another end's thread and must not block.
#[derive(Clone)]
pub struct SinkWakes {
    /// Credit returned to a decoder that found the queue full, or a new playback started.
    pub decoder: Arc<dyn Fn() + Send + Sync>,
    /// A frame arrived for a presenter that found nothing to take, or the pacing changed.
    pub presenter: Arc<dyn Fn() + Send + Sync>,
    /// A presentation record or the end of the stream, for a control end that armed a wake.
    pub control: Arc<dyn Fn() + Send + Sync>,
}

impl SinkWakes {
    pub fn none() -> Self {
        let none: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
        Self { decoder: none.clone(), presenter: none.clone(), control: none }
    }
}

/// Which playback is current and how it is paced, as the control end last set it.
#[derive(Clone, Copy, Debug)]
struct Presenting {
    epoch: u64,
    stamp: VideoFrameStamp,
    clock: SinkClockMode,
    start_ns: i64,
    buffered_end_ns: Option<i64>,
}

impl Presenting {
    fn new(epoch: u64, stamp: VideoFrameStamp, clock: SinkClockMode) -> Self {
        let start_ns = match clock {
            SinkClockMode::Held { media_ns } | SinkClockMode::Host { media_ns, .. } => media_ns,
            SinkClockMode::Audio { .. } | SinkClockMode::Live => 0,
        };
        Self { epoch, stamp, clock, start_ns, buffered_end_ns: None }
    }

    fn buffered(&self, pts_ns: i64) -> bool {
        self.buffered_end_ns.is_none_or(|end| pts_ns < end)
    }
}

/// The decoder published everything of playback `epoch` once `published` frames were queued.
#[derive(Clone, Copy, Debug)]
struct Finish {
    epoch: u64,
    published: u64,
    token: u64,
}

struct Queued {
    epoch: u64,
    stamp: VideoFrameStamp,
    decoded_config: u32,
    frame: Arc<VideoFrameSurface>,
}

impl Queued {
    /// The control stamp guards admission and retirement. A seamless configuration
    /// change takes effect on display only when that picture is selected.
    fn presentation_stamp(&self) -> VideoFrameStamp {
        VideoFrameStamp { config_gen: self.decoded_config, ..self.stamp }
    }
}

/// Keep only a weak reference in each metadata slot. The presenter owns exactly one shown
/// picture, even while the page is stalled and the triple buffer turns over many times.
#[derive(Clone)]
struct Presentation {
    epoch: u64,
    meta: VideoPresentedMeta,
    picture: Weak<VideoFrameSurface>,
}

struct Shared {
    placement_id: u64,
    /// Queue depth available after the decoder reserved any reordered pictures.
    queued_limit: AtomicU32,
    decoder_waiting: AtomicBool,
    presenter_waiting: AtomicBool,
    control_armed: AtomicBool,
    end_armed: AtomicBool,
    /// The control end is gone: the page withdrew the placement.
    control_dropped: AtomicBool,
    presented: AtomicU64,
    skipped: AtomicU64,
    discarded: AtomicU64,
    /// MSE can append more input after the decoder finished, without seeking.
    reopens: AtomicU64,
    /// The finish acknowledged by the display. Tokens start at one.
    ended: AtomicU64,
    failed: AtomicU64,
    wakes: SinkWakes,
    display_wake: OnceLock<Arc<dyn Fn() + Send + Sync>>,
}

impl Shared {
    fn finish_token(&self, epoch: u64) -> u64 {
        // Both counters only advance. A seek or more input retires the previous
        // finish, including an acknowledgment racing the new publication.
        epoch + self.reopens.load(Ordering::Acquire)
    }

    fn presenter(&self) -> &Arc<dyn Fn() + Send + Sync> {
        self.display_wake.get().unwrap_or(&self.wakes.presenter)
    }

    fn wake_if(&self, flag: &AtomicBool, wake: &Arc<dyn Fn() + Send + Sync>) {
        fence(Ordering::SeqCst);
        if flag.load(Ordering::Relaxed) && flag.swap(false, Ordering::AcqRel) {
            wake();
        }
    }
}

/// The three ends of one placement's queue.
pub struct VideoSurface {
    pub sink: SurfaceSink,
    pub source: SurfaceSource,
    pub control: SurfaceControl,
}

impl VideoSurface {
    /// A queue whose first playback is `playback`, paced by `clock`.
    pub fn new(playback: VideoFrameStamp, clock: SinkClockMode, wakes: SinkWakes) -> Self {
        let first = Presenting::new(1, playback, clock);
        let (queue_tx, queue_rx) = ring(SINK_RING_SLOTS);
        let (playback_tx, playback_rx) = triple_buffer(first);
        let (presenting_tx, presenting_rx) = triple_buffer(first);
        let (finish_tx, finish_rx) = triple_buffer(None);
        let (lead_tx, lead_rx) = triple_buffer(None);
        let (records_tx, records_rx) = triple_buffer(None);
        let envelope = SurfaceEnvelope::default();
        let shared = Arc::new(Shared {
            placement_id: playback.placement_id,
            queued_limit: AtomicU32::new(envelope.queued),
            decoder_waiting: AtomicBool::new(false),
            presenter_waiting: AtomicBool::new(false),
            control_armed: AtomicBool::new(false),
            end_armed: AtomicBool::new(false),
            control_dropped: AtomicBool::new(false),
            presented: AtomicU64::new(0),
            skipped: AtomicU64::new(0),
            discarded: AtomicU64::new(0),
            reopens: AtomicU64::new(0),
            ended: AtomicU64::new(0),
            failed: AtomicU64::new(0),
            wakes,
            display_wake: OnceLock::new(),
        });
        Self {
            sink: SurfaceSink {
                shared: shared.clone(), queue: queue_tx, playback: playback_rx, finish: finish_tx,
                envelope, published: 0, lead: lead_tx, finished: false,
            },
            source: SurfaceSource {
                shared: shared.clone(), queue: queue_rx, presenting: presenting_rx, finish: finish_rx,
                records: records_tx, pending: None, epoch: first.epoch, popped: 0, presented: 0, skipped: 0,
                discarded: 0, taken: None, shown: None, preview: false,
            },
            control: SurfaceControl {
                shared, playback: playback_tx, presenting: presenting_tx, records: RefCell::new(records_rx), current: first, lead: lead_rx,
                input_epoch: Arc::new(AtomicU64::new(first.epoch)),
            },
        }
    }

    pub fn into_ends(self) -> VideoSurfaceEnds {
        VideoSurfaceEnds { sink: Box::new(self.sink), source: Box::new(self.source), control: Box::new(self.control) }
    }
}

/// The decoder's end.
pub struct SurfaceSink {
    shared: Arc<Shared>,
    queue: Producer<Queued>,
    playback: Reader<Presenting>,
    finish: Writer<Option<Finish>>,
    lead: Writer<Option<(u64, i64)>>,
    finished: bool,
    envelope: SurfaceEnvelope,
    published: u64,
}

impl SurfaceSink {
    /// Read all three from one publication. The display may already follow audio
    /// by the time the decoder learns of the new playback and its preroll target.
    pub(crate) fn playback_start(&mut self) -> (VideoFrameStamp, u64, i64) {
        let current = self.playback.latest();
        (current.stamp, current.epoch, current.start_ns)
    }

    /// The playback frames must be stamped for now.
    pub fn playback(&mut self) -> VideoFrameStamp {
        self.playback.latest().stamp
    }

    /// How the current playback is paced: where a new one starts, and whether it plays.
    pub fn clock(&mut self) -> SinkClockMode {
        self.playback.latest().clock
    }

    /// Counts the playbacks started; it changes with every load, seek or reconfiguration, even
    /// one that repeats an earlier stamp.
    pub fn epoch(&mut self) -> u64 {
        self.playback.latest().epoch
    }

    pub fn envelope(&self) -> SurfaceEnvelope {
        self.envelope
    }

    /// Charge the coded dimensions before admitting the first asynchronous
    /// packet. Each decoded picture then supplies the actual output format.
    pub(crate) fn set_format(&mut self, width: u32, height: u32, layout: VideoPixelLayout) {
        self.envelope = SurfaceEnvelope::for_format(width, height, layout);
    }

    fn credit_now(&self) -> u32 {
        let queued = (self.queue.capacity() - self.queue.free()) as u32;
        self.envelope.queued.saturating_sub(queued)
    }

    /// Arms the decoder's wake when there is no credit. `true` when there is credit after all,
    /// so the caller publishes instead of sleeping; `false` means a wake is coming.
    pub fn wait_for_credit(&self) -> bool {
        self.decode_credit(0) != 0
    }

    /// Reordered pictures also occupy surfaces. Leave a path to decode the
    /// missing earlier picture even when the reorder depth spans the queue.
    pub(crate) fn decode_credit(&self, reordered: usize) -> usize {
        let reserve = reordered.min(self.envelope.queued as usize - 1) as u32;
        let available = || self.credit_now().saturating_sub(reserve) as usize;
        let credit = available();
        if credit != 0 { return credit; }
        self.shared.queued_limit.store(self.envelope.queued - reserve, Ordering::Relaxed);
        self.shared.decoder_waiting.store(true, Ordering::SeqCst);
        fence(Ordering::SeqCst);
        let credit = available();
        if credit != 0 {
            self.shared.decoder_waiting.store(false, Ordering::Relaxed);
        }
        credit
    }
}

impl VideoSurfaceSink for SurfaceSink {
    fn credit(&self) -> u32 {
        self.credit_now()
    }

    fn publish(&mut self, stamp: VideoFrameStamp, frame: Arc<VideoFrameSurface>) -> Result<(), VideoSinkRefusal> {
        let epoch = self.epoch();
        self.publish_at(epoch, stamp, stamp.config_gen, frame)
    }

    fn finish(&mut self, playback: VideoFrameStamp) {
        let epoch = self.epoch();
        self.finish_at(epoch, playback);
    }
}

impl SurfaceSink {
    /// Visibility can restart video while the audio seek generation stays unchanged.
    /// A delayed decoder output must carry the epoch that ordered the picture.
    pub(crate) fn publish_at(&mut self, epoch: u64, stamp: VideoFrameStamp, decoded_config: u32, frame: Arc<VideoFrameSurface>)
        -> Result<(), VideoSinkRefusal>
    {
        let current = *self.playback.latest();
        if epoch != current.epoch || stamp.placement_id != self.shared.placement_id || !stamp.same_playback(&current.stamp) {
            return Err(VideoSinkRefusal::Stale(frame));
        }
        self.set_format(frame.width, frame.height, frame.layout);
        if !self.wait_for_credit() {
            return Err(VideoSinkRefusal::Full(frame));
        }
        let end_ns = frame.pts_ns.saturating_add(frame.duration_ns.max(1));
        if self.finished {
            // An MSE stream may reopen and append again after endOfStream().
            self.shared.reopens.fetch_add(1, Ordering::AcqRel);
            self.finish.publish(None);
            self.finished = false;
        }
        if let Err(queued) = self.queue.push(Queued { epoch: current.epoch, stamp, decoded_config, frame }) {
            return Err(VideoSinkRefusal::Full(queued.frame));
        }
        self.published += 1;
        self.lead.publish(Some((current.epoch, end_ns)));
        self.shared.wake_if(&self.shared.presenter_waiting, self.shared.presenter());
        Ok(())
    }

    pub(crate) fn finish_at(&mut self, epoch: u64, playback: VideoFrameStamp) {
        let current = *self.playback.latest();
        if epoch != current.epoch || !playback.same_playback(&current.stamp) {
            return;
        }
        let token = self.shared.finish_token(epoch);
        self.finish.publish(Some(Finish { epoch, published: self.published, token }));
        self.finished = true;
        self.shared.wake_if(&self.shared.presenter_waiting, self.shared.presenter());
    }
}

/// The presenter's end.
pub struct SurfaceSource {
    shared: Arc<Shared>,
    queue: Consumer<Queued>,
    presenting: Reader<Presenting>,
    finish: Reader<Option<Finish>>,
    records: Writer<Option<Presentation>>,
    /// The next frame, not due yet. Owned here so the ring is never peeked.
    pending: Option<Queued>,
    epoch: u64,
    popped: u64,
    presented: u64,
    skipped: u64,
    discarded: u64,
    /// The page offered the first pending picture to the display with the resource.
    preview: bool,
    taken: Option<Queued>,
    shown: Option<Arc<VideoFrameSurface>>,
}

impl SurfaceSource {
    /// Drop earlier pending frames. A permanent refusal stops this playback
    /// immediately, even while the page is busy handling another event.
    fn current(&mut self) -> Option<Presenting> {
        let current = *self.presenting.latest();
        if current.epoch != self.epoch {
            self.epoch = current.epoch;
            self.taken = None;
            self.shown = None;
            self.preview = false;
            if self.pending.take().is_some() {
                self.count_discarded(1);
            }
        }
        (self.shared.failed.load(Ordering::Relaxed) != current.epoch).then_some(current)
    }

    fn count_discarded(&mut self, n: u64) {
        self.discarded += n;
        self.shared.discarded.store(self.discarded, Ordering::Release);
    }

    fn selected(&mut self, current: &Presenting, stamp: VideoFrameStamp) -> Option<Queued> {
        let selected = if self.preview { &mut self.pending } else { &mut self.taken };
        let item = selected.take_if(|item| item.epoch == current.epoch
            && item.stamp.same_playback(&current.stamp) && item.presentation_stamp() == stamp)?;
        self.preview = false;
        Some(item)
    }

    /// The next frame of the current playback, from the pending slot or the queue. Frames of
    /// earlier playbacks are dropped unseen.
    fn next(&mut self, current: &Presenting) -> Option<Queued> {
        if let Some(pending) = self.pending.take() {
            return Some(pending);
        }
        let mut dropped = 0;
        let found = loop {
            let Some(item) = self.queue.pop() else { break None };
            self.popped += 1;
            if item.epoch == current.epoch && item.stamp.same_playback(&current.stamp) {
                break Some(item);
            }
            dropped += 1;
        };
        if dropped != 0 {
            self.count_discarded(dropped);
        }
        found
    }

    /// Returns credit to a decoder that waits for it, once half the envelope is free.
    fn return_credit(&self) {
        fence(Ordering::SeqCst);
        if !self.shared.decoder_waiting.load(Ordering::Relaxed) {
            return;
        }
        let limit = self.shared.queued_limit.load(Ordering::Relaxed).max(1);
        let credit = limit.saturating_sub(self.queue.len() as u32);
        if credit * 2 >= limit && self.shared.decoder_waiting.swap(false, Ordering::AcqRel) {
            (self.shared.wakes.decoder)();
        }
    }

    /// Arms the presenter's wake when nothing is queued; wakes itself if a frame slipped in.
    fn arm(&self) {
        self.shared.presenter_waiting.store(true, Ordering::SeqCst);
        fence(Ordering::SeqCst);
        if !self.queue.is_empty() && self.shared.presenter_waiting.swap(false, Ordering::AcqRel) {
            (self.shared.presenter())();
        }
    }

    /// The stream ended once the decoder finished the playback, every frame it queued before
    /// that was taken or dropped, the last taken one reached composition, and (on the audio
    /// clock) the audio played out.
    fn update_ended(&mut self, current: &Presenting, audio: Option<AudioClockSnapshot>) {
        if self.pending.is_some() || self.taken.is_some() { return; }
        let Some(finish) = *self.finish.latest() else { return };
        if finish.epoch != current.epoch || self.popped != finish.published || !self.queue.is_empty() {
            return;
        }
        if self.shared.ended.load(Ordering::Acquire) == finish.token { return; }
        let audio_done = match current.clock {
            SinkClockMode::Audio { .. } => audio.is_some_and(|audio| audio.drained_eos),
            _ => true,
        };
        if !audio_done {
            return;
        }
        self.shared.ended.store(finish.token, Ordering::Release);
        self.shared.wake_if(&self.shared.end_armed, &self.shared.wakes.control);
    }

    fn audio_of(current: &Presenting, audio: Option<AudioClockSnapshot>) -> Option<AudioClockSnapshot> {
        audio.filter(|audio| audio.generation == current.stamp.seek_gen)
    }

    /// The decoder has discarded preroll. Within the selected buffered range
    /// its first picture can start just after the seek time (rounded timestamps
    /// or an unknown duration). The audio clock waits for this preview.
    fn needs_preview(&self, current: &Presenting) -> bool {
        self.shown.is_none() && self.taken.is_none() && current.buffered_end_ns.is_some()
            && matches!(current.clock, SinkClockMode::Held { media_ns } if media_ns == current.start_ns)
    }

    /// Once the audio track drains, the remaining pictures continue from its final
    /// sample on the host clock, even before the page learns the track has ended.
    fn pacing(current: &Presenting, audio: Option<AudioClockSnapshot>) -> SinkClockMode {
        match (current.clock, audio) {
            (SinkClockMode::Audio { rate }, Some(a)) if a.drained_eos =>
                SinkClockMode::Host { media_ns: a.played_pts_ns, host_ns: a.host_time_ns, rate },
            (clock, _) => clock,
        }
    }

    pub fn counts(&self) -> SinkCounts {
        SinkCounts { presented: self.presented, skipped: self.skipped, discarded: self.discarded }
    }
}

impl VideoSurfaceSource for SurfaceSource {
    fn set_presenter_wake(&mut self, wake: Arc<dyn Fn() + Send + Sync>) {
        let _ = self.shared.display_wake.set(wake);
    }

    fn preview(&mut self) -> Option<(VideoFrameStamp, Arc<VideoFrameSurface>)> {
        let current = self.current()?;
        self.pending = self.next(&current);
        self.return_credit();
        let Some(next) = &self.pending else {
            self.arm();
            return None;
        };
        if !current.buffered(next.frame.pts_ns) { return None; }
        self.preview = true;
        Some((next.presentation_stamp(), next.frame.clone()))
    }

    fn take_due(&mut self, now_ns: u64, audio: Option<AudioClockSnapshot>) -> Option<(VideoFrameStamp, Arc<VideoFrameSurface>)> {
        let current = self.current()?;
        let audio = Self::audio_of(&current, audio);
        let target = Self::pacing(&current, audio).media_time_ns(now_ns, audio);
        let live = matches!(current.clock, SinkClockMode::Live);
        let preview = self.needs_preview(&current);
        let mut chosen: Option<Queued> = None;
        let mut skipped = 0;
        while let Some(item) = self.next(&current) {
            let due = current.buffered(item.frame.pts_ns)
                && (std::mem::take(&mut self.preview) || live || (preview && chosen.is_none())
                    || target.is_some_and(|target| item.frame.pts_ns <= target));
            if !due {
                self.pending = Some(item);
                break;
            }
            // The later of two due frames is the one covering the time, or the latest before it.
            if chosen.replace(item).is_some() {
                skipped += 1;
            }
        }
        if skipped != 0 {
            self.skipped += skipped;
            self.shared.skipped.store(self.skipped, Ordering::Release);
        }
        self.return_credit();
        let taken = chosen.as_ref().map(|item| (item.presentation_stamp(), item.frame.clone()));
        if chosen.is_some() {
            self.taken = chosen;
        } else if self.pending.is_none() {
            self.arm();
        }
        self.update_ended(&current, audio);
        taken
    }

    fn presented(&mut self, mut meta: VideoPresentedMeta) {
        let Some(current) = self.current() else { return };
        let Some(item) = self.selected(&current, meta.stamp) else { return };
        let frame = item.frame;
        let resized = self.shown.as_ref().is_some_and(|last| last.display_size() != frame.display_size());
        self.presented += 1;
        meta.presented_frames = self.presented;
        meta.skipped_frames = self.skipped;
        self.records.publish(Some(Presentation { epoch: current.epoch, meta, picture: Arc::downgrade(&frame) }));
        self.shown = Some(frame);
        self.shared.presented.store(self.presented, Ordering::Release);
        if resized {
            self.shared.control_armed.store(false, Ordering::Release);
            (self.shared.wakes.control)();
        } else {
            self.shared.wake_if(&self.shared.control_armed, &self.shared.wakes.control);
        }
        if self.pending.is_none() && self.queue.is_empty() { self.arm(); }
        self.update_ended(&current, None);
    }

    fn rejected(&mut self, stamp: VideoFrameStamp) {
        let Some(current) = self.current() else { return };
        if self.selected(&current, stamp).is_none() { return; }
        self.skipped += 1;
        self.shared.skipped.store(self.skipped, Ordering::Release);
        self.shared.failed.store(current.epoch, Ordering::Release);
        (self.shared.wakes.control)();
    }

    fn next_due_ns(&mut self, now_ns: u64, audio: Option<AudioClockSnapshot>) -> Option<u64> {
        let current = self.current()?;
        let audio = Self::audio_of(&current, audio);
        let next = self.next(&current);
        self.return_credit();
        let Some(next) = next else {
            self.arm();
            self.update_ended(&current, audio);
            return None;
        };
        let pts = next.frame.pts_ns;
        self.pending = Some(next);
        if !current.buffered(pts) { return None; }
        if self.preview || self.needs_preview(&current) { return Some(now_ns); }
        let at = |media_ns: i64, host_ns: u64, rate: f64| {
            if rate <= 0.0 || !rate.is_finite() {
                return None;
            }
            let ahead = pts.saturating_sub(media_ns).max(0) as f64 / rate;
            Some(host_ns.saturating_add(ahead.ceil() as u64).max(now_ns))
        };
        match Self::pacing(&current, audio) {
            SinkClockMode::Live => Some(now_ns),
            SinkClockMode::Held { media_ns } => (pts <= media_ns).then_some(now_ns),
            SinkClockMode::Host { media_ns, host_ns, rate } => at(media_ns, host_ns, rate),
            SinkClockMode::Audio { rate } => {
                let audio = audio?;
                at(audio.played_pts_ns, audio.host_time_ns, rate)
            }
        }
    }

    fn retired(&self) -> bool {
        self.shared.control_dropped.load(Ordering::Acquire)
    }
}

/// The end that loads, seeks and paces.
pub struct SurfaceControl {
    shared: Arc<Shared>,
    playback: Writer<Presenting>,
    presenting: Writer<Presenting>,
    records: RefCell<Reader<Option<Presentation>>>,
    lead: Reader<Option<(u64, i64)>>,
    current: Presenting,
    /// Stamps packets on the owner side before they enter the worker inbox.
    pub(crate) input_epoch: Arc<AtomicU64>,
}

impl SurfaceControl {
    pub fn playback(&self) -> VideoFrameStamp {
        self.current.stamp
    }

    pub fn clock(&self) -> SinkClockMode {
        self.current.clock
    }

    pub fn counts(&self) -> SinkCounts {
        SinkCounts {
            presented: self.shared.presented.load(Ordering::Acquire),
            skipped: self.shared.skipped.load(Ordering::Acquire),
            discarded: self.shared.discarded.load(Ordering::Acquire),
        }
    }

    fn latest_record(&mut self, presented_frames: u64) -> Option<VideoPresentedMeta> {
        let record = self.records.get_mut().latest().as_ref()?;
        (record.epoch == self.current.epoch && record.meta.presented_frames > presented_frames).then_some(record.meta)
    }
}

impl VideoSurfaceControl for SurfaceControl {
    fn start(&mut self, playback: VideoFrameStamp, clock: SinkClockMode) {
        self.current = Presenting::new(self.current.epoch + 1, playback, clock);
        // The decoder learns of the playback first: by the time the presenter drops the old
        // frames, the decoder no longer queues more of them.
        self.playback.publish(self.current);
        self.presenting.publish(self.current);
        self.input_epoch.store(self.current.epoch, Ordering::Release);
        (self.shared.wakes.decoder)();
        (self.shared.presenter())();
    }

    fn set_clock(&mut self, clock: SinkClockMode) {
        if self.current.clock == clock { return; }
        self.current.clock = clock;
        self.playback.publish(self.current);
        self.presenting.publish(self.current);
        (self.shared.wakes.decoder)();
        (self.shared.presenter())();
    }

    fn set_buffered_end_ns(&mut self, end_ns: Option<i64>) {
        if self.current.buffered_end_ns == end_ns { return; }
        self.current.buffered_end_ns = end_ns;
        self.presenting.publish(self.current);
        (self.shared.presenter())();
    }

    fn presented_after(&mut self, presented_frames: u64) -> Option<VideoPresentedMeta> {
        if let Some(meta) = self.latest_record(presented_frames) {
            return Some(meta);
        }
        self.shared.control_armed.store(true, Ordering::SeqCst);
        fence(Ordering::SeqCst);
        self.latest_record(presented_frames)
    }

    fn counts(&self) -> SinkCounts {
        SurfaceControl::counts(self)
    }

    fn queued_end_ns(&mut self) -> Option<i64> {
        let (epoch, end) = (*self.lead.latest())?;
        (epoch == self.current.epoch).then_some(end)
    }

    fn displayed_picture(&self) -> Option<Arc<VideoFrameSurface>> {
        let mut records = self.records.borrow_mut();
        let mut previous = 0;
        loop {
            let record = records.latest().as_ref()?;
            if record.epoch != self.current.epoch || record.meta.presented_frames <= previous { return None; }
            if let Some(frame) = record.picture.upgrade() { return Some(frame); }
            // The presenter publishes its replacement before dropping the old
            // picture. Follow a racing swap, never wait on a withdrawn source.
            previous = record.meta.presented_frames;
        }
    }

    fn presentation_failed(&self) -> bool {
        self.shared.failed.load(Ordering::Acquire) == self.current.epoch
    }

    /// See [`SurfaceSource`]'s rule for the end.
    fn ended(&self) -> bool {
        let ended = || self.shared.ended.load(Ordering::Acquire) == self.shared.finish_token(self.current.epoch);
        if ended() {
            return true;
        }
        self.shared.end_armed.store(true, Ordering::SeqCst);
        fence(Ordering::SeqCst);
        ended()
    }
}

impl Drop for SurfaceControl {
    fn drop(&mut self) {
        self.shared.control_dropped.store(true, Ordering::Release);
        (self.shared.presenter())();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_web_types::media::{VideoColorSpace, VideoFrameBacking};
    use std::sync::atomic::AtomicUsize;

    const MS: i64 = 1_000_000;

    fn stamp(seek_gen: u64, presentation_id: u64) -> VideoFrameStamp {
        VideoFrameStamp { placement_id: 7, load_gen: 1, seek_gen, config_gen: 1, presentation_id }
    }

    fn frame(id: u64, pts_ms: i64, width: u32, height: u32, layout: VideoPixelLayout) -> Arc<VideoFrameSurface> {
        Arc::new(VideoFrameSurface {
            frame_id: id, pts_ns: pts_ms * MS, duration_ns: 40 * MS, width, height, orientation: Default::default(),
            layout, color: VideoColorSpace::BT709, backing: VideoFrameBacking::HostRef(id), lease: None,
        })
    }

    fn hd(id: u64, pts_ms: i64) -> Arc<VideoFrameSurface> {
        frame(id, pts_ms, 1920, 1080, VideoPixelLayout::GpuBiplanarNv12)
    }

    fn host_at(media_ms: i64) -> SinkClockMode {
        SinkClockMode::Host { media_ns: media_ms * MS, host_ns: 0, rate: 1.0 }
    }

    struct Wakes {
        decoder: Arc<AtomicUsize>,
        presenter: Arc<AtomicUsize>,
        control: Arc<AtomicUsize>,
    }

    fn counting() -> (SinkWakes, Wakes) {
        let counter = || {
            let n = Arc::new(AtomicUsize::new(0));
            let m = n.clone();
            (n, Arc::new(move || { m.fetch_add(1, Ordering::Relaxed); }) as Arc<dyn Fn() + Send + Sync>)
        };
        let ((decoder, d), (presenter, p), (control, c)) = (counter(), counter(), counter());
        (SinkWakes { decoder: d, presenter: p, control: c }, Wakes { decoder, presenter, control })
    }

    fn meta(stamp: VideoFrameStamp, frame: &VideoFrameSurface) -> VideoPresentedMeta {
        VideoPresentedMeta {
            stamp, presented_host_ns: 1, expected_display_host_ns: 2, media_time_ns: frame.pts_ns,
            width: frame.width, height: frame.height, presented_frames: 0, skipped_frames: 0,
            processing_ns: None, rtp: None,
        }
    }

    #[test]
    fn the_frame_covering_the_media_time_is_taken_and_later_ones_wait() {
        let VideoSurface { mut sink, mut source, .. } = VideoSurface::new(stamp(1, 0), host_at(50), SinkWakes::none());
        for (i, pts) in [0, 40, 80, 120].into_iter().enumerate() {
            sink.publish(stamp(1, i as u64), hd(i as u64 + 1, pts)).unwrap();
        }
        let (taken_stamp, taken) = source.take_due(0, None).unwrap();
        assert_eq!((taken.pts_ns, taken_stamp.presentation_id), (40 * MS, 1), "40 ms covers 50 ms; 0 ms is superseded");
        assert_eq!(source.counts(), SinkCounts { presented: 0, skipped: 1, discarded: 0 });
        assert!(source.take_due(0, None).is_none(), "80 ms is not due at 50 ms and stays pending");
        assert_eq!(source.next_due_ns(0, None), Some(30 * MS as u64), "the pending frame comes due 30 ms later");
        let (_, next) = source.take_due(30 * MS as u64, None).unwrap();
        assert_eq!(next.pts_ns, 80 * MS);
    }

    #[test]
    fn a_gap_parks_even_overdue_pictures_until_the_range_extends() {
        let (wakes, counts) = counting();
        let VideoSurface { mut sink, mut source, mut control } = VideoSurface::new(stamp(1, 0), host_at(0), wakes);
        control.set_buffered_end_ns(Some(0));
        sink.publish(stamp(1, 0), hd(0, 0)).unwrap();
        sink.publish(stamp(1, 1), hd(1, 300)).unwrap();
        assert!(source.preview().is_none());
        control.set_buffered_end_ns(Some(40 * MS));
        let (s, f) = source.take_due(500 * MS as u64, None).unwrap();
        assert_eq!(f.pts_ns, 0);
        source.presented(meta(s, &f));
        assert!(source.next_due_ns(500 * MS as u64, None).is_none());
        assert!(source.take_due(500 * MS as u64, None).is_none());
        let before = counts.presenter.load(Ordering::Relaxed);
        control.set_buffered_end_ns(None);
        control.set_buffered_end_ns(None);
        assert_eq!(counts.presenter.load(Ordering::Relaxed), before + 1);
        assert_eq!(source.take_due(500 * MS as u64, None).unwrap().1.pts_ns, 300 * MS);
        assert_eq!(source.counts().skipped, 0);
    }

    #[test]
    fn a_seek_drops_queued_and_pending_frames_and_refuses_the_old_playback() {
        let (wakes, counts) = counting();
        let VideoSurface { mut sink, mut source, mut control } = VideoSurface::new(stamp(1, 0), host_at(10), wakes);
        for i in 0..3 {
            sink.publish(stamp(1, i), hd(i + 1, i as i64 * 40)).unwrap();
        }
        assert_eq!(source.take_due(0, None).unwrap().1.pts_ns, 0);
        control.start(stamp(2, 0), SinkClockMode::Held { media_ns: 500 * MS });
        assert_eq!((counts.decoder.load(Ordering::Relaxed), counts.presenter.load(Ordering::Relaxed)), (1, 1));
        assert!(matches!(sink.publish(stamp(1, 3), hd(4, 120)), Err(VideoSinkRefusal::Stale(_))), "refused on publish");
        assert!(source.take_due(0, None).is_none(), "the pending 40 ms frame and the queued 80 ms frame are gone");
        assert_eq!(source.counts().discarded, 2);
        assert_eq!(sink.credit(), 6, "dropping the old frames returned their credit");
        // The decoder's preroll before the target is the caller's to skip; the covering frame shows.
        sink.publish(stamp(2, 0), hd(5, 480)).unwrap();
        sink.publish(stamp(2, 1), hd(6, 520)).unwrap();
        assert_eq!(source.take_due(0, None).unwrap().1.pts_ns, 480 * MS, "480 ms covers the 500 ms target");
        assert!(source.take_due(1_000 * MS as u64, None).is_none(), "a held clock never brings the next frame due");
    }

    #[test]
    fn a_seek_previews_one_buffered_picture_even_when_its_pts_rounds_up() {
        let VideoSurface { mut sink, mut source, mut control } = VideoSurface::new(stamp(1, 0), host_at(0), SinkWakes::none());
        for (generation, target) in [(2, 300), (3, 600), (4, 150)] {
            control.start(stamp(generation, 0), SinkClockMode::Held { media_ns: target * MS });
            control.set_buffered_end_ns(Some(target * MS));
            sink.publish(stamp(generation, 0), hd(0, target + 1)).unwrap();
            sink.publish(stamp(generation, 1), hd(1, target + 41)).unwrap();
            assert_eq!(source.next_due_ns(1, None), None, "a future range cannot complete a seek");
            assert!(source.take_due(1, None).is_none());
            control.set_buffered_end_ns(Some((target + 81) * MS));
            assert_eq!(source.next_due_ns(2, None), Some(2));
            let (s, first) = source.take_due(2, None).unwrap();
            assert_eq!(s, stamp(generation, 0));
            assert_eq!(source.next_due_ns(3, None), None, "only one preview in flight");
            source.presented(meta(s, &first));
            assert!(source.take_due(4, None).is_none(), "a pause holds that picture");
            control.set_clock(SinkClockMode::Audio { rate: 1.0 });
            let audio = AudioClockSnapshot { generation, played_pts_ns: (target + 41) * MS, ..Default::default() };
            assert_eq!(source.take_due(4, Some(audio)).unwrap().0, stamp(generation, 1));
        }
    }

    #[test]
    fn a_pause_holds_one_preview_and_a_resume_continues_from_it() {
        let VideoSurface { mut sink, mut source, mut control } =
            VideoSurface::new(stamp(1, 0), SinkClockMode::Held { media_ns: 100 * MS }, SinkWakes::none());
        for i in 0..4 {
            sink.publish(stamp(1, i), hd(i + 1, 80 + i as i64 * 40)).unwrap();
        }
        assert_eq!(source.take_due(5, None).unwrap().1.pts_ns, 80 * MS, "the paused preview covers 100 ms");
        assert!(source.take_due(10_000 * MS as u64, None).is_none(), "shown once, however long the pause");
        control.set_clock(SinkClockMode::Host { media_ns: 100 * MS, host_ns: 1_000 * MS as u64, rate: 2.0 });
        assert_eq!(source.next_due_ns(1_000 * MS as u64, None), Some(1_010 * MS as u64), "20 ms of media at rate 2");
        assert_eq!(source.take_due(1_020 * MS as u64, None).unwrap().1.pts_ns, 120 * MS, "140 ms of media: 120 covers it");
    }

    #[test]
    fn a_full_queue_throttles_the_decoder_and_wakes_it_with_half_the_credit() {
        let (wakes, counts) = counting();
        let VideoSurface { mut sink, mut source, .. } = VideoSurface::new(stamp(1, 0), host_at(0), wakes);
        assert_eq!(sink.credit(), 6);
        for i in 0..6 {
            sink.publish(stamp(1, i), hd(i + 1, i as i64 * 40)).unwrap();
        }
        let refused = sink.publish(stamp(1, 6), hd(7, 240));
        let Err(VideoSinkRefusal::Full(kept)) = refused else { panic!("expected Full") };
        assert_eq!(kept.frame_id, 7, "the decoder keeps the refused frame");
        assert_eq!(source.take_due(0, None).unwrap().1.pts_ns, 0);
        assert_eq!(counts.decoder.load(Ordering::Relaxed), 0, "two free slots of six are not worth a wake");
        let _ = source.take_due(80 * MS as u64, None).unwrap();
        assert_eq!(source.counts().skipped, 1);
        assert_eq!(counts.decoder.load(Ordering::Relaxed), 1, "four free slots wake the decoder once");
        assert!(sink.wait_for_credit());
        sink.publish(stamp(1, 6), kept).unwrap();
    }

    #[test]
    fn a_large_format_charges_reordering_before_the_first_picture_is_shown() {
        let (wakes, counts) = counting();
        let VideoSurface { mut sink, mut source, .. } = VideoSurface::new(stamp(1, 0), host_at(0), wakes);
        sink.set_format(3840, 2160, VideoPixelLayout::GpuBiplanarNv12);
        assert_eq!(sink.decode_credit(0), 4);
        for i in 0..2 {
            sink.publish(stamp(1, i), frame(i, i as i64 * 40, 3840, 2160, VideoPixelLayout::GpuBiplanarNv12)).unwrap();
        }
        assert_eq!(sink.decode_credit(2), 0);
        assert_eq!(source.take_due(0, None).unwrap().1.pts_ns, 0);
        assert_eq!(counts.decoder.load(Ordering::Relaxed), 1);
        assert_eq!(sink.decode_credit(2), 2);
        assert_eq!(sink.decode_credit(8), 1, "an earlier packet can unblock a deep reorder");
    }

    #[test]
    fn envelopes_follow_the_format() {
        use VideoPixelLayout::*;
        assert_eq!(SurfaceEnvelope::for_format(1920, 1080, GpuBiplanarNv12).surfaces(), 11);
        assert_eq!(SurfaceEnvelope::for_format(1920, 1080, GpuBiplanarNv12).queued, 6);
        assert_eq!(SurfaceEnvelope::for_format(3840, 2160, GpuBiplanarNv12).queued, 4);
        assert_eq!(SurfaceEnvelope::for_format(3840, 2160, GpuBiplanarP010).queued, 3);
        assert_eq!(SurfaceEnvelope::for_format(7680, 4320, GpuBiplanarNv12).queued, 2);
        assert_eq!(SurfaceEnvelope::for_format(u32::MAX, u32::MAX, CpuRgba8).queued, 2);
        assert_eq!(SurfaceEnvelope::for_format(1920, 1080, GpuBiplanarP010).queued, 4, "1080p P010 weighs like 1440p NV12");
        let VideoSurface { mut sink, .. } = VideoSurface::new(stamp(1, 0), host_at(0), SinkWakes::none());
        sink.publish(stamp(1, 0), frame(1, 0, 3840, 2160, GpuBiplanarP010)).unwrap();
        assert_eq!(sink.credit(), 2, "a 4K P010 frame shrinks the queue to three");
    }

    #[test]
    fn the_end_waits_for_the_drain_the_last_presentation_and_the_audio() {
        let (wakes, counts) = counting();
        let audio_clock = SinkClockMode::Audio { rate: 1.0 };
        let VideoSurface { mut sink, mut source, control } = VideoSurface::new(stamp(3, 0), audio_clock, wakes);
        let audio = |played_ms: i64, drained_eos| Some(AudioClockSnapshot {
            played_pts_ns: played_ms * MS, host_time_ns: 0, buffered_frames: 0, generation: 3, drained_eos,
        });
        sink.publish(stamp(3, 0), hd(1, 0)).unwrap();
        sink.publish(stamp(3, 1), hd(2, 40)).unwrap();
        sink.finish(stamp(3, 1));
        assert!(!control.ended());
        let (first_stamp, first) = source.take_due(0, audio(10, false)).unwrap();
        source.presented(meta(first_stamp, &first));
        assert!(!control.ended(), "the 40 ms frame is still pending");
        let (last_stamp, last) = source.take_due(0, audio(45, false)).unwrap();
        assert!(!control.ended(), "taken is not yet presented");
        source.presented(meta(last_stamp, &last));
        assert!(!control.ended(), "the audio still plays");
        let before = counts.control.load(Ordering::Relaxed);
        assert!(source.take_due(0, audio(50, true)).is_none());
        assert_eq!(counts.control.load(Ordering::Relaxed), before + 1, "the armed control end is woken for the end");
        assert!(control.ended());
        let stale = AudioClockSnapshot { generation: 2, ..audio(50, true).unwrap() };
        let VideoSurface { mut sink, mut source, control } = VideoSurface::new(stamp(3, 0), audio_clock, SinkWakes::none());
        sink.finish(stamp(3, 0));
        assert!(source.take_due(0, Some(stale)).is_none());
        assert!(!control.ended(), "audio of another seek generation does not end this playback");
    }

    #[test]
    fn an_ordered_configuration_switch_reports_the_format_of_each_accepted_picture() {
        let (wakes, counts) = counting();
        let VideoSurface { mut sink, mut source, mut control } = VideoSurface::new(stamp(1, 0), host_at(0), wakes);
        let switched = VideoFrameStamp { config_gen: 2, ..stamp(1, 1) };
        assert!(matches!(sink.publish(switched, hd(2, 40)), Err(VideoSinkRefusal::Stale(_))));
        let mut publisher = crate::feeder::SinkPublisher::new(sink);
        publisher.decoded_with_config(1, 1, Arc::unwrap_or_clone(hd(1, 0)));
        publisher.decoded_with_config(1, 2, Arc::unwrap_or_clone(frame(2, 40, 1280, 720, VideoPixelLayout::GpuBiplanarNv12)));
        publisher.drain();
        let (s, old) = source.take_due(0, None).unwrap();
        assert_eq!(s, stamp(1, 0));
        source.presented(meta(s, &old));
        let (s, new) = source.take_due(40 * MS as u64, None).unwrap();
        assert_eq!(s, switched);
        source.presented(meta(stamp(1, 1), &new));
        assert_eq!(control.counts().presented, 1, "an older configuration cannot acknowledge this picture");
        source.presented(meta(s, &new));
        let record = control.presented_after(1).unwrap();
        assert_eq!((record.stamp.config_gen, record.width, record.height), (2, 1280, 720));
        assert_eq!(counts.control.load(Ordering::Relaxed), 1, "the size change wakes the page");
    }

    #[test]
    fn a_shorter_audio_track_leaves_the_tail_on_a_running_clock() {
        let VideoSurface { mut sink, mut source, control } =
            VideoSurface::new(stamp(3, 0), SinkClockMode::Audio { rate: 2.0 }, SinkWakes::none());
        let audio = Some(AudioClockSnapshot {
            played_pts_ns: 100 * MS, host_time_ns: 50 * MS as u64, generation: 3, drained_eos: true, ..Default::default()
        });
        sink.publish(stamp(3, 0), hd(10, 140)).unwrap();
        sink.finish(stamp(3, 0));
        let due = 70 * MS as u64;
        assert_eq!(source.next_due_ns(50 * MS as u64, audio), Some(due));
        assert!(source.take_due(due - 1, audio).is_none());
        let (s, f) = source.take_due(due, audio).unwrap();
        source.presented(meta(s, &f));
        assert!(source.next_due_ns(due, audio).is_none());
        assert!(control.ended());
    }

    #[test]
    fn video_frame_callbacks_arm_and_recheck_and_skip_old_playbacks() {
        let (wakes, counts) = counting();
        let VideoSurface { mut sink, mut source, mut control } = VideoSurface::new(stamp(1, 0), SinkClockMode::Live, wakes);
        assert!(control.presented_after(0).is_none(), "nothing presented: the call arms a wake");
        sink.publish(stamp(1, 0), hd(1, 0)).unwrap();
        let (s, f) = source.take_due(0, None).unwrap();
        source.presented(VideoPresentedMeta { presented_frames: 99, ..meta(s, &f) });
        assert_eq!(counts.control.load(Ordering::Relaxed), 1);
        let record = control.presented_after(0).unwrap();
        assert_eq!((record.presented_frames, record.media_time_ns), (1, 0), "the source counts, not the caller");
        assert!(control.presented_after(1).is_none());
        sink.publish(stamp(1, 1), hd(2, 40)).unwrap();
        let (s, f) = source.take_due(0, None).unwrap();
        assert_eq!(counts.control.load(Ordering::Relaxed), 1, "taking is not presenting");
        source.presented(meta(s, &f));
        assert_eq!(counts.control.load(Ordering::Relaxed), 2, "the armed wake fires once per arming");
        control.start(stamp(2, 0), SinkClockMode::Live);
        assert!(control.presented_after(0).is_none(), "the record of the earlier playback is not reported");
        assert_eq!(control.counts().presented, 2, "presented frames never fall across playbacks");
        assert!(!source.retired());
        drop(control);
        assert!(source.retired(), "the page withdrew the placement");
    }

    #[test]
    fn a_preview_survives_backpressure_and_only_accepted_pictures_reach_the_page() {
        let (wakes, counts) = counting();
        let VideoSurface { mut sink, mut source, mut control } = VideoSurface::new(stamp(1, 0), host_at(0), wakes);
        assert!(source.preview().is_none());
        let display = Arc::new(AtomicUsize::new(0));
        let wake = display.clone();
        let control: &mut dyn VideoSurfaceControl = &mut control;
        sink.publish(stamp(1, 0), hd(1, 0)).unwrap();
        assert_eq!(counts.presenter.load(Ordering::Relaxed), 1, "initial wake goes to page");
        assert_eq!(control.queued_end_ns(), Some(40 * MS));
        let (first_stamp, first) = source.preview().unwrap();
        source.set_presenter_wake(Arc::new(move || { wake.fetch_add(1, Ordering::Relaxed); }));
        assert_eq!(control.counts().presented, 0, "an offer is not an acknowledgment");
        assert!(control.displayed_picture().is_none());
        assert_eq!(source.next_due_ns(0, None), Some(0), "the first picture may be retried");
        let (s, f) = source.take_due(0, None).unwrap();
        assert!(Arc::ptr_eq(&f, &first));
        assert_eq!(s, first_stamp);
        source.presented(meta(s, &f));
        source.presented(meta(s, &f));
        drop(f);
        assert_eq!(control.counts().presented, 1, "duplicate acknowledgments do not count");
        assert!(Arc::ptr_eq(&control.displayed_picture().unwrap(), &first));
        assert_eq!(source.next_due_ns(0, None), None);
        sink.publish(stamp(1, 1), hd(2, 40)).unwrap();
        assert_eq!(display.load(Ordering::Relaxed), 1, "refill wakes the display directly");
        assert_eq!(counts.presenter.load(Ordering::Relaxed), 1);
        let (s, f) = source.take_due(40 * MS as u64, None).unwrap();
        let weak = Arc::downgrade(&first);
        drop(first);
        control.start(stamp(2, 0), host_at(80));
        source.presented(meta(s, &f));
        assert_eq!(control.counts().presented, 1, "a seek retires outstanding submissions");
        assert!(control.displayed_picture().is_none());
        assert_eq!(control.queued_end_ns(), None);
        assert!(weak.upgrade().is_none(), "records do not pin retired surfaces");
    }

    #[test]
    fn permanent_refusal_stops_presenting_until_the_next_playback() {
        let VideoSurface { mut sink, mut source, mut control } = VideoSurface::new(stamp(1, 0), host_at(0), SinkWakes::none());
        sink.publish(stamp(1, 0), hd(1, 0)).unwrap();
        sink.publish(stamp(1, 1), hd(2, 40)).unwrap();
        let (s, _) = source.take_due(0, None).unwrap();
        source.rejected(s);
        assert!(control.presentation_failed());
        assert_eq!(source.next_due_ns(0, None), None);
        assert!(source.take_due(40 * MS as u64, None).is_none());
        control.start(stamp(2, 0), host_at(0));
        sink.publish(stamp(2, 0), hd(3, 0)).unwrap();
        assert!(!control.presentation_failed());
        assert_eq!(source.take_due(0, None).unwrap().0, stamp(2, 0));
    }

    #[test]
    fn end_watch_does_not_wake_for_each_picture_and_more_input_withdraws_the_end() {
        let (wakes, counts) = counting();
        let VideoSurface { mut sink, mut source, control } = VideoSurface::new(stamp(1, 0), host_at(0), wakes);
        assert!(!control.ended());
        sink.publish(stamp(1, 0), hd(1, 0)).unwrap();
        sink.publish(stamp(1, 1), hd(2, 40)).unwrap();
        sink.finish(stamp(1, 0));
        let (s, f) = source.preview().unwrap();
        source.presented(meta(s, &f));
        assert_eq!(counts.control.load(Ordering::Relaxed), 0);
        assert_eq!(source.next_due_ns(0, None), Some(40 * MS as u64));
        let (s, f) = source.take_due(40 * MS as u64, None).unwrap();
        source.presented(meta(s, &f));
        assert!(control.ended());
        assert_eq!(counts.control.load(Ordering::Relaxed), 1);
        sink.publish(stamp(1, 2), hd(3, 80)).unwrap();
        assert!(!control.ended());
        let (s, f) = source.take_due(80 * MS as u64, None).unwrap();
        source.presented(meta(s, &f));
        assert!(!control.ended());
        sink.finish(stamp(1, 0));
        assert!(source.next_due_ns(80 * MS as u64, None).is_none());
        assert!(control.ended());
        drop(f);
        drop(source);
        assert!(control.displayed_picture().is_none(), "a withdrawn presenter left only a weak record");
    }

    #[test]
    fn a_live_stream_shows_the_latest_frame() {
        let VideoSurface { mut sink, mut source, .. } = VideoSurface::new(stamp(1, 0), SinkClockMode::Live, SinkWakes::none());
        for i in 0..3 {
            sink.publish(stamp(1, i), hd(i + 1, i as i64 * 40)).unwrap();
        }
        assert_eq!(source.take_due(0, None).unwrap().1.frame_id, 3);
        assert_eq!(source.counts().skipped, 2);
        assert!(source.take_due(0, None).is_none());
    }

    #[test]
    fn frames_cross_threads_in_order_without_loss_or_spinning() {
        use std::sync::atomic::AtomicBool;
        let parked = Arc::new(AtomicUsize::new(0));
        let decoder_thread: Arc<std::sync::OnceLock<std::thread::Thread>> = Arc::default();
        let presenter_thread: Arc<std::sync::OnceLock<std::thread::Thread>> = Arc::default();
        let unpark = |slot: &Arc<std::sync::OnceLock<std::thread::Thread>>| {
            let slot = slot.clone();
            Arc::new(move || { if let Some(t) = slot.get() { t.unpark(); } }) as Arc<dyn Fn() + Send + Sync>
        };
        let wakes = SinkWakes { decoder: unpark(&decoder_thread), presenter: unpark(&presenter_thread), control: Arc::new(|| {}) };
        let VideoSurface { mut sink, mut source, .. } = VideoSurface::new(stamp(1, 0), SinkClockMode::Live, wakes);
        const FRAMES: u64 = 5_000;
        let done = Arc::new(AtomicBool::new(false));
        let producer = {
            let (slot, parked) = (decoder_thread.clone(), parked.clone());
            std::thread::spawn(move || {
                slot.set(std::thread::current()).unwrap();
                let mut i = 0;
                while i < FRAMES {
                    match sink.publish(stamp(1, i), hd(i + 1, i as i64)) {
                        Ok(()) => i += 1,
                        Err(VideoSinkRefusal::Full(_)) => {
                            parked.fetch_add(1, Ordering::Relaxed);
                            std::thread::park_timeout(std::time::Duration::from_millis(50));
                        }
                        Err(VideoSinkRefusal::Stale(_)) => unreachable!(),
                    }
                }
                sink.finish(stamp(1, FRAMES - 1));
            })
        };
        let consumer = {
            let (slot, done) = (presenter_thread.clone(), done.clone());
            std::thread::spawn(move || {
                slot.set(std::thread::current()).unwrap();
                let (mut last, mut seen) = (0u64, 0u64);
                while source.counts().presented + source.counts().skipped < FRAMES {
                    match source.take_due(0, None) {
                        Some((s, f)) => {
                            assert!(f.frame_id > last, "frames arrive in order");
                            last = f.frame_id;
                            seen += 1;
                            source.presented(meta(s, &f));
                        }
                        None => std::thread::park_timeout(std::time::Duration::from_millis(50)),
                    }
                }
                done.store(true, Ordering::Release);
                (seen, source.counts())
            })
        };
        producer.join().unwrap();
        let (seen, counts) = consumer.join().unwrap();
        assert!(done.load(Ordering::Acquire));
        assert_eq!(counts.presented + counts.skipped, FRAMES, "every frame was shown or superseded");
        assert_eq!((seen, counts.discarded), (counts.presented, 0));
        assert!(parked.load(Ordering::Relaxed) < FRAMES as usize, "a full queue parks the decoder instead of spinning");
    }
}
