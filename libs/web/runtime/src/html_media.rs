//! `HTMLMediaElement`, `HTMLVideoElement`, `HTMLAudioElement`, global `Audio()`,
//! A/V sync playback clock, decoder feeding, seeking, `requestVideoFrameCallback`,
//! and progressive `<video src>` / `<audio src>` handling.
#![forbid(unsafe_code)]

use crate::custom_elements_js::set_attr as ce_attr;
use crate::dom_bindings::reserve;
use crate::events_js::dispatch;
use crate::fetch_js::Capability;
use crate::fetch_worker::{DecodedPayload, ResourceKind};
use crate::js_host::{accessor, arg, field, method, own, prop, with_host, HostAction, HostClass, WebHost};
use crate::media_codecs::can_play_type;
use crate::media_stream_player::{self, SrcObjectKind, StreamPlayerMap};
use crate::mse_engine::{
    build_progressive_ms, ProgressiveReader, MediaSourceReadyState, MediaSourceState, MseError, PendingSbOp,
};
use crate::mse_js::{alloc_media_error, alloc_playback_quality, alloc_time_ranges};
use crate::scripts::ReadyState;
use crate::session::{Events, PageSession};
use crate::tree_build::Videos;
use crate::{ResourceOp, RuntimeConfig, RuntimeEvent};
use makepad_compact_str::CompactStr;
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{GcTracer, JsContext, JsException, JsValue, ObjId, PropFlags};
use makepad_web_css::FastSet;
use makepad_web_dom::{Namespace, NodeId};
use makepad_web_net::{RequestDestination, Url};
use makepad_web_types::media::{
    host_instant, host_now_ns, host_ns_at, AudioClockSnapshot, MediaAudioTap, MediaCodecSupport, MediaDecoderSession,
    SinkClockMode, VideoFrameStamp, VideoFrameSurface, VideoHandle, VideoPresentedMeta, VideoSurfaceControl, VideoSurfaceSource,
};
use makepad_web_types::Size;
#[path = "html_media_mse.rs"]
mod html_media_mse;
#[path = "mse_worker.rs"]
pub(crate) mod mse_worker;
use html_media_mse::*;
#[path = "video_schedule.rs"]
mod video_schedule;
use video_schedule::VideoSchedule;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{atomic::{AtomicBool, Ordering}, Arc, Mutex};
use std::time::Duration;

const HAVE_NOTHING: u8 = 0; const HAVE_METADATA: u8 = 1; const HAVE_CURRENT_DATA: u8 = 2; const HAVE_FUTURE_DATA: u8 = 3; const HAVE_ENOUGH_DATA: u8 = 4;
const NETWORK_EMPTY: u8 = 0; const NETWORK_IDLE: u8 = 1; const NETWORK_LOADING: u8 = 2; const NETWORK_NO_SOURCE: u8 = 3;
const AUDIO_INTERPOLATION_NS: i64 = 100_000_000;
const EARLY_PRESENT_TOLERANCE_NS: i64 = 5_000_000;
const TIMEUPDATE_INTERVAL_NS: u64 = 250_000_000;
const REBUFFER_THRESHOLD_NS: i64 = 250_000_000;
/// Buffered media ahead of the position for `HAVE_FUTURE_DATA`, and above which for `HAVE_ENOUGH_DATA`.
const FUTURE_DATA_NS: i64 = 10_000_000;
const ENOUGH_DATA_NS: i64 = 50_000_000;
const MEDIA_POLL: Duration = Duration::from_millis(8);
/// In the media element's task queue, the automatic selection of a `<track>` rather than an event.
const TRACK_SELECTION: &str = "trackselection";

/// A queued `audioTracks` / `videoTracks` change for one `SourceBuffer`.
pub(crate) enum TrackOp {
    /// Each language is `None` when the buffer has no track of that kind.
    Add { buffer: ObjId, node: Option<NodeId>, audio: Option<String>, video: Option<String> },
    /// The tracks of `node`'s own progressive resource, by language as for `Add`; `None`
    /// forgets them.
    Resource { node: NodeId, tracks: Option<(Option<String>, Option<String>)> },
    Remove(ObjId),
}

pub(crate) struct MediaSourceRecord {
    pub state: MediaSourceState,
    pub obj: ObjId,
    pub source_buffers_obj: ObjId,
    pub active_source_buffers_obj: ObjId,
    /// A worker's source whose `handle` was read.
    pub worker: Option<mse_worker::WorkerSource>,
}
pub(crate) struct SourceBufferRecord {
    pub ms_id: u64,
    pub obj: ObjId,
    /// Last snapshot returned by `SourceBuffer.buffered`.
    pub buffered: Option<ObjId>,
    pub append_promise: Option<Capability>,
}

/// Sorted, disjoint playback intervals. The active interval is normally
/// extended in place. Only a jump needs to locate a different interval.
#[derive(Default)]
struct PlayedRanges {
    spans: Vec<(i64, i64)>,
    active: usize,
}

impl PlayedRanges {
    fn record(&mut self, start: i64, end: i64) {
        if end <= start { return; }
        if !self.spans.get(self.active).is_some_and(|&(s, e)| s <= start && start <= e) {
            self.active = self.spans.partition_point(|&(_, e)| e < start);
        }
        let i = self.active;
        if i == self.spans.len() || end < self.spans[i].0 {
            self.spans.insert(i, (start, end));
            return;
        }
        let mut last = i;
        while last + 1 < self.spans.len() && self.spans[last + 1].0 <= end { last += 1; }
        self.spans[i] = (start.min(self.spans[i].0), end.max(self.spans[last].1));
        if last > i { self.spans.drain(i + 1..=last); }
    }
}

/// A frame snapshots the ordered registrations. Keep the handle with the callback
/// until invocation so another callback on that frame can still cancel it.
#[derive(Default)]
pub(crate) struct VideoFrameRequests(Vec<(u64, (u32, ObjId))>);

impl VideoFrameRequests {
    pub fn is_empty(&self) -> bool { self.0.is_empty() }
}

impl IntoIterator for VideoFrameRequests {
    type Item = (u64, (u32, ObjId));
    type IntoIter = std::vec::IntoIter<Self::Item>;
    fn into_iter(self) -> Self::IntoIter { self.0.into_iter() }
}

/// What a `requestVideoFrameCallback` receives about the frame handed to composition.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VideoFrameTiming {
    /// When the frame was handed to composition, on the page clock.
    pub presentation_ms: f64,
    /// When it is expected on screen: the first display beat after the handoff.
    pub expected_display_ms: f64,
    pub media_time: f64,
    pub width: u32,
    pub height: u32,
    pub presented_frames: u32,
    /// The RTP timestamp of a frame from a peer.
    pub rtp: Option<u32>,
}

/// A frame callback that is due.
pub struct DueVideoFrameCallback {
    pub node: NodeId,
    pub callback: (u32, ObjId),
    pub timing: VideoFrameTiming,
}

/// The display's beat, measured from the render opportunities the page is given. Nothing is
/// assumed about the display: until two opportunities were seen, a frame is expected on screen
/// when it was handed over.
#[derive(Clone, Copy, Debug, Default)]
pub struct DisplayBeats {
    last_ms: Option<f64>,
    /// The latest intervals between opportunities; zero where none was measured yet.
    intervals: [f64; DisplayBeats::SAMPLES],
    next: usize,
}

impl DisplayBeats {
    const SAMPLES: usize = 8;
    /// A longer gap is a pause in rendering, not a display beat.
    const LONGEST_BEAT_MS: f64 = 100.0;

    pub fn opportunity(&mut self, now_ms: f64) {
        if let Some(last) = self.last_ms {
            let interval = now_ms - last;
            if interval > 0.0 && interval <= Self::LONGEST_BEAT_MS {
                self.intervals[self.next] = interval;
                self.next = (self.next + 1) % Self::SAMPLES;
            }
        }
        self.last_ms = Some(now_ms);
    }

    /// The median measured interval: a missed beat or a late opportunity does not move it.
    pub fn interval_ms(&self) -> Option<f64> {
        let mut measured = self.intervals;
        measured.sort_by(|a, b| b.total_cmp(a));
        let n = measured.iter().take_while(|&&interval| interval > 0.0).count();
        (n > 0).then(|| measured[n / 2])
    }

    /// The first beat after `presentation_ms`, on the page clock's 125 µs grid.
    pub fn expected_display_ms(&self, presentation_ms: f64) -> f64 {
        let (Some(last), Some(interval)) = (self.last_ms, self.interval_ms()) else { return presentation_ms };
        let beats = ((presentation_ms - last) / interval).floor().max(0.0) + 1.0;
        ((last + beats * interval) * 8.0).floor().max(presentation_ms * 8.0) / 8.0
    }

    /// The timing of a frame handed to composition at `presentation_ms`.
    pub fn timing(&self, presentation_ms: f64, media_time: f64, (width, height): (u32, u32), presented_frames: u32, rtp: Option<u32>) -> VideoFrameTiming {
        VideoFrameTiming {
            presentation_ms, expected_display_ms: self.expected_display_ms(presentation_ms), media_time, width, height,
            presented_frames, rtp,
        }
    }
}

struct OfferedSource {
    source: Box<dyn VideoSurfaceSource>,
    preview: Option<VideoPresentedMeta>,
}

impl OfferedSource {
    fn accept(mut self, presented_host_ns: u64, expected_display_host_ns: u64) -> Box<dyn VideoSurfaceSource> {
        if let Some(meta) = self.preview {
            self.source.presented(VideoPresentedMeta { presented_host_ns, expected_display_host_ns, ..meta });
        }
        self.source
    }
}

struct SourceOffer {
    slot: Mutex<Option<OfferedSource>>,
    fallback: Option<(makepad_lock_free::Producer<OfferedSource>, Option<Arc<dyn Fn() + Send + Sync>>)>,
}

impl Drop for SourceOffer {
    fn drop(&mut self) {
        // A software or cross-process host took just the picture. The last event
        // clone can disappear after the page went to sleep awaiting presentation.
        let Some((sender, wake)) = &mut self.fallback else { return };
        let Some(untaken) = self.slot.get_mut().unwrap_or_else(|e| e.into_inner()).take() else { return };
        let _ = sender.push(untaken);
        if let Some(wake) = wake { wake(); }
    }
}

/// A presenting end on its way from the page to the host's display, taken once. Clones share
/// it and whoever takes it first owns it. It never leaves the process: the wire leaves it behind.
#[derive(Clone, Default)]
pub struct VideoSourceHandoff(Option<Arc<SourceOffer>>);

impl VideoSourceHandoff {
    pub fn new(source: Box<dyn VideoSurfaceSource>) -> Self {
        let slot = Mutex::new(Some(OfferedSource { source, preview: None }));
        Self(Some(Arc::new(SourceOffer { slot, fallback: None })))
    }

    fn offer(source: Box<dyn VideoSurfaceSource>, preview: VideoPresentedMeta, wake: Option<Arc<dyn Fn() + Send + Sync>>)
        -> (Self, VideoPresenter)
    {
        let slot = Mutex::new(Some(OfferedSource { source, preview: Some(preview) }));
        // The source is unique. At most one value can ever be returned.
        let (sender, receiver) = makepad_lock_free::ring(1);
        let pending = Self(Some(Arc::new(SourceOffer { slot, fallback: Some((sender, wake)) })));
        (pending, VideoPresenter::Offered(receiver))
    }

    /// A decoded lead's end; empty when the lead holds no picture to advance.
    fn lead(lead: VideoSchedule, playback: VideoFrameStamp) -> Self {
        if lead.active() { Self::new(Box::new(LeadSource { lead, playback })) } else { Self::default() }
    }

    /// Whether an end is still here to take.
    pub fn active(&self) -> bool {
        self.0.as_ref().is_some_and(|offer| offer.slot.lock().unwrap_or_else(|e| e.into_inner()).is_some())
    }

    fn take_offer(&self) -> Option<OfferedSource> {
        self.0.as_ref()?.slot.lock().unwrap_or_else(|e| e.into_inner()).take()
    }

    /// Takes the end, leaving the first picture due if the host could not import it yet.
    pub fn take(&self) -> Option<Box<dyn VideoSurfaceSource>> {
        Some(self.take_offer()?.source)
    }

    /// The host accepted the accompanying picture. Record that handoff on the display clock
    /// and give the host the presenting end for all subsequent frames.
    pub fn take_at(&self, presented_host_ns: u64, expected_display_host_ns: u64) -> Option<Box<dyn VideoSurfaceSource>> {
        Some(self.take_offer()?.accept(presented_host_ns, expected_display_host_ns))
    }
}

impl PartialEq for VideoSourceHandoff {
    fn eq(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (a, b) => a.is_none() && b.is_none(),
        }
    }
}

impl Eq for VideoSourceHandoff {}

impl std::fmt::Debug for VideoSourceHandoff {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.active() { "VideoSourceHandoff(pending)" } else { "VideoSourceHandoff(empty)" })
    }
}

/// The host display's end of a decoded lead: it advances the pictures the page decoded ahead,
/// by the lead's own clock (it reads the element's audio itself), while the page is busy.
struct LeadSource {
    lead: VideoSchedule,
    playback: VideoFrameStamp,
}

impl VideoSurfaceSource for LeadSource {
    fn take_due(&mut self, now_ns: u64, _: Option<AudioClockSnapshot>) -> Option<(VideoFrameStamp, Arc<VideoFrameSurface>)> {
        let frame = self.lead.take_due(host_instant(now_ns))?;
        let stamp = self.playback;
        self.playback.presentation_id += 1;
        Some((stamp, Arc::new(frame)))
    }

    /// The lead counts a picture shown when it is taken.
    fn presented(&mut self, _: VideoPresentedMeta) {}

    fn next_due_ns(&mut self, _: u64, _: Option<AudioClockSnapshot>) -> Option<u64> {
        self.lead.next_due().map(host_ns_at)
    }

    fn retired(&self) -> bool {
        !self.lead.active()
    }
}

/// Exactly one consumer reads the sink. Clients without a local compositor (including a
/// software embedder) leave the offer untouched and continue taking frames on page turns.
enum VideoPresenter {
    Starting(Box<dyn VideoSurfaceSource>),
    Offered(makepad_lock_free::Consumer<OfferedSource>),
    Compositor,
    Page(Box<dyn VideoSurfaceSource>),
}

struct SurfacePlayback {
    control: Box<dyn VideoSurfaceControl>,
    presenter: VideoPresenter,
    clock: SinkClockMode,
    has_audio: bool,
    received: u64,
}

impl SurfacePlayback {
    fn set_clock(&mut self, clock: SinkClockMode) {
        if self.clock == clock { return; }
        self.clock = clock;
        self.control.set_clock(clock);
    }

    /// Resolve a one-shot offer when every consumer has finished with the resource update.
    /// While an update is still in flight the page leaves its source alone.
    fn resolve_offer(&mut self) {
        let VideoPresenter::Offered(receiver) = &mut self.presenter else { return };
        let Some(offer) = receiver.pop() else { return };
        let now = host_now_ns();
        self.presenter = VideoPresenter::Page(offer.accept(now, now));
    }

    fn sync_clock(&mut self, playing: bool, rate: f64, media_ns: i64) {
        // A volume or mute change must not re-anchor a running host clock.
        if playing && !self.has_audio && matches!(self.clock, SinkClockMode::Host { rate: current, .. } if current == rate) {
            return;
        }
        self.set_clock(SinkClockMode::of_element(playing, rate, self.has_audio, media_ns, host_now_ns()));
    }
}

struct MediaRangeLoad {
    url: Url,
    cors: Option<bool>,
    requested: Option<std::ops::Range<u64>>,
    representation: Option<(String, u64, Option<String>)>,
    reader: ProgressiveReader,
}

impl MediaRangeLoad {
    fn validate(&mut self, url: &Url, headers: &[(CompactStr, CompactStr)], length: usize) -> Option<(u64, u64)> {
        let request = self.requested.take()?;
        let header = |key: &str| {
            let mut values = headers.iter().filter(|(k, _)| k.eq_ignore_ascii_case(key));
            let value = values.next()?.1.trim();
            values.next().is_none().then_some(value)
        };
        let (unit, value) = header("Content-Range")?.split_once(' ')?;
        if !unit.eq_ignore_ascii_case("bytes") || length == 0 { return None; }
        let (span, size) = value.split_once('/')?;
        let (start, last) = span.split_once('-')?;
        let size: u64 = size.parse().ok()?;
        let start: u64 = start.parse().ok()?;
        let end = last.parse::<u64>().ok()?.checked_add(1)?;
        if start != request.start || end > request.end.min(size) || end.checked_sub(start)? != length as u64 {
            return None;
        }
        let validator = header("ETag").or_else(|| header("Last-Modified")).map(str::to_owned);
        let identity = (url.to_string(), size, validator);
        if self.representation.as_ref().is_some_and(|previous| previous != &identity) { return None; }
        self.representation = Some(identity);
        Some((start, size))
    }
}

pub(crate) struct MediaPlayerState {
    range_load: Option<MediaRangeLoad>,
    pub video_handle: VideoHandle,
    pub current_src: String,
    pub src_object: Option<SrcObjectKind>,
    pub attached_ms: Option<u64>,
    pub progressive_ms: Option<MediaSourceState>,
    /// The bridge publishing shared track roots to `progressive_ms`.
    pub worker_source: Option<Arc<mse_worker::MseBridge>>,
    pub session: Option<Box<dyn MediaDecoderSession>>,
    pub load_gen: u64, pub seek_generation: u64, pub needs_seek_preroll: bool, pub pending_seek_flush: bool,
    pub ready_state: u8, pub network_state: u8,
    pub paused: bool, pub ended: bool, pub seeking: bool, pub fired_playing: bool, pub stalled: bool,
    pub current_time_ns: i64, pub duration_ns: Option<i64>,
    /// Before metadata, the default playback start. Afterward, a currentTime
    /// assignment remains observable until the next media step.
    script_time: Option<f64>,
    /// The first clock reading in a task, shared with its microtasks.
    sampled_time: Option<(u64, f64)>,
    played: PlayedRanges,
    pub playback_rate: f64, pub default_playback_rate: f64,
    pub volume: f32, pub muted: bool, pub default_muted: bool,
    pub anchor_pts_ns: i64, pub anchor_wall_ns: u64,
    pub last_audio_pts_ns: Option<i64>, pub last_audio_wall_ns: u64,
    pub last_timeupdate_wall_ns: u64,
    pub decoded_queue: VecDeque<VideoFrameSurface>,
    schedule: Option<Arc<video_schedule::DecodedLead>>,
    surface: Option<SurfacePlayback>,
    surface_requested: bool,
    pub current_frame: Option<VideoFrameSurface>,
    pub video_width: u32, pub video_height: u32,
    pub presented_video_frames: u32, pub dropped_video_frames: u32, pub corrupted_video_frames: u32,
    pub error: Option<(u16, String)>,
    pub play_promises: Vec<Capability>,
    pub vfc_callbacks: VideoFrameRequests, pub next_vfc_id: u32,
    video_suspended: bool,
    pub video_eos_sent: bool, pub audio_eos_sent: bool, pub has_ever_presented: bool, pub fired_loadeddata: bool,
    pub tab_muted: bool, pub taint_flag: Arc<AtomicBool>, pub audio_tap: Option<Arc<dyn MediaAudioTap>>,
    /// The `<source>` child being loaded; `None` when the element's `src` is.
    candidate: Option<NodeId>,
    /// The `<source>` considered before `candidate`, where selection resumes if the candidate
    /// is moved away; once every child has failed, the last one considered.
    previous_source: Option<NodeId>,
    /// Every `<source>` child has failed: one inserted after them is tried.
    awaiting_source: bool,
    /// HTML's "can autoplay" flag, cleared by `play()`, `pause()` and autoplay itself.
    pub autoplay_blocked: bool,
}

impl MediaPlayerState {
    fn new(video_handle: VideoHandle, muted: bool) -> Self {
        Self {
            video_handle, current_src: String::new(), src_object: None, attached_ms: None,
            progressive_ms: None, range_load: None, worker_source: None, session: None, load_gen: 0, seek_generation: 0, needs_seek_preroll: false, pending_seek_flush: false,
            ready_state: HAVE_NOTHING, network_state: NETWORK_EMPTY, paused: true, ended: false,
            seeking: false, fired_playing: false, stalled: false, current_time_ns: 0, duration_ns: None,
            script_time: None, sampled_time: None, played: PlayedRanges::default(),
            playback_rate: 1.0, default_playback_rate: 1.0, volume: 1.0, muted, default_muted: muted,
            anchor_pts_ns: 0, anchor_wall_ns: 0, last_audio_pts_ns: None, last_audio_wall_ns: 0,
            last_timeupdate_wall_ns: 0, decoded_queue: VecDeque::new(), schedule: None, current_frame: None,
            surface: None, surface_requested: false,
            video_width: 0, video_height: 0, presented_video_frames: 0, dropped_video_frames: 0,
            corrupted_video_frames: 0, error: None, play_promises: Vec::new(), vfc_callbacks: VideoFrameRequests::default(),
            next_vfc_id: 0, video_suspended: false, video_eos_sent: false, audio_eos_sent: false, has_ever_presented: false, fired_loadeddata: false,
            tab_muted: false, taint_flag: Arc::new(AtomicBool::new(false)), audio_tap: None,
            candidate: None, previous_source: None, awaiting_source: false, autoplay_blocked: false,
        }
    }

    fn current_time(&self) -> f64 {
        self.script_time.unwrap_or(self.current_time_ns as f64 / 1e9)
    }

    fn time_for_script(&mut self, task: u64) -> f64 {
        if self.script_time.is_some() || self.seeking || self.error.is_some() { return self.current_time(); }
        if let Some((_, time)) = self.sampled_time.filter(|&(read, _)| read == task) { return time; }
        // The mixer and compositor can advance between tasks without a page tick.
        let time = self.display_time_ns() as f64 / 1e9;
        self.sampled_time = Some((task, time));
        time
    }

    /// Only the playback clock advances through the intervening media. Seeks
    /// assign the position directly, even when waiting for a distant segment.
    pub(crate) fn advance_playback(&mut self, time_ns: i64) {
        if self.ready_state >= HAVE_CURRENT_DATA && !self.ended {
            self.played.record(self.current_time_ns, time_ns.min(self.duration_ns.unwrap_or(i64::MAX)));
        }
        self.current_time_ns = time_ns;
    }

    /// End of stream may change which picture a pending seek should choose.
    pub(crate) fn retarget_seek(&mut self) {
        if self.seeking { self.pending_seek_flush = true; }
    }

    /// Only a playing element that just lost future data notifies its
    /// listeners. A seek may still have the current picture available.
    fn wait_for_seek_data(&mut self, available: u8) -> bool {
        let notify = !self.paused && self.ready_state >= HAVE_FUTURE_DATA;
        self.ready_state = self.ready_state.min(available);
        self.fired_playing = false;
        notify
    }

    /// The rate the clock runs at: rates that cannot be played hold the position, and the
    /// rest are limited to what the decoder and mixer support.
    pub(crate) fn clock_rate(&self) -> f64 {
        if self.playback_rate > 0.0 { self.playback_rate.clamp(0.0625, 16.0) } else { 0.0 }
    }

    fn open_session(&mut self, config: &RuntimeConfig) {
        let Some(backend) = &config.media_backend else { return };
        let wake: Arc<dyn Fn() + Send + Sync> = config.wake.clone().unwrap_or_else(|| Arc::new(|| {}));
        let Ok(mut session) = backend.create_session(self.video_handle, wake) else { return };
        if self.audio_tap.is_some() { session.set_audio_tap(self.audio_tap.clone()); }
        // A reused mixer voice carries its own generation. Seek and playback
        // must agree with the decoder even on the first frame of a new source.
        if let Some(clock) = session.audio_clock() {
            self.seek_generation = clock.generation;
        }
        self.video_suspended = false;
        self.surface = None;
        self.surface_requested = false;
        self.session = Some(session);
    }

    fn close_session(&mut self) {
        self.retire_schedule();
        self.surface = None;
        if let Some(mut s) = self.session.take() { s.close(); }
        self.decoded_queue.clear();
        self.current_frame = None;
    }
}

pub(crate) struct MediaPlaybackHost {
    pub codec_support: MediaCodecSupport,
    pub media_sources: HashMap<u64, MediaSourceRecord>, pub source_buffers: HashMap<u64, SourceBufferRecord>,
    /// Wrappers of removed `SourceBuffer`s that script may still hold.
    pub removed_source_buffers: HashSet<u64>,
    /// `(node, source, load generation)` waiting to open on the next turn.
    pub pending_attach: Vec<(NodeId, u64, u64)>,
    pending_select: Vec<PendingSelect>,
    pub sb_lists: HashMap<u64, (u64, bool)>, pub media_source_urls: HashMap<String, u64>,
    pub time_ranges: HashMap<u64, Vec<(f64, f64)>>, pub media_errors: HashMap<u64, (u16, String)>,
    pub playback_qualities: HashMap<u64, (f64, u32, u32, u32)>, pub players: HashMap<NodeId, MediaPlayerState>,
    /// Advances at a microtask checkpoint, without walking all media elements.
    pub position_task: u64,
    pub idl_handlers: HashMap<(u64, &'static str), ObjId>,
    pub pending_host_events: VecDeque<(ObjId, &'static str)>, pub pending_node_events: VecDeque<(NodeId, &'static str)>,
    pub pending_track_ops: VecDeque<TrackOp>,
    pub pending_sb_ops: VecDeque<(u64, u64)>, pub pending_fetches: HashMap<u64, (NodeId, u64, Option<bool>)>,
    pub pending_media_settles: Vec<(Capability, Option<(&'static str, &'static str)>)>,
    /// Frame callbacks that are due, with the timing of the frame each reports.
    pub pending_vfcs: Vec<DueVideoFrameCallback>,
    /// The display beat, for the time a frame handed over now is expected on screen.
    pub display: DisplayBeats,
    pending_video: Vec<PendingVideoFrame>,
    /// The text track module, once a page has needed it.
    text_track_api: Option<ObjId>,
    pub sblist_handler: Option<ObjId>, pub scanned_initial_media: bool, pub tab_muted: bool,
    pub yt: crate::media_youtube_apis::YoutubePlatformState, pub stream_players: StreamPlayerMap,
    /// The `MediaSourceHandle`s of this realm.
    pub handles: Vec<mse_worker::HandleRecord>,
}

impl MediaPlaybackHost {
    pub fn new(config: &RuntimeConfig) -> Self {
        let codec_support = config.media_backend.as_ref().map_or_else(MediaCodecSupport::default, |b| b.capabilities());
        Self {
            codec_support, media_sources: HashMap::new(), source_buffers: HashMap::new(), removed_source_buffers: HashSet::new(), pending_attach: Vec::new(), pending_select: Vec::new(), sb_lists: HashMap::new(),
            media_source_urls: HashMap::new(), time_ranges: HashMap::new(), media_errors: HashMap::new(),
            playback_qualities: HashMap::new(), players: HashMap::new(), position_task: 0, idl_handlers: HashMap::new(),
            pending_host_events: VecDeque::new(), pending_node_events: VecDeque::new(), pending_track_ops: VecDeque::new(), text_track_api: None,
            pending_sb_ops: VecDeque::new(), pending_fetches: HashMap::new(),
            pending_media_settles: Vec::new(), pending_vfcs: Vec::new(), display: DisplayBeats::default(), sblist_handler: None,
            pending_video: Vec::new(),
            scanned_initial_media: false, yt: Default::default(), tab_muted: false, stream_players: Default::default(), handles: Vec::new(),
        }
    }
    pub fn set_tab_muted(&mut self, muted: bool) { self.tab_muted = muted; for p in self.players.values_mut() { p.tab_muted = muted; sync_session_playback_state(p); } }
    pub fn is_sblist_handler(&self, h: ObjId) -> bool { self.sblist_handler == Some(h) }
    /// A hidden document can have a display queue even with no animation or timer.
    pub(crate) fn has_suspended_display(&self) -> bool {
        self.players.values().any(|p| p.video_suspended && p.surface.as_ref().is_some_and(|s|
            matches!(s.presenter, VideoPresenter::Compositor | VideoPresenter::Offered(_))))
    }

    pub fn has_pending_work(&self) -> bool {
        !self.pending_host_events.is_empty() || !self.pending_node_events.is_empty() || !self.pending_track_ops.is_empty()
            || !self.pending_sb_ops.is_empty() || !self.pending_media_settles.is_empty() || !self.pending_vfcs.is_empty()
            || !self.pending_attach.is_empty() || !self.pending_select.is_empty()
            || mse_worker::has_pending_work(self)
            || self.players.iter().any(|(&node, p)| {
                if p.video_suspended || p.pending_seek_flush || p.error.is_some() { return false; }
                let Some(surface) = &p.surface else { return false };
                if let VideoPresenter::Offered(receiver) = &surface.presenter {
                    if !receiver.is_empty() { return true; }
                }
                if !p.has_ever_presented || p.seeking || self.yt.pip_active(node) {
                    return surface.control.counts().presented > surface.received;
                }
                p.vfc_callbacks.0.first().is_some_and(|(after, _)| surface.control.counts().presented > surface.received.max(*after))
            })
    }
    fn ticking_players(&self) -> impl Iterator<Item = &MediaPlayerState> {
        self.players.values().filter(|p| {
            if p.error.is_some() { return false; }
            if !p.pending_seek_flush && !p.video_suspended && p.surface.as_ref().is_some_and(|s| {
                !matches!(s.presenter, VideoPresenter::Page(_)) &&
                    (p.seeking || p.stalled || !p.has_ever_presented)
            }) {
                // Only a decoder wake, presentation record or source update can resolve
                // an outstanding sink preview. Animation ticks would just poll it.
                return false;
            }
            if !p.seeking {
                if p.paused || p.ended { return false; }
                // Before the first coded sample, play() waits for a source, an
                // append or a fetch completion. Live streams poll their tracks.
                if p.ready_state <= HAVE_METADATA && p.decoded_queue.is_empty()
                    && !matches!(p.src_object, Some(SrcObjectKind::MediaStream(_)))
                {
                    let source = p.attached_ms.and_then(|id| self.media_sources.get(&id).map(|m| &m.state))
                        .or(p.progressive_ms.as_ref());
                    if source.and_then(MediaSourceState::highest_buffered_end_ns).is_none() {
                        return p.range_load.as_ref().is_some_and(|load| load.requested.is_none()
                            && load.reader.request(source, p.current_time_ns, p.paused).is_some());
                    }
                }
                if !p.stalled { return true; }
            }
            if p.pending_seek_flush { return true; }
            let Some(ms) = p.attached_ms.and_then(|id| self.media_sources.get(&id)) else { return true };
            // Until the target range and its keyframe arrive, only a new
            // seek or a source update can make progress. Both queue work.
            !p.needs_seek_preroll && !ms.state.awaiting_seek_keyframe()
        })
    }
    pub fn needs_display_turn(&self) -> bool {
        self.has_pending_work() || self.ticking_players().any(|p| p.local_display_delay().is_none())
    }
    pub fn next_wakeup(&self, now_ns: u64) -> Option<Duration> {
        if self.has_pending_work() { return Some(Duration::ZERO); }
        self.ticking_players().map(|p| {
            let Some(delay) = p.local_display_delay() else { return MEDIA_POLL };
            let update = p.last_timeupdate_wall_ns.saturating_add(TIMEUPDATE_INTERVAL_NS).saturating_sub(now_ns);
            delay.min(Duration::from_nanos(update)).max(MEDIA_POLL)
        }).min()
    }
    /// Snapshot the picture on display and retain its lease without reading GPU pixels.
    pub(crate) fn video_frame(&self, node: NodeId) -> Option<Arc<VideoFrameSurface>> {
        let player = self.players.get(&node)?;
        player.surface.as_ref().and_then(|s| s.control.displayed_picture())
            .or_else(|| player.displayed_picture().cloned().map(Arc::new))
    }
    /// The current frame of `<video>` `node` as it is shown: its size and straight RGBA pixels.
    pub fn video_frame_rgba(&self, node: NodeId) -> Option<(u32, u32, Vec<u8>)> {
        makepad_web_paint::software::video_frame_to_display_rgba8(self.video_frame(node)?.as_ref())
    }
    pub fn trace(&self, tr: &mut GcTracer<'_>) {
        if let Some(h) = self.sblist_handler { tr.mark_obj(h); }
        if let Some(api) = self.text_track_api { tr.mark_obj(api); }
        for ms in self.media_sources.values() {
            // Script may hold a closed, detached source, which answers its two
            // lists for as long as the record lasts.
            tr.mark_obj(ms.source_buffers_obj); tr.mark_obj(ms.active_source_buffers_obj);
            if ms.state.attached_media.is_some() || ms.state.ready_state != MediaSourceReadyState::Closed || ms.worker.is_some()
                || self.media_source_urls.values().any(|&id| id == ms.state.id)
            {
                tr.mark_obj(ms.obj);
            }
        }
        for sb in self.source_buffers.values() {
            if self.media_sources.contains_key(&sb.ms_id) { tr.mark_obj(sb.obj); }
            if let Some(obj) = sb.buffered { tr.mark_obj(obj); }
            if let Some(cap) = sb.append_promise { cap.trace(tr); }
        }
        for &o in self.idl_handlers.values() { tr.mark_obj(o); }
        for r in &self.handles { tr.mark_obj(r.obj); }
        for (_, id, _) in &self.pending_attach {
            if let Some(ms) = self.media_sources.get(id) {
                tr.mark_obj(ms.obj); tr.mark_obj(ms.source_buffers_obj); tr.mark_obj(ms.active_source_buffers_obj);
            }
        }
        for &(o, _) in &self.pending_host_events { tr.mark_obj(o); }
        for op in &self.pending_track_ops {
            match *op {
                TrackOp::Add { buffer, .. } | TrackOp::Remove(buffer) => tr.mark_obj(buffer),
                TrackOp::Resource { .. } => {}
            }
        }
        for p in self.players.values() {
            for cap in &p.play_promises { cap.trace(tr); }
            for &(_, (_, cb)) in &p.vfc_callbacks.0 { tr.mark_obj(cb); }
        }
        for (cap, _) in &self.pending_media_settles { cap.trace(tr); }
        for due in &self.pending_vfcs { tr.mark_obj(due.callback.1); }
        self.yt.trace(tr); self.stream_players.trace(tr);
    }
    pub fn pin_nodes(&self, pin: &mut impl FnMut(NodeId)) {
        for &(n, _) in &self.pending_node_events { pin(n); }
        for &(n, ..) in self.pending_fetches.values() { pin(n); }
        for (&n, p) in &self.players {
            if !p.paused || p.seeking || p.attached_ms.is_some() || p.src_object.is_some() { pin(n); }
        }
    }
    pub fn prune(&mut self, freed: &FastSet<NodeId>, events_out: &mut Events, videos: &mut Videos) {
        self.yt.prune(freed);
        self.pending_node_events.retain(|(n, _)| !freed.contains(n));
        self.pending_vfcs.retain(|due| !freed.contains(&due.node));
        self.pending_fetches.retain(|_, (n, ..)| !freed.contains(n));
        self.pending_select.retain(|s| !freed.contains(&s.node));
        for node in freed {
            let key_hi = u64::from(node.0.get()) | (1u64 << 63);
            self.idl_handlers.retain(|&(k, _), _| k != key_hi);
            self.stream_players.detach(*node, events_out, videos);
            if let Some(mut p) = self.players.remove(node) {
                if let Some(ms_id) = p.attached_ms.take() { self.detach_media_source(ms_id); }
                mse_worker::detach(&mut p);
                p.close_session();
                videos.remove(node);
                events_out.push(RuntimeEvent::Resource(ResourceOp::RemoveVideo { handle: p.video_handle }));
            }
        }
    }
    /// Chunk appends report completion by promise. The byte stream methods and
    /// range removal report the same outcome through update events.
    pub(crate) fn finish_sb_update(&mut self, sb: u64, event: &'static str) {
        let Some(record) = self.source_buffers.get_mut(&sb) else { return };
        if let Some(cap) = record.append_promise.take() {
            let error = match event {
                "update" => None,
                "abort" => Some(("AbortError", "The append was aborted")),
                _ => Some(("EncodingError", "Cannot append encoded chunks")),
            };
            self.pending_media_settles.push((cap, error));
        } else {
            self.pending_host_events.extend([(record.obj, event), (record.obj, "updateend")]);
        }
    }

    /// MSE detach: the source closes and loses its duration and buffers.
    pub fn detach_media_source(&mut self, ms_id: u64) {
        let Some(ms) = self.media_sources.get_mut(&ms_id) else { return };
        ms.state.attached_media = None;
        if ms.state.ready_state == MediaSourceReadyState::Closed { return; }
        ms.state.ready_state = MediaSourceReadyState::Closed;
        ms.state.script_duration = None;
        (ms.state.duration_ns, ms.state.live_seekable_range) = (None, None);
        let (obj, list, active) = (ms.obj, ms.source_buffers_obj, ms.active_source_buffers_obj);
        let removed = std::mem::take(&mut ms.state.source_buffers);
        self.pending_sb_ops.retain(|&(source, _)| source != ms_id);
        for sb in &removed {
            if sb.updating { self.finish_sb_update(sb.id, "abort"); }
            let Some(record) = self.source_buffers.remove(&sb.id) else { continue };
            self.removed_source_buffers.insert(sb.id);
            self.pending_track_ops.push_back(TrackOp::Remove(record.obj));
        }
        if removed.iter().any(|sb| sb.is_active()) { self.pending_host_events.push_back((active, "removesourcebuffer")); }
        if !removed.is_empty() { self.pending_host_events.push_back((list, "removesourcebuffer")); }
        self.pending_host_events.push_back((obj, "sourceclose"));
    }
    pub fn finalize_target(&mut self, id: u64) {
        self.idl_handlers.retain(|&(k, _), _| k != id);
        if self.media_sources.get(&id).is_some_and(|ms| {
            ms.state.attached_media.is_none() && ms.worker.is_none() && !self.media_source_urls.values().any(|&v| v == id)
        }) { self.media_sources.remove(&id); }
        self.sb_lists.remove(&id);
        self.removed_source_buffers.remove(&id);
    }
    pub fn close_all(&mut self, events_out: &mut Events, videos: &mut Videos) {
        self.stream_players.close_all(events_out, videos);
        for (node, mut p) in self.players.drain() {
            mse_worker::detach(&mut p);
            p.close_session();
            videos.remove(&node);
            events_out.push(RuntimeEvent::Resource(ResourceOp::RemoveVideo { handle: p.video_handle }));
        }
        self.pending_attach.clear(); self.pending_select.clear(); self.text_track_api = None;
        self.handles.clear();
        self.media_sources.clear(); self.source_buffers.clear(); self.removed_source_buffers.clear(); self.sb_lists.clear(); self.media_source_urls.clear();
        self.pending_host_events.clear(); self.pending_node_events.clear(); self.pending_track_ops.clear(); self.pending_sb_ops.clear();
        self.pending_fetches.clear(); self.pending_media_settles.clear(); self.pending_vfcs.clear();
        self.pending_video.clear();
    }
}

// ----- Prototype Installation -----

pub(crate) fn install(vm: &mut Vm, h: &WebHost) {
    let media = h.proto(vm, "HTMLMediaElement");
    let ctor = own(vm, media, "constructor").as_obj().unwrap();
    for (name, val) in [
        ("NETWORK_EMPTY", 0), ("NETWORK_IDLE", 1), ("NETWORK_LOADING", 2), ("NETWORK_NO_SOURCE", 3),
        ("HAVE_NOTHING", 0), ("HAVE_METADATA", 1), ("HAVE_CURRENT_DATA", 2), ("HAVE_FUTURE_DATA", 3), ("HAVE_ENOUGH_DATA", 4),
    ] {
        let key = vm.atoms.intern(name);
        for obj in [media, ctor] { vm.define_value(obj, key, JsValue::from_i32(val), PropFlags(PropFlags::ENUMERABLE)); }
    }
    method(vm, media, "canPlayType", 1, |cx, t, a| {
        with_host(cx, |vm, h| media_node(vm, h, t))?;
        if a.is_empty() { return Err(cx.vm.type_error("canPlayType requires a type")); }
        let mime = cx.to_string(arg(a, 0))?.to_string();
        with_host(cx, |vm, h| Ok(vm.new_string(can_play_type(&mime, &h.media_playback.codec_support))))
    });
    method(vm, media, "load", 0, |cx, t, _| {
        with_host(cx, |vm, h| { let n = media_node(vm, h, t)?; load_media(h, n); Ok(()) })?;
        await_stable_state(cx)?;
        Ok(JsValue::UNDEFINED)
    });
    method(vm, media, "play", 0, media_play);
    method(vm, media, "pause", 0, |cx, t, _| {
        with_host(cx, |vm, h| { let n = media_node(vm, h, t)?; media_pause(h, n); Ok(()) })?;
        await_stable_state(cx)?;
        Ok(JsValue::UNDEFINED)
    });
    method(vm, media, "fastSeek", 1, |cx, t, a| {
        let n = with_host(cx, |vm, h| media_node(vm, h, t))?;
        let secs = cx.to_number(arg(a, 0))?;
        if !secs.is_finite() { return Err(cx.vm.type_error("fastSeek requires a finite time")); }
        with_host(cx, |_, h| { seek_media(h, n, secs); Ok(JsValue::UNDEFINED) })
    });
    macro_rules! ro_media { ($proto:expr, $($k:literal),+) => { $(accessor(vm, $proto, $k, Some(|cx, t, _| media_ro(cx, t, $k)), None);)+ }; }
    ro_media!(media, "currentSrc", "readyState", "networkState", "paused", "ended", "seeking", "duration", "buffered", "seekable", "played", "error");

    accessor(vm, media, "src", Some(|cx, t, _| url_attr_get(cx, t, "src")), Some(|cx, t, a| {
        let s = cx.to_string(arg(a, 0))?.to_string();
        with_host(cx, |vm, h| { let n = media_node(vm, h, t)?; ce_attr(h, n, "src", Some(&s)); attr_changed(h, n, "src"); Ok(()) })?;
        await_stable_state(cx)?;
        Ok(JsValue::UNDEFINED)
    }));
    accessor(vm, media, "srcObject", Some(media_stream_player::src_object_get), Some(media_stream_player::src_object_set));
    accessor(vm, media, "currentTime", Some(|cx, t, _| media_ro(cx, t, "currentTime")), Some(|cx, t, a| {
        let n = with_host(cx, |vm, h| media_node(vm, h, t))?;
        let secs = cx.to_number(arg(a, 0))?;
        if !secs.is_finite() { return Err(cx.vm.type_error("currentTime must be finite")); }
        with_host(cx, |_, h| {
            let p = ensure_player(h, n);
            if !matches!(p.src_object, Some(SrcObjectKind::MediaStream(_))) {
                p.script_time = Some(secs);
                if p.ready_state != HAVE_NOTHING { seek_media(h, n, secs); }
            }
            Ok(JsValue::UNDEFINED)
        })
    }));
    accessor(vm, media, "playbackRate", Some(|cx, t, _| media_ro(cx, t, "playbackRate")), Some(|cx, t, a| {
        let rate = cx.to_number(arg(a, 0))?;
        with_host(cx, |vm, h| {
            let (n, now_ns) = (media_node(vm, h, t)?, clock_now_ns(h));
            if !rate.is_finite() { return Err(vm.type_error("playbackRate must be finite")); }
            let p = ensure_player(h, n);
            if p.playback_rate == rate { return Ok(JsValue::UNDEFINED); }
            p.retire_schedule();
            (p.playback_rate, p.anchor_pts_ns, p.anchor_wall_ns) = (rate, p.current_time_ns, now_ns);
            p.last_audio_pts_ns = None;
            sync_session_playback_state(p);
            h.media_playback.pending_node_events.push_back((n, "ratechange"));
            Ok(JsValue::UNDEFINED)
        })
    }));
    accessor(vm, media, "defaultPlaybackRate", Some(|cx, t, _| media_ro(cx, t, "defaultPlaybackRate")), Some(|cx, t, a| {
        let rate = cx.to_number(arg(a, 0))?;
        with_host(cx, |vm, h| {
            let n = media_node(vm, h, t)?;
            if !rate.is_finite() { return Err(vm.type_error("defaultPlaybackRate must be finite")); }
            if std::mem::replace(&mut ensure_player(h, n).default_playback_rate, rate) != rate {
                h.media_playback.pending_node_events.push_back((n, "ratechange"));
            }
            Ok(JsValue::UNDEFINED)
        })
    }));
    accessor(vm, media, "volume", Some(|cx, t, _| media_ro(cx, t, "volume")), Some(|cx, t, a| {
        let v = cx.to_number(arg(a, 0))?;
        with_host(cx, |vm, h| {
            let n = media_node(vm, h, t)?;
            if !v.is_finite() { return Err(vm.type_error("volume must be finite")); }
            if !(0.0..=1.0).contains(&v) { return Err(h.dom_exception(vm, "IndexSizeError", "volume must be in [0, 1]")); }
            let p = ensure_player(h, n);
            if p.volume != v as f32 {
                p.volume = v as f32;
                sync_session_playback_state(p);
                h.media_playback.pending_node_events.push_back((n, "volumechange"));
            }
            Ok(JsValue::UNDEFINED)
        })
    }));
    accessor(vm, media, "muted", Some(|cx, t, _| media_ro(cx, t, "muted")), Some(|cx, t, a| {
        let on = cx.vm.truthy(arg(a, 0));
        with_host(cx, |vm, h| {
            let n = media_node(vm, h, t)?;
            let p = ensure_player(h, n);
            if p.muted != on { p.muted = on; sync_session_playback_state(p); h.media_playback.pending_node_events.push_back((n, "volumechange")); }
            Ok(JsValue::UNDEFINED)
        })
    }));
    macro_rules! bool_attrs { ($($prop:literal => $attr:literal),+) => {
        $(accessor(vm, media, $prop, Some(|cx, t, _| bool_attr_get(cx, t, $attr)), Some(|cx, t, a| bool_attr_set(cx, t, $attr, arg(a, 0))));)+
    }; }
    bool_attrs!("defaultMuted" => "muted", "loop" => "loop", "autoplay" => "autoplay", "controls" => "controls");
    accessor(vm, media, "preload",
        Some(|cx, t, _| with_host(cx, |vm, h| {
            let n = media_node(vm, h, t)?;
            let raw = h.page.dom.get_attr(n, "preload").unwrap_or("metadata");
            let state = ["none", "metadata", "auto"].into_iter().find(|k| raw.eq_ignore_ascii_case(k));
            Ok(vm.new_string(state.unwrap_or(if raw.is_empty() { "auto" } else { "metadata" })))
        })),
        Some(|cx, t, a| { let s = cx.to_string(arg(a, 0))?.to_string(); with_host(cx, |vm, h| { let n = media_node(vm, h, t)?; ce_attr(h, n, "preload", Some(&s)); Ok(JsValue::UNDEFINED) }) }));
    install_text_tracks(vm, h);

    let video = h.proto(vm, "HTMLVideoElement");
    ro_media!(video, "videoWidth", "videoHeight", "webkitDecodedFrameCount", "webkitDroppedFrameCount");
    accessor(vm, video, "poster", Some(|cx, t, _| url_attr_get(cx, t, "poster")), Some(|cx, t, a| {
        let s = cx.to_string(arg(a, 0))?.to_string();
        with_host(cx, |vm, h| { let n = media_node(vm, h, t)?; ce_attr(h, n, "poster", Some(&s)); attr_changed(h, n, "poster"); Ok(JsValue::UNDEFINED) })
    }));
    method(vm, video, "getVideoPlaybackQuality", 0, |cx, t, _| with_host(cx, |vm, h| {
        let (n, now) = (video_node(vm, h, t)?, h.clock.coarsened_now());
        let (tot, drop, corr) = h.media_playback.players.get(&n).map_or((0, 0, 0), |p| {
            let (total, dropped) = p.video_frame_counts();
            (total, dropped, p.corrupted_video_frames)
        });
        Ok(alloc_playback_quality(vm, h, now, tot, drop, corr))
    }));
    method(vm, video, "requestVideoFrameCallback", 1, |cx, t, a| {
        let cb = arg(a, 0);
        if !cx.vm.is_callable(cb) { return Err(cx.vm.type_error("requestVideoFrameCallback requires a function")); }
        with_host(cx, |vm, h| {
            let p = ensure_player(h, video_node(vm, h, t)?);
            p.next_vfc_id = p.next_vfc_id.wrapping_add(1).max(1);
            let id = p.next_vfc_id;
            p.retire_schedule();
            let after = p.surface.as_mut().map_or(0, |s| {
                let after = s.control.counts().presented;
                let _ = s.control.presented_after(after);
                after
            });
            p.vfc_callbacks.0.push((after, (id, cb.as_obj().unwrap())));
            Ok(JsValue::number(f64::from(id)))
        })
    });
    method(vm, video, "cancelVideoFrameCallback", 1, |cx, t, a| {
        if a.is_empty() { return Err(cx.vm.type_error("cancelVideoFrameCallback requires a handle")); }
        let id = cx.to_uint32(arg(a, 0))?;
        with_host(cx, |vm, h| {
            let n = video_node(vm, h, t)?;
            if let Some(p) = h.media_playback.players.get_mut(&n) { p.vfc_callbacks.0.retain(|&(_, (k, _))| k != id); }
            h.media_playback.pending_vfcs.retain(|due| due.node != n || due.callback.0 != id);
            Ok(JsValue::UNDEFINED)
        })
    });
    let audio_ctor = vm.new_native_fn("Audio", 0, new_audio_element, true);
    field(vm, vm.global, "Audio", JsValue::from_obj(audio_ctor));
}

fn media_ro(cx: &mut JsContext, t: JsValue, key: &str) -> JsResult<JsValue> {
    if matches!(key, "networkState" | "readyState" | "currentSrc") { load_parsed(cx, t)?; }
    with_host(cx, |vm, h| {
        let n = media_node(vm, h, t)?;
        if key == "currentTime" {
            let task = h.media_playback.position_task;
            let time = h.media_playback.players.get_mut(&n).map_or(0.0, |p| p.time_for_script(task));
            return Ok(JsValue::number(time));
        }
        let p = h.media_playback.players.get(&n);
        Ok(match key {
            "currentSrc" => vm.new_string(p.map_or("", |p| p.current_src.as_str())),
            "readyState" => JsValue::number(f64::from(p.map_or(HAVE_NOTHING, |p| p.ready_state))),
            "networkState" => JsValue::number(f64::from(p.map_or(NETWORK_EMPTY, |p| p.network_state))),
            "paused" => JsValue::from_bool(p.map_or(true, |p| p.paused)),
            "ended" => JsValue::from_bool(p.is_some_and(|p| p.ended)),
            "seeking" => JsValue::from_bool(p.is_some_and(|p| p.seeking)),
            "playbackRate" => JsValue::number(p.map_or(1.0, |p| p.playback_rate)),
            "defaultPlaybackRate" => JsValue::number(p.map_or(1.0, |p| p.default_playback_rate)),
            "volume" => JsValue::number(f64::from(p.map_or(1.0, |p| p.volume))),
            "muted" => JsValue::from_bool(p.map_or_else(|| h.page.dom.has_attr(n, "muted"), |p| p.muted)),
            "videoWidth" => JsValue::number(f64::from(p.map_or(0, |p| p.video_width))),
            "videoHeight" => JsValue::number(f64::from(p.map_or(0, |p| p.video_height))),
            "webkitDecodedFrameCount" => JsValue::number(f64::from(p.map_or(0, |p| p.video_frame_counts().0))),
            "webkitDroppedFrameCount" => JsValue::number(f64::from(p.map_or(0, |p| p.video_frame_counts().1))),
            "duration" => JsValue::number(player_duration_secs(h, n)),
            "buffered" => alloc_time_ranges(vm, h, player_buffered_ranges(h, n).into_iter().map(|(s, e)| (s as f64 / 1e9, e as f64 / 1e9)).collect()),
            "seekable" => alloc_time_ranges(vm, h, player_seekable_range(h, n).into_iter().collect()),
            "played" => {
                let ranges = p.map_or_else(Vec::new, |p| p.played.spans.iter()
                    .map(|&(s, e)| (s as f64 / 1e9, e as f64 / 1e9)).collect());
                alloc_time_ranges(vm, h, ranges)
            }
            "error" => match p.and_then(|p| p.error.clone()) { Some((c, m)) => alloc_media_error(vm, h, c, m), None => JsValue::NULL },
            _ => JsValue::UNDEFINED,
        })
    })
}

fn url_attr_get(cx: &mut JsContext, t: JsValue, attr: &str) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let n = media_node(vm, h, t)?;
        Ok(vm.new_string(&crate::elem_bindings::reflected_url(h, n, attr)))
    })
}

/// The base URL of the document that owns a media element.
fn media_base(h: &WebHost, node: NodeId) -> Url {
    let doc = h.owner_document(node);
    if doc == h.page.doc { h.page.base.clone() } else { h.document_base(doc) }
}

fn new_audio_element(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    if cx.vm.native_new_target.is_undefined() { return Err(cx.vm.type_error("Audio requires new")); }
    let src = if arg(a, 0).is_undefined() { None } else { Some(cx.to_string(a[0])?.to_string()) };
    with_host(cx, |vm, h| {
        reserve(vm, h, 1)?;
        let n = h.page.dom.create_element(Namespace::Html, "audio");
        h.detached_roots.insert(n); h.page.dom.set_attr(n, "preload", "auto");
        if let Some(s) = src { h.page.dom.set_attr(n, "src", &s); attr_changed(h, n, "src"); }
        Ok(h.wrap_node(vm, n))
    })
}

pub(crate) fn video_node(vm: &mut Vm, h: &WebHost, t: JsValue) -> JsResult<NodeId> {
    let node = h.node(vm, t, HostClass::Node)?;
    if h.page.dom.element_data(node).is_some_and(|e| e.is_html("video")) { Ok(node) }
    else { Err(vm.type_error("Illegal invocation")) }
}

pub(crate) fn media_node(vm: &mut Vm, h: &WebHost, t: JsValue) -> JsResult<NodeId> {
    let n = h.node(vm, t, HostClass::Node)?;
    if h.page.dom.element_data(n).is_some_and(|e| e.is_html("video") || e.is_html("audio")) { Ok(n) }
    else { Err(vm.type_error("Illegal invocation")) }
}

fn bool_attr_get(cx: &mut JsContext, t: JsValue, attr: &str) -> JsResult<JsValue> { with_host(cx, |vm, h| Ok(JsValue::from_bool(h.page.dom.has_attr(media_node(vm, h, t)?, attr)))) }
fn bool_attr_set(cx: &mut JsContext, t: JsValue, attr: &str, v: JsValue) -> JsResult<JsValue> { let on = cx.vm.truthy(v); with_host(cx, |vm, h| { let n = media_node(vm, h, t)?; ce_attr(h, n, attr, on.then_some("")); attr_changed(h, n, attr); Ok(JsValue::UNDEFINED) }) }

/// Round the page clock back to nanoseconds so adjacent played ranges meet.
pub(crate) fn media_clock_ns(ms: f64) -> u64 { (ms * 1_000_000.0).round() as u64 }
fn clock_now_ns(h: &WebHost) -> u64 { media_clock_ns(h.clock.now()) }

pub(crate) fn ensure_player(h: &mut WebHost, node: NodeId) -> &mut MediaPlayerState {
    if !h.media_playback.players.contains_key(&node) {
        let (handle, muted) = (VideoHandle(h.fresh_id()), h.page.dom.has_attr(node, "muted"));
        let mut p = MediaPlayerState::new(handle, muted); p.tab_muted = h.media_playback.tab_muted;
        h.media_playback.players.insert(node, p);
    }
    h.media_playback.players.get_mut(&node).unwrap()
}

pub(crate) fn update_video_picture(h: &mut WebHost, node: NodeId, frame: Option<VideoHandle>, (w, ht): (u32, u32)) {
    if w == 0 || ht == 0 || !h.page.dom.is_element(node, Namespace::Html, "video") { return; }
    let size = Size::new(w as f32, ht as f32);
    let previous = h.page.pictures.videos.insert(node, (frame, size));
    if previous != Some((frame, size)) { crate::media_js::relayout_picture_box(h, node); }
    if previous.map(|(_, size)| size) != Some(size) {
        h.media_playback.pending_node_events.push_back((node, "resize"));
    }
}

fn media_metadata(h: &mut WebHost, node: NodeId, dims: Option<(u32, u32)>) {
    let Some(p) = h.media_playback.players.get_mut(&node) else { return };
    let first = p.ready_state < HAVE_METADATA;
    if first {
        // A source can be open indefinitely without a track. Reserve a worker
        // and mixer voice only once its metadata is known, before any seek.
        p.open_session(&h.config);
        p.ready_state = HAVE_METADATA;
    }
    // Once a size is known, a new one takes effect with the first picture that has
    // it, not when its initialization segment arrives.
    if let Some(size) = dims.filter(|_| first || p.video_width == 0) {
        (p.video_width, p.video_height) = size;
        let frame = p.has_ever_presented.then_some(p.video_handle);
        update_video_picture(h, node, frame, size);
    }
    if first {
        h.media_playback.pending_node_events.push_back((node, "loadedmetadata"));
        // A position set before there was metadata is where playback starts.
        if let Some(start) = ensure_player(h, node).script_time.take().filter(|&t| t > 0.0) {
            seek_media(h, node, start);
        }
    }
}

pub(crate) fn attr_changed(h: &mut WebHost, n: NodeId, key: &str) {
    let Some((is_video, is_audio)) = h.page.dom.element_data(n).map(|e| (e.is_html("video"), e.is_html("audio"))) else { return };
    if !is_video && !is_audio { return; }
    match key {
        // Removing `src` leaves the loaded resource alone until `load()`.
        "src" if h.page.dom.has_attr(n, "src") => load_media(h, n),
        "muted" => {
            let muted = h.page.dom.has_attr(n, "muted");
            if let Some(p) = h.media_playback.players.get_mut(&n) { p.default_muted = muted; }
        }
        _ => {}
    }
}

pub(crate) fn set_media_error(h: &mut WebHost, node: NodeId, code: u16, msg: &str) {
    let p = ensure_player(h, node);
    (p.error, p.paused, p.fired_playing) = (Some((code, msg.to_string())), true, false);
    p.network_state = match code {
        4 => NETWORK_NO_SOURCE,
        _ if p.ready_state == HAVE_NOTHING => NETWORK_EMPTY,
        _ => NETWORK_IDLE,
    };
    sync_session_playback_state(p);
    // A failed resource cannot deliver the seek preview or run another decoder step.
    (p.seeking, p.pending_seek_flush, p.needs_seek_preroll) = (false, false, false);
    let pending: Vec<_> = p.play_promises.drain(..).collect();
    for cap in pending { h.media_playback.pending_media_settles.push((cap, Some(("NotSupportedError", "Media playback failed")))); }
    h.media_playback.pending_node_events.push_back((node, "error"));
}

fn sync_session_playback_state(p: &mut MediaPlayerState) {
    let rate = p.clock_rate();
    let playing = !p.paused && !p.stalled && !p.ended && !p.seeking && rate > 0.0;
    if !playing { p.last_audio_pts_ns = None; p.retire_schedule(); }
    // Both clocks must stay held during preroll. A volume, mute or rate
    // change can even arrive before the first tracks select a presenter.
    let running = playing && p.ready_state >= HAVE_FUTURE_DATA;
    if let Some(surface) = p.surface.as_mut().filter(|_| !p.video_suspended) {
        // A seek's new target belongs to the next queue, even when script delays the flush.
        let position = if p.pending_seek_flush {
            surface.control.displayed_picture().map_or(i64::MIN, |f| f.pts_ns)
        } else { p.current_time_ns };
        surface.sync_clock(running, rate, position);
    }
    if let Some(s) = &mut p.session {
        s.set_playback_state(running, p.volume, p.muted || p.tab_muted, rate);
    }
}

/// HTML's media element load algorithm up to its stable state; [`select_resource`] then
/// chooses what to load.
pub(crate) fn load_media(h: &mut WebHost, node: NodeId) {
    // Events the previous load still had queued are dropped with it.
    h.media_playback.pending_node_events.retain(|&(n, _)| n != node);
    let network = h.media_playback.players.get(&node).map_or(NETWORK_EMPTY, |p| p.network_state);
    if network == NETWORK_LOADING || network == NETWORK_IDLE { h.media_playback.pending_node_events.push_back((node, "abort")); }
    if network != NETWORK_EMPTY { h.media_playback.pending_node_events.push_back((node, "emptied")); }
    media_stream_player::detach_media_stream(h, node);
    let now_ns = clock_now_ns(h);
    if let Some(ms_id) = h.media_playback.players.get_mut(&node).and_then(|p| p.attached_ms.take()) {
        h.media_playback.detach_media_source(ms_id);
    }
    if h.media_playback.players.get(&node).is_some_and(|p| p.progressive_ms.is_some() && p.worker_source.is_none()) {
        h.media_playback.pending_track_ops.push_back(TrackOp::Resource { node, tracks: None });
    }
    if let Some(p) = h.media_playback.players.get_mut(&node) { mse_worker::detach(p); }
    let (handle, load_gen) = {
        let p = ensure_player(h, node);
        let (handle, src_obj, lg, sg) = (p.video_handle, p.src_object, p.load_gen + 1, p.seek_generation + 1);
        let (volume, muted, default_muted, default_rate) = (p.volume, p.muted, p.default_muted, p.default_playback_rate);
        let (rate_changed, moved, had_duration) = (p.playback_rate != default_rate, p.current_time_ns != 0, p.duration_ns.is_some());
        let default_start = p.script_time.filter(|_| p.ready_state == HAVE_NOTHING && !matches!(src_obj, Some(SrcObjectKind::MediaStream(_))));
        let (vfc_cbs, next_vfc, keep) = (std::mem::take(&mut p.vfc_callbacks), p.next_vfc_id, (p.tab_muted, p.taint_flag.clone(), p.audio_tap.take()));
        let current_src = std::mem::take(&mut p.current_src);
        p.close_session();
        let aborted: Vec<_> = p.play_promises.drain(..).collect();
        *p = MediaPlayerState::new(handle, muted);
        p.script_time = default_start;
        (p.src_object, p.load_gen, p.seek_generation, p.anchor_wall_ns, p.vfc_callbacks, p.next_vfc_id) = (src_obj, lg, sg, now_ns, vfc_cbs, next_vfc);
        for (after, _) in &mut p.vfc_callbacks.0 { *after = 0; }
        (p.volume, p.default_muted, p.default_playback_rate, p.playback_rate) = (volume, default_muted, default_rate, default_rate);
        (p.tab_muted, p.taint_flag, p.audio_tap) = keep; // a tapped element stays tapped; its taint is set below
        // `currentSrc` keeps naming the last resource until another is chosen.
        p.current_src = current_src;
        for cap in aborted { h.media_playback.pending_media_settles.push((cap, Some(("AbortError", "play() interrupted by load()")))); }
        let events = [(moved, "timeupdate"), (had_duration, "durationchange"), (rate_changed, "ratechange")];
        h.media_playback.pending_node_events.extend(events.iter().filter(|e| e.0).map(|e| (node, e.1)));
        (handle, lg)
    };
    if let Some((frame, _)) = h.page.pictures.videos.remove(&node) {
        if frame.is_some() { h.events_out.push(RuntimeEvent::Resource(ResourceOp::RemoveVideo { handle })); }
        crate::media_js::relayout_picture_box(h, node);
    }
    if media_stream_player::load_stream(h, node) { return; }
    ensure_player(h, node).network_state = NETWORK_NO_SOURCE;
    let named = h.page.dom.get_attr(node, "src")
        .and_then(|src| h.media_playback.media_source_urls.get(src.split('#').next().unwrap_or(src)).copied());
    h.media_playback.pending_select.push(PendingSelect { node, load_gen, named, queued: false });
}

/// A load whose resource selection waits for a stable state.
struct PendingSelect {
    node: NodeId,
    load_gen: u64,
    /// The source that the `src` object URL named when the load began: revoking the URL
    /// afterwards does not take it back.
    named: Option<u64>,
    /// A microtask that runs it is queued.
    queued: bool,
}

impl PendingSelect {
    /// A later load of the element takes the place of this one.
    fn run(self, h: &mut WebHost) {
        if h.media_playback.players.get(&self.node).is_some_and(|p| p.load_gen == self.load_gen) { select_resource(h, self.node, self.named); }
    }
}

/// The resource selection algorithm's synchronous section: the `src` attribute (or
/// `srcObject`), else the `<source>` children in order.
fn select_resource(h: &mut WebHost, node: NodeId, named: Option<u64>) {
    let src_obj_ms = h.media_playback.players.get(&node).and_then(|p| match p.src_object { Some(SrcObjectKind::MediaSource(id)) => Some(id), _ => None });
    let src_handle = h.media_playback.players.get(&node).and_then(|p| match p.src_object { Some(SrcObjectKind::Handle(i)) => Some(i), _ => None });
    let src = h.page.dom.get_attr(node, "src").map(str::to_owned);
    let has_source = || h.page.dom.children(node).any(|c| h.page.dom.is_element(c, Namespace::Html, "source"));
    if src_obj_ms.is_none() && src_handle.is_none() && src.is_none() && !has_source() {
        ensure_player(h, node).network_state = NETWORK_EMPTY;
        return;
    }
    ensure_player(h, node).network_state = NETWORK_LOADING;
    h.media_playback.pending_node_events.push_back((node, "loadstart"));
    if let Some(index) = src_handle {
        if !mse_worker::attach(h, node, index) { set_media_error(h, node, 4, "The MediaSourceHandle cannot be attached"); }
        return;
    }
    if src_obj_ms.is_none() && src.is_none() {
        try_source(h, node, None);
        return;
    }
    let src = src.unwrap_or_default();
    if src_obj_ms.is_none() && src.is_empty() {
        set_media_error(h, node, 4, "The src attribute is empty");
        return;
    }
    if !fetch_resource(h, node, &src, src_obj_ms.or(named)) {
        set_media_error(h, node, 4, "Invalid media URL");
    }
}

/// Attaches the `MediaSource` `src` names, or fetches it. `false` when it is no URL.
fn fetch_resource(h: &mut WebHost, node: NodeId, src: &str, src_obj_ms: Option<u64>) -> bool {
    let ms_id = src_obj_ms.or_else(|| h.media_playback.media_source_urls.get(src.split('#').next().unwrap_or(src)).copied());
    if let Some(ms_id) = ms_id {
        let p = ensure_player(h, node);
        let load_gen = p.load_gen;
        p.current_src = src.to_string(); p.taint_flag.store(false, Ordering::Release);
        h.media_playback.pending_attach.push((node, ms_id, load_gen));
        return true;
    }
    let Ok(url) = Url::parse_with_base(src, &media_base(h, node)) else { return false };
    let cors = h.page.dom.get_attr(node, "crossorigin").map(|v| v.eq_ignore_ascii_case("use-credentials"));
    let p = ensure_player(h, node);
    p.current_src = url.to_string(); p.taint_flag.store(url.scheme() != "data", Ordering::Release);
    if matches!(url.scheme(), "http" | "https") {
        p.range_load = Some(MediaRangeLoad { url, cors, requested: None, representation: None, reader: ProgressiveReader::default() });
        return true;
    }
    let load_gen = p.load_gen;
    let media_id = h.fresh_id();
    h.media_playback.pending_fetches.insert(media_id, (node, load_gen, cors));
    let video = h.page.dom.is_element(node, Namespace::Html, "video");
    h.worker.set_media_destination(media_id, if video { RequestDestination::Video } else { RequestDestination::Audio });
    h.actions.push(HostAction::Resource(ResourceKind::Media { media_id }, url));
    true
}

/// Loads the first usable `<source>` child following `after`. Each one passed over gets an
/// `error` event; with none left the element waits with `NETWORK_NO_SOURCE` and no error.
fn try_source(h: &mut WebHost, node: NodeId, after: Option<NodeId>) {
    let mut sources: Vec<NodeId> = h.page.dom.children(node).collect();
    if let Some(after) = after {
        let skip = sources.iter().position(|&c| c == after).map_or(sources.len(), |i| i + 1);
        sources.drain(..skip);
    }
    sources.retain(|&c| h.page.dom.is_element(c, Namespace::Html, "source"));
    let mut previous = after;
    ensure_player(h, node).awaiting_source = false;
    for source in sources {
        let attr = |name| h.page.dom.get_attr(source, name).unwrap_or("");
        let (src, mime, media) = (attr("src").to_owned(), attr("type"), attr("media"));
        let usable = !src.is_empty()
            && (mime.is_empty() || !can_play_type(mime, &h.media_playback.codec_support).is_empty())
            && (media.trim().is_empty()
                || makepad_web_css::parse_media_query_list(&makepad_web_css::tokenize(media)).matches(&h.media_ctx()));
        if usable {
            let p = ensure_player(h, node);
            (p.candidate, p.previous_source) = (Some(source), previous);
            if fetch_resource(h, node, &src, None) { return; }
        }
        h.media_playback.pending_node_events.push_back((source, "error"));
        previous = Some(source);
    }
    let p = ensure_player(h, node);
    (p.candidate, p.previous_source, p.awaiting_source, p.network_state) = (None, previous, true, NETWORK_NO_SOURCE);
}

/// A resource that could not be used: the next `<source>`, or the element's own error.
fn resource_failed(h: &mut WebHost, node: NodeId, msg: &str) {
    if let Some(p) = h.media_playback.players.get_mut(&node) {
        p.range_load = None;
        if p.ready_state != HAVE_NOTHING {
            set_media_error(h, node, 2, msg);
            return;
        }
        p.progressive_ms = None;
    }
    match h.media_playback.players.get(&node).map(|p| (p.candidate, p.previous_source)) {
        Some((Some(source), _)) if h.page.dom.parent(source) == Some(node) => {
            h.media_playback.pending_node_events.push_back((source, "error"));
            try_source(h, node, Some(source));
        }
        // The candidate was moved away: selection goes on from where it stood.
        Some((Some(_), previous)) => try_source(h, node, previous),
        _ => set_media_error(h, node, 4, msg),
    }
}

/// Queues the synchronous section of each pending resource selection as a microtask of its own,
/// so it takes its turn among those the running script queues. A `<source>` insertion has no
/// script context to queue from, so the next media call or state read does it.
pub(crate) fn await_stable_state(cx: &mut JsContext) -> JsResult<()> {
    loop {
        let next = with_host(cx, |vm, h| {
            let Some(s) = h.media_playback.pending_select.iter_mut().find(|s| !s.queued) else { return Ok(None) };
            s.queued = true;
            let load = vec![JsValue::from_f64(f64::from(s.node.0.get())), JsValue::from_f64(s.load_gen as f64)];
            Ok(Some((load, h.realm_intrinsics(vm).queue_microtask)))
        })?;
        let Some((load, queue)) = next else { return Ok(()) };
        let select = cx.vm.new_native_fn("selectMediaResource", 2, |cx, _, a| {
            let (node, load_gen) = (arg(a, 0).as_number(), arg(a, 1).as_number());
            with_host(cx, |_, h| {
                let is_this = |s: &PendingSelect| Some(f64::from(s.node.0.get())) == node && Some(s.load_gen as f64) == load_gen;
                if let Some(at) = h.media_playback.pending_select.iter().position(is_this) {
                    let selection = h.media_playback.pending_select.remove(at);
                    selection.run(h);
                }
                Ok(JsValue::UNDEFINED)
            })
        }, false);
        let task = cx.vm.alloc_bound_fn(Some(cx.vm.realm.function_proto), select, JsValue::UNDEFINED, load);
        cx.call(JsValue::from_obj(queue), JsValue::UNDEFINED, &[JsValue::from_obj(task)])?;
    }
}

/// A `<source>` was inserted into, or removed from, its parent. An insertion starts the
/// selection of an empty media element, or resumes one that ran out of sources.
pub(crate) fn source_mutated(h: &mut WebHost, source: NodeId) {
    let dom = &h.page.dom;
    let Some(node) = dom.parent(source).filter(|&p| dom.is_element(p, Namespace::Html, "video") || dom.is_element(p, Namespace::Html, "audio")) else { return };
    if dom.has_attr(node, "src") { return; }
    let p = ensure_player(h, node);
    if p.src_object.is_some() { return; }
    if p.network_state == NETWORK_EMPTY {
        p.load_gen += 1;
        p.network_state = NETWORK_NO_SOURCE;
        let load_gen = p.load_gen;
        h.media_playback.pending_select.push(PendingSelect { node, load_gen, named: None, queued: false });
    } else if p.awaiting_source {
        let after = p.previous_source;
        // With none considered yet, or the last one gone, any child is new.
        let children = || h.page.dom.children(node);
        let follows = after.filter(|&a| children().any(|c| c == a))
            .is_none_or(|a| children().skip_while(|&c| c != a).skip(1).any(|c| c == source));
        if !follows { return; }
        ensure_player(h, node).network_state = NETWORK_LOADING;
        try_source(h, node, after);
    }
}

/// Markup media chooses its resource as soon as a script asks about it.
fn load_parsed(cx: &mut JsContext, t: JsValue) -> JsResult<()> {
    with_host(cx, |vm, h| {
        let n = media_node(vm, h, t)?;
        if h.media_playback.scanned_initial_media || h.media_playback.players.get(&n).is_some_and(|p| p.load_gen != 0) { return Ok(()); }
        let dom = &h.page.dom;
        let parsed = dom.get_attr(n, "src").is_some_and(|s| !s.is_empty())
            || dom.children(n).any(|c| dom.is_element(c, Namespace::Html, "source"));
        if parsed { load_media(h, n); }
        Ok(())
    })?;
    await_stable_state(cx)
}

fn run_resource_selection(h: &mut WebHost) {
    for selection in std::mem::take(&mut h.media_playback.pending_select) { selection.run(h); }
}

/// Opens the sources that `load_media` chose. A source serves one element.
fn attach_media_sources(h: &mut WebHost) {
    for (node, ms_id, load_gen) in std::mem::take(&mut h.media_playback.pending_attach) {
        if h.media_playback.players.get(&node).is_none_or(|p| p.load_gen != load_gen) { continue; }
        // `sourceopen` follows the element's `loadstart`.
        if h.media_playback.pending_node_events.contains(&(node, "loadstart")) {
            h.media_playback.pending_attach.push((node, ms_id, load_gen));
            continue;
        }
        let Some(ms) = h.media_playback.media_sources.get_mut(&ms_id) else { continue };
        if ms.state.ready_state != MediaSourceReadyState::Closed {
            set_media_error(h, node, 4, "MediaSource is already attached");
            continue;
        }
        (ms.state.attached_media, ms.state.ready_state) = (Some(node), MediaSourceReadyState::Open);
        h.media_playback.pending_host_events.push_back((ms.obj, "sourceopen"));
        if let Some(p) = h.media_playback.players.get_mut(&node) { p.attached_ms = Some(ms_id); }
    }
}

/// A `MediaSource` stream that failed with `MediaError` `code`. Before metadata the source is
/// unusable: the element reports it unsupported and detaches it, which closes it.
pub(crate) fn media_source_failed(h: &mut WebHost, node: NodeId, code: u16, msg: &str) {
    let early = h.media_playback.players.get(&node).is_none_or(|p| p.ready_state == HAVE_NOTHING);
    set_media_error(h, node, if early { 4 } else { code }, msg);
    if !early { return; }
    if let Some(p) = h.media_playback.players.get_mut(&node) { mse_worker::detach(p); }
    if let Some(ms_id) = h.media_playback.players.get_mut(&node).and_then(|p| p.attached_ms.take()) {
        h.media_playback.detach_media_source(ms_id);
    }
}

fn media_play(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let cap = Capability::new(cx)?;
    let settle_now = with_host(cx, |vm, h| {
        let (n, now_ns) = (media_node(vm, h, t)?, clock_now_ns(h));
        if !crate::media_youtube_apis::media_autoplay_allowed(h, h.owner_document(n)) {
            return Ok(Some(Err(h.dom_exception(vm, "NotAllowedError", "Autoplay blocked by permissions policy"))));
        }
        load_if_empty(h, n);
        let p = ensure_player(h, n);
        if p.error.is_some() { return Ok(Some(Err(h.dom_exception(vm, "NotSupportedError", "Media element has an error")))); }
        if p.ended { seek_media(h, n, 0.0); }
        let p = ensure_player(h, n);
        let was_paused = p.paused;
        (p.paused, p.ended, p.anchor_pts_ns, p.anchor_wall_ns, p.autoplay_blocked) = (false, false, p.current_time_ns, now_ns, true);
        if was_paused { h.media_playback.pending_node_events.push_back((n, "play")); }
        if h.media_playback.players[&n].ready_state >= HAVE_FUTURE_DATA && !h.media_playback.players[&n].seeking {
            let p = h.media_playback.players.get_mut(&n).unwrap();
            sync_session_playback_state(p);
            if !p.fired_playing { p.fired_playing = true; h.media_playback.pending_node_events.push_back((n, "playing")); }
            Ok(Some(Ok(JsValue::UNDEFINED)))
        } else {
            if was_paused && h.media_playback.players[&n].ready_state <= HAVE_CURRENT_DATA { h.media_playback.pending_node_events.push_back((n, "waiting")); }
            h.media_playback.players.get_mut(&n).unwrap().play_promises.push(cap);
            Ok(None)
        }
    })?;
    await_stable_state(cx)?;
    if let Some(res) = settle_now { cap.settle(cx, res) } else { Ok(JsValue::from_obj(cap.promise())) }
}

/// `play()` and `pause()` on an element that never chose a resource start choosing one.
fn load_if_empty(h: &mut WebHost, node: NodeId) {
    if h.media_playback.players.get(&node).is_none_or(|p| p.network_state == NETWORK_EMPTY && p.src_object.is_none()) {
        load_media(h, node);
    }
}

fn media_pause(h: &mut WebHost, node: NodeId) {
    load_if_empty(h, node);
    let p = ensure_player(h, node);
    p.autoplay_blocked = true;
    if !p.paused {
        (p.paused, p.fired_playing) = (true, false);
        sync_session_playback_state(p);
        let aborted: Vec<_> = p.play_promises.drain(..).collect();
        for cap in aborted { h.media_playback.pending_media_settles.push((cap, Some(("AbortError", "play() interrupted by pause()")))); }
        h.media_playback.pending_node_events.extend([(node, "timeupdate"), (node, "pause")]);
    }
}

pub(crate) fn seek_media(h: &mut WebHost, node: NodeId, secs: f64) {
    let now_ns = clock_now_ns(h);
    let p = ensure_player(h, node);
    if p.error.is_some() || p.ready_state == HAVE_NOTHING || matches!(p.src_object, Some(SrcObjectKind::MediaStream(_))) { return; }
    let Some((start, end)) = player_seekable_range(h, node) else {
        ensure_player(h, node).seeking = false;
        return;
    };
    let duration = player_duration_ns(h, node);
    let target_ns = ((secs.clamp(start, end) * 1e9).round() as i64).min(duration.unwrap_or(i64::MAX));
    let sample_ns = seek_sample_ns(target_ns, duration);
    let buffered = buffered_end_at(&player_buffered_ranges(h, node), sample_ns, true).is_some();
    let waiting = {
        let p = ensure_player(h, node);
        p.retire_schedule();
        (p.current_time_ns, p.anchor_pts_ns, p.anchor_wall_ns, p.last_audio_pts_ns) = (target_ns, target_ns, now_ns, None);
        (p.ended, p.stalled, p.seeking) = (false, false, true);
        // Script can replace currentTime repeatedly in one turn. Stop the
        // clock now and flush the decoder once for the last requested time.
        p.pending_seek_flush = true;
        sync_session_playback_state(p);
        if !buffered {
            if let (Some(load), Some(ms)) = (&mut p.range_load, &mut p.progressive_ms) {
                load.reader.seek(ms, sample_ns);
            }
        }
        !buffered && p.wait_for_seek_data(HAVE_METADATA)
    };
    h.media_playback.pending_node_events.push_back((node, "seeking"));
    if waiting { h.media_playback.pending_node_events.extend([(node, "timeupdate"), (node, "waiting")]); }
}

// ----- PageSession Integration -----

impl PageSession {
    /// Media requests stay on the page fetch pool, including subframe
    /// credentials, CSP redirects, referrer policy, COEP and navigation cancellation.
    fn request_media_range(&mut self, node: NodeId) -> Result<(), String> {
        use crate::csp::{Destination, RedirectCheck, Request};
        use crate::fetch_worker::{FetchId, FetchJob};
        use crate::session_ext::CorsSetting;
        use makepad_web_net::{FetchMetadata, RedirectMode};

        let Some(p) = self.host.media_playback.players.get_mut(&node) else { return Ok(()) };
        let Some(load) = p.range_load.as_mut() else { return Ok(()) };
        if p.error.is_some() || load.requested.is_some() { return Ok(()); }
        let Some(mut range) = load.reader.request(p.progressive_ms.as_ref(), p.current_time_ns, p.paused) else {
            if p.network_state == NETWORK_LOADING {
                self.host.media_playback.pending_node_events.push_back((node, "suspend"));
            }
            return Ok(());
        };
        if !self.config.loads_subresources() { return Err("subresources are off".into()); }
        if let Some((_, size, _)) = load.representation { range.end = range.end.min(size); }
        if range.is_empty() { return Err("invalid media range".into()); }
        let headers = vec![("Range".into(), format_args!("bytes={}-{}", range.start, range.end - 1).into())];
        load.requested = Some(range);
        p.network_state = NETWORK_LOADING;
        let (mut url, cors, load_gen) = (load.url.clone(), load.cors, p.load_gen);
        let doc = self.host.owner_document(node);
        self.host.settle_meta_policies(doc);
        self.host.upgrade_insecure(doc, &mut url);
        let check = Request { nonce: self.host.element_nonce(node), ..Request::new(&url, Destination::Media) };
        if !self.host.csp_allows_request(doc, &check, None) { return Err("media refused by Content-Security-Policy".into()); }
        let redirects = self.host.csp(doc).map(|csp| RedirectCheck::new(csp, &check));
        let media_id = self.host.fresh_id();
        self.host.media_playback.pending_fetches.insert(media_id, (node, load_gen, cors));
        let kind = ResourceKind::Media { media_id };
        let (mode, credentials) = self.subresource_cors(kind, CorsSetting::NoCors);
        let fetch_id = FetchId(self.handle());
        self.devtools_net_asked(fetch_id.0, kind, &url);
        let job = FetchJob {
            fetch_id, nav_id: self.nav_id, kind, url, origin: Some(self.host.document_origin(doc)),
            mode, credentials, redirect: RedirectMode::Follow, headers, body: Vec::new(),
            allow_file: false, method: "GET".into(),
        };
        let video = self.host.page.dom.is_element(node, Namespace::Html, "video");
        let meta = FetchMetadata {
            destination: if video { RequestDestination::Video } else { RequestDestination::Audio },
            referrer: self.host.document_referrer_url(doc), referrer_policy: self.host.document_referrer_policy(doc),
            user_activated: false, embedder_policy: self.host.document_coep(doc),
            ..Default::default()
        };
        if let Err(error) = self.worker.submit_checked(job, meta, redirects) {
            self.devtools.net.failed(fetch_id.0, &error);
            self.host.media_playback.pending_fetches.remove(&media_id);
            return Err(error);
        }
        self.a11y.on_net_start(fetch_id, "GET");
        self.requested += 1;
        self.outstanding += 1;
        Ok(())
    }

    fn append_progressive(&mut self, node: NodeId, cors: Option<bool>, result: Result<DecodedPayload, String>) -> Result<(), MseError> {
        let Ok(DecodedPayload::Bytes { bytes, final_url, headers, status, same_origin_chain, .. }) = result else {
            return Err(MseError::Malformed("Failed to fetch progressive media".into()));
        };
        let origin = self.host.document_origin(self.host.owner_document(node));
        let clean = cors.is_some() || final_url.scheme() == "data" || (same_origin_chain && origin.same_origin(&final_url.origin()));
        let p = self.host.media_playback.players.get_mut(&node).unwrap();
        let first = p.progressive_ms.is_none();
        if first || !clean { p.taint_flag.store(!clean, Ordering::Release); }
        let (max_v, max_a) = (self.config.max_video_buffer_bytes, self.config.max_audio_buffer_bytes);
        if let Some(load) = p.range_load.as_mut().filter(|_| status == 206) {
            let (start, size) = load.validate(&final_url, &headers, bytes.len())
                .ok_or_else(|| MseError::Malformed("Invalid or changed media byte range".into()))?;
            let ms = p.progressive_ms.get_or_insert_with(|| MediaSourceState::new(0, max_v, max_a));
            load.reader.push(ms, start, &bytes, size, p.current_time_ns)?;
        } else {
            // A server without byte ranges may answer the initial probe with
            // the complete representation. Never combine that with a partial one.
            if !first || status != 200 || bytes.is_empty() || (p.range_load.is_some() && headers.iter().any(|(k, v)|
                k.eq_ignore_ascii_case("Accept-Ranges") && v.trim().eq_ignore_ascii_case("bytes"))) {
                return Err(MseError::Malformed("Server did not honor the media range".into()));
            }
            p.progressive_ms = Some(build_progressive_ms(&bytes, max_v, max_a)?);
            p.range_load = None;
        }
        let ms = p.progressive_ms.as_ref().unwrap();
        let complete = p.range_load.is_none();
        self.host.media_playback.pending_node_events.push_back((node, "progress"));
        if !ms.all_inits_received() { return Ok(()); }
        if ms.duration_ns != p.duration_ns {
            p.duration_ns = ms.duration_ns;
            self.host.media_playback.pending_node_events.push_back((node, "durationchange"));
        }
        if p.ready_state == HAVE_NOTHING {
            let dims = ms.video_dimensions();
            let audio = ms.source_buffers.iter().find(|sb| sb.audio_track.is_some()).map(|sb| sb.audio_language.clone());
            let video = ms.source_buffers.iter().find(|sb| sb.video_track.is_some()).map(|sb| sb.video_language.clone());
            self.host.media_playback.pending_track_ops.push_back(TrackOp::Resource { node, tracks: Some((audio, video)) });
            media_metadata(&mut self.host, node, dims);
        }
        if complete { self.host.media_playback.pending_node_events.push_back((node, "suspend")); }
        Ok(())
    }

    pub(crate) fn media_arrived(&mut self, media_id: u64, result: Result<DecodedPayload, String>, events: &mut Events) {
        let Some((node, load_gen, cors)) = self.host.media_playback.pending_fetches.remove(&media_id) else { return };
        if self.host.media_playback.players.get(&node).is_none_or(|p| p.load_gen != load_gen) { return; }
        match self.append_progressive(node, cors, result) {
            Ok(()) => {}
            Err(MseError::Encrypted) => set_media_error(&mut self.host, node, 3, "Encrypted media is not supported"),
            Err(MseError::Malformed(msg)) => resource_failed(&mut self.host, node, &msg),
            Err(MseError::QuotaExceeded) => set_media_error(&mut self.host, node, 3, "Media buffer quota exceeded"),
        }
        self.step_media(events, false);
    }

    pub(crate) fn step_media(&mut self, events: &mut Events, render_opportunity: bool) {
        if self.pending.is_some() { return; }
        if render_opportunity { self.host.media_playback.display.opportunity(self.host.clock.now()); }
        run_resource_selection(&mut self.host);
        attach_media_sources(&mut self.host);
        mse_worker::step(&mut self.host);
        if !self.host.media_playback.scanned_initial_media && self.host.ready_state != ReadyState::Loading {
            self.host.media_playback.scanned_initial_media = true;
            let media_nodes: Vec<NodeId> = self.host.page.dom.descendants(self.host.page.doc).filter(|&n| {
                self.host.media_playback.players.get(&n).is_none_or(|p| p.load_gen == 0) && self.host.page.dom.element_data(n).is_some_and(|e| {
                    (e.is_html("video") || e.is_html("audio"))
                        && (e.attr("src").is_some_and(|s| !s.is_empty())
                            || self.host.page.dom.children(n).any(|c| self.host.page.dom.is_element(c, Namespace::Html, "source")))
                })
            }).collect();
            for n in media_nodes { load_media(&mut self.host, n); }
            run_resource_selection(&mut self.host);
            self.scan_text_tracks(events);
        }
        for _ in 0..4 {
            if self.host.media_playback.pending_host_events.is_empty() && self.host.media_playback.pending_track_ops.is_empty() { break; }
            self.drain_media_host_events(events, HashMap::new());
        }
        let ready_before = self.process_pending_sb_ops();
        let nodes: Vec<NodeId> = self.host.media_playback.players.keys().copied().collect();
        for node in nodes {
            if let Err(error) = self.request_media_range(node) { resource_failed(&mut self.host, node, &error); }
            step_one_player(&mut self.host, node, events, render_opportunity);
        }
        self.drain_media_host_events(events, ready_before);
        // Tracks a handler of those removed are gone before the element's own events.
        self.apply_queued_tracks(events);
        self.drain_media_node_events(events, self.host.media_playback.pending_node_events.len());
        self.drain_media_promises(events);
        self.drain_vfc_callbacks(events);
    }

    /// Markup `<track>`s load without any script asking for them.
    fn scan_text_tracks(&mut self, events: &mut Events) {
        let dom = &self.host.page.dom;
        let in_media = |n: NodeId| dom.is_element(n, Namespace::Html, "track")
            && dom.parent(n).is_some_and(|p| dom.is_element(p, Namespace::Html, "video") || dom.is_element(p, Namespace::Html, "audio"));
        if !dom.descendants(self.host.page.doc).any(in_media) { return; }
        self.set_fuel(self.config.turn_ops_budget);
        let Some(js) = self.js.as_mut() else { return };
        let res = js.with_context(Some(&mut self.host), |cx| text_track_call(cx, "scan", &[]).map(|_| ()));
        self.record_ops(); if let Err(e) = res { self.report_error(e); }
        self.microtasks(events); self.after_turn(events);
    }

    /// Track lists change before the events that announce the change.
    fn apply_queued_tracks(&mut self, events: &mut Events) {
        if self.host.media_playback.pending_track_ops.is_empty() { return; }
        self.set_fuel(self.config.turn_ops_budget);
        let Some(js) = self.js.as_mut() else { return };
        let res = js.with_context(Some(&mut self.host), apply_track_ops);
        self.record_ops(); if let Err(e) = res { self.report_error(e); }
        self.microtasks(events); self.after_turn(events);
    }

    fn drain_media_host_events(&mut self, events: &mut Events, ready_before: HashMap<NodeId, usize>) {
        let doc = self.document;
        // Walk backwards once to collect each affected element's events through
        // loadeddata or loadedmetadata, leaving later playback events queued.
        // Only the append that supplied the data precedes this element's update.
        struct Readiness { node: NodeId, load_gen: u64, kinds: Vec<&'static str> }
        let mut readiness = HashMap::<usize, Readiness>::new();
        if !ready_before.is_empty() {
            let playback = &mut self.host.media_playback;
            let queue = &mut playback.pending_node_events;
            for _ in 0..queue.len() {
                let (node, kind) = queue.pop_back().unwrap();
                if let Some(&index) = ready_before.get(&node) {
                    if matches!(kind, "loadedmetadata" | "loadeddata") || readiness.contains_key(&index) {
                        readiness.entry(index).or_insert_with(|| Readiness {
                            node, load_gen: playback.players[&node].load_gen, kinds: Vec::new(),
                        }).kinds.push(kind);
                        continue;
                    }
                }
                queue.push_front((node, kind));
            }
        }
        self.apply_queued_tracks(events);
        for i in 0..self.host.media_playback.pending_host_events.len() {
            if self.document != doc || self.pending.is_some() { break; }
            if let Some(Readiness { node, load_gen, kinds }) = readiness.remove(&i) {
                // A handler on another buffer can replace this resource.
                if self.host.media_playback.players.get(&node).is_some_and(|p| p.load_gen == load_gen) {
                    let count = kinds.len();
                    for kind in kinds { self.host.media_playback.pending_node_events.push_front((node, kind)); }
                    self.drain_media_node_events(events, count);
                }
            }
            if self.document != doc || self.pending.is_some() { break; }
            let Some((obj, kind)) = self.host.media_playback.pending_host_events.pop_front() else { break };
            self.set_fuel(self.config.turn_ops_budget);
            let Some(js) = self.js.as_mut() else { return };
            let res = js.with_context(Some(&mut self.host), |cx| {
                let (target, ev) = (JsValue::from_obj(obj), with_host(cx, |vm, h| Ok(crate::mse_js::media_host_event(vm, h, obj, kind)))?);
                let mark = cx.root_mark(); cx.root(target); cx.root(ev);
                let r = dispatch(cx, target, ev).map(|_| ()); cx.root_reset(mark); r
            });
            self.record_ops(); if let Err(e) = res { self.report_error(e); }
            self.microtasks(events); self.after_turn(events);
        }
    }

    fn drain_media_node_events(&mut self, events: &mut Events, count: usize) {
        let doc = self.document;
        for _ in 0..count {
            if self.document != doc || self.pending.is_some() { break; }
            let Some((node, kind)) = self.host.media_playback.pending_node_events.pop_front() else { break };
            if self.host.page.dom.node(node).is_some() {
                if kind == TRACK_SELECTION {
                    self.select_text_track(node, events);
                    continue;
                }
                if kind == "suspend" {
                    if let Some(p) = self.host.media_playback.players.get_mut(&node).filter(|p| p.progressive_ms.is_some()) {
                        p.network_state = NETWORK_IDLE;
                    }
                }
                let fullscreen = matches!(kind, "fullscreenchange" | "fullscreenerror");
                let target = if fullscreen && !self.host.is_in_active_doc(node) { self.host.owner_document(node) } else { node };
                let init = crate::events_extra::EventInit { composed: fullscreen, ..Default::default() };
                self.fire(Some(target), kind, "Event", fullscreen, false, init, events);
            }
        }
    }

    fn select_text_track(&mut self, track: NodeId, events: &mut Events) {
        self.set_fuel(self.config.turn_ops_budget);
        let Some(js) = self.js.as_mut() else { return };
        let res = js.with_context(Some(&mut self.host), |cx| {
            let element = with_host(cx, |vm, h| Ok(h.wrap_node(vm, track)))?;
            let mark = cx.root_mark();
            cx.root(element);
            let result = text_track_call(cx, "selected", &[element]).map(|_| ());
            cx.root_reset(mark);
            result
        });
        self.record_ops(); if let Err(e) = res { self.report_error(e); }
        self.microtasks(events); self.after_turn(events);
    }

    fn drain_media_promises(&mut self, events: &mut Events) {
        if self.host.media_playback.pending_media_settles.is_empty() { return; }
        let items = std::mem::take(&mut self.host.media_playback.pending_media_settles);
        self.set_fuel(self.config.turn_ops_budget);
        let Some(js) = self.js.as_mut() else { return };
        let res = js.with_context(Some(&mut self.host), |cx| {
            let mark = cx.root_mark();
            for (cap, _) in &items { cap.root(cx); }
            // In the window that asked; once its document is gone the promise never settles.
            let r = items.into_iter().try_for_each(|(cap, err)| {
                let owner = cap.owner();
                if !with_host(cx, |_, h| Ok(h.frame_task_live(owner)))? { return Ok(()); }
                crate::frames::with_frame(cx, Some(owner.frame), |cx| {
                    let val = match err { None => Ok(JsValue::UNDEFINED), Some((n, m)) => with_host(cx, |vm, h| Err(h.dom_exception(vm, n, m))) };
                    cap.settle(cx, val).map(|_| ())
                })
            });
            cx.root_reset(mark); r
        });
        self.record_ops(); if let Err(e) = res { self.report_error(e); }
        self.microtasks(events); self.after_turn(events);
    }

    fn drain_vfc_callbacks(&mut self, events: &mut Events) {
        if self.host.media_playback.pending_vfcs.is_empty() { return; }
        self.host.media_playback.pending_vfcs.reverse();
        self.set_fuel(self.config.turn_ops_budget);
        let Some(js) = self.js.as_mut() else { return };
        let res = js.with_context(Some(&mut self.host), |cx| {
            while let Some(DueVideoFrameCallback { node, callback: (_, cb), timing: t }) =
                with_host(cx, |_, h| Ok(h.media_playback.pending_vfcs.pop()))?
            {
                let mark = cx.root_mark();
                cx.root(JsValue::from_obj(cb));
                let (this_val, meta) = with_host(cx, |vm, h| {
                    let meta = vm.new_object();
                    for (k, v) in [("presentationTime", t.presentation_ms), ("expectedDisplayTime", t.expected_display_ms),
                        ("mediaTime", t.media_time), ("width", f64::from(t.width)), ("height", f64::from(t.height)),
                        ("presentedFrames", f64::from(t.presented_frames))] { field(vm, meta, k, JsValue::number(v)); }
                    if let Some(rtp) = t.rtp { field(vm, meta, "rtpTimestamp", JsValue::number(rtp.into())); }
                    Ok((h.wrap_node(vm, node), JsValue::from_obj(meta)))
                })?;
                cx.root(this_val); cx.root(meta);
                let result = match cx.call(JsValue::from_obj(cb), this_val, &[JsValue::number(t.presentation_ms), meta]) {
                    Err(JsException::Thrown(e)) => { cx.root(e); crate::js_host::report_throw(cx, e) }
                    other => other.map(|_| ()),
                };
                cx.root_reset(mark);
                result?;
            }
            Ok(())
        });
        self.record_ops(); if let Err(e) = res { self.report_error(e); }
        self.microtasks(events); self.after_turn(events);
    }
}

// ----- Text tracks (HTML §4.8.11.11) and WebVTT -----

/// Compiled when a page first touches a text track; `baseList` is the element's native
/// `TextTrackList` object.
const TEXT_TRACKS: &str = r#"(function (fire, baseList, setActive, queueSelection) {
  const lists = new WeakMap(), media = new WeakMap(), trackOf = new WeakMap(), elements = new WeakMap(),
    lines = new WeakMap(), handlers = new WeakMap(), eventTracks = new WeakMap(), deferred = new WeakSet();
  const illegal = () => { throw new TypeError('Illegal constructor'); };
  const event = (proto, name, type) => Object.defineProperty(proto, 'on' + type, {
    configurable: true, enumerable: true,
    get() { return handlers.get(this)?.get(type)?.call ?? null; },
    set(call) {
      let map = handlers.get(this);
      if (!map) handlers.set(this, map = new Map());
      let slot = map.get(type);
      if (!slot) {
        map.set(type, slot = { call: null });
        this.addEventListener(type, e => { if (slot.call && slot.call.call(this, e) === false) e.preventDefault(); });
      }
      slot.call = typeof call === 'function' || (typeof call === 'object' && call) ? call : null;
    },
  });
  const attributes = (Class, table) => {
    for (const [name, [get, set]] of Object.entries(table))
      Object.defineProperty(Class.prototype, name, { configurable: true, enumerable: true, get, set });
  };
  const fireTrack = (target, type, track) => fire(target, type, track && (e => {
    Object.setPrototypeOf(e, TrackEvent.prototype);
    eventTracks.set(e, track);
  }));
  const queue = (target, type, track) => setTimeout(() => fireTrack(target, type, track), 0);
  const oneOf = (value, allowed) => allowed.includes(value);

  // Indexed properties of a live list: only the positions that changed are redefined.
  const fill = (list, items, state) => {
    for (let i = 0; i < Math.max(items.length, state.length); i++) {
      if (i >= items.length) delete list[i];
      else if (state.shown?.[i] !== items[i]) Object.defineProperty(list, i, { configurable: true, enumerable: true, value: items[i] });
    }
    state.length = items.length;
    state.shown = items.slice();
  };

  class TextTrackCueList {
    constructor() { illegal(); }
    get length() { return lines.get(this).length; }
    getCueById(id) {
      id = String(id);
      if (id) for (let i = 0; i < this.length; i++) if (this[i].id === id) return this[i];
      return null;
    }
    [Symbol.iterator]() { return Array.prototype[Symbol.iterator].call(this); }
  }
  const index = /^(0|[1-9]\d*)$/;
  const indexed = { set: (target, key, value, receiver) => !(typeof key === 'string' && index.test(key)) && Reflect.set(target, key, value, receiver) };
  const cueList = () => { const list = new Proxy(Object.create(TextTrackCueList.prototype), indexed); lines.set(list, { length: 0 }); return list; };
  // Cue order: earlier start first, then later end; equals keep the order they were added in.
  const before = (a, b) => cues.get(a).startTime - cues.get(b).startTime || cues.get(b).endTime - cues.get(a).endTime
    || cues.get(a).order - cues.get(b).order;
  let added = 0;
  const insert = (list, cue) => {
    let low = 0, high = list.length;
    while (low < high) {
      const mid = (low + high) >> 1;
      if (before(list[mid], cue) <= 0) low = mid + 1; else high = mid;
    }
    list.splice(low, 0, cue);
  };
  const sync = track => {
    const state = tracks.get(track);
    fill(state.list, state.cues, lines.get(state.list));
    fill(state.activeList, state.cues.filter(c => state.active.has(c)), lines.get(state.activeList));
  };
  // Many cues added by one script are activated together.
  const waiting = new Set();
  const later = element => {
    if (!element || waiting.has(element)) return;
    waiting.add(element);
    queueMicrotask(() => { waiting.delete(element); advance(element); });
  };

  const cues = new WeakMap(), tracks = new WeakMap();
  class TextTrackCue extends EventTarget {
    constructor() { if (new.target === TextTrackCue) illegal(); super(); }
  }
  const retime = cue => {
    const t = cues.get(cue).track;
    if (!t) return;
    const state = tracks.get(t);
    state.cues.splice(state.cues.indexOf(cue), 1);
    insert(state.cues, cue);
    sync(t);
    later(state.owner);
  };
  const time = (name, value, endless) => {
    value = Number(value);
    if (Number.isNaN(value) || value === -Infinity && endless || (!endless && !Number.isFinite(value))) throw new TypeError(name + ' must be a number');
    return value;
  };
  const plain = name => [function () { return cues.get(this)[name]; }, function (v) { cues.get(this)[name] = v; }];
  attributes(TextTrackCue, {
    track: [function () { return cues.get(this).track; }],
    id: [function () { return cues.get(this).id; }, function (v) { cues.get(this).id = String(v); }],
    startTime: [function () { return cues.get(this).startTime; }, function (v) { cues.get(this).startTime = time('startTime', v); retime(this); }],
    endTime: [function () { return cues.get(this).endTime; }, function (v) { cues.get(this).endTime = time('endTime', v, true); retime(this); }],
    pauseOnExit: [function () { return cues.get(this).pauseOnExit; }, function (v) { cues.get(this).pauseOnExit = !!v; }],
  });
  event(TextTrackCue.prototype, 'cue', 'enter');
  event(TextTrackCue.prototype, 'cue', 'exit');

  const keyword = (name, allowed) => [function () { return cues.get(this)[name]; },
    function (v) { if (oneOf(String(v), allowed)) cues.get(this)[name] = String(v); }];
  const percentage = v => {
    v = Number(v);
    if (!Number.isFinite(v)) throw new TypeError('not a finite number');
    if (v < 0 || v > 100) throw new DOMException('not a percentage', 'IndexSizeError');
    return v;
  };
  const autoOr = convert => v => v === 'auto' ? v : convert(v);
  const finite = v => { v = Number(v); if (!Number.isFinite(v)) throw new TypeError('not a finite number'); return v; };
  const converted = (name, convert) => [function () { return cues.get(this)[name]; }, function (v) { cues.get(this)[name] = convert(v); }];
  class VTTCue extends TextTrackCue {
    constructor(startTime, endTime, text) {
      if (arguments.length < 3) throw new TypeError('VTTCue requires 3 arguments');
      super();
      cues.set(this, {
        track: null, id: '', startTime: time('startTime', startTime), endTime: time('endTime', endTime, true), pauseOnExit: false,
        region: null, vertical: '', snapToLines: true, line: 'auto', lineAlign: 'start', position: 'auto',
        positionAlign: 'auto', size: 100, align: 'center', text: String(text),
      });
    }
    getCueAsHTML() {
      const root = document.createDocumentFragment(), open = [root];
      const entities = { amp: '&', lt: '<', gt: '>', nbsp: ' ', lrm: '‎', rlm: '‏' };
      for (const token of this.text.match(/<[^>]*>?|[^<]+/g) ?? []) {
        const parent = open[open.length - 1];
        if (token[0] !== '<') {
          parent.appendChild(document.createTextNode(token.replace(/&(amp|lt|gt|nbsp|lrm|rlm);/g, (_, n) => entities[n])));
          continue;
        }
        const m = /^<(\/?)(c|i|b|u|ruby|rt|v|lang)((?:\.[^\s.>]*)*)(?:\s+([^>]*))?>?$/.exec(token);
        if (!m) continue;
        const [, closing, name, classes, note = ''] = m;
        if (closing) { if (open.length > 1 && parent.cueName === name) open.pop(); continue; }
        if (name === 'rt' && parent.cueName !== 'ruby') continue;
        const element = document.createElement(name === 'c' || name === 'v' || name === 'lang' ? 'span' : name);
        if (classes) element.className = classes.split('.').filter(Boolean).join(' ');
        if (name === 'v') element.title = note.trim();
        if (name === 'lang') element.lang = note.trim();
        Object.defineProperty(element, 'cueName', { value: name });
        parent.appendChild(element);
        open.push(element);
      }
      if (!root.firstChild) root.appendChild(document.createTextNode(''));
      return root;
    }
  }
  attributes(VTTCue, {
    region: plain('region'),
    vertical: keyword('vertical', ['', 'rl', 'lr']),
    snapToLines: converted('snapToLines', v => !!v),
    line: converted('line', autoOr(finite)),
    lineAlign: keyword('lineAlign', ['start', 'center', 'end']),
    position: converted('position', autoOr(percentage)),
    positionAlign: keyword('positionAlign', ['line-left', 'center', 'line-right', 'auto']),
    size: converted('size', percentage),
    align: keyword('align', ['start', 'center', 'end', 'left', 'right']),
    text: converted('text', String),
  });

  class TextTrack extends EventTarget {
    constructor() { illegal(); }
    addCue(cue) {
      const data = cues.get(cue);
      if (!data) throw new TypeError('not a TextTrackCue');
      if (data.track) data.track.removeCue(cue);
      data.track = this;
      data.order = ++added;
      const state = tracks.get(this);
      insert(state.cues, cue);
      fill(state.list, state.cues, lines.get(state.list));
      later(state.owner);
    }
    removeCue(cue) {
      const data = cues.get(cue);
      if (!data) throw new TypeError('not a TextTrackCue');
      const state = tracks.get(this);
      if (data.track !== this) throw new DOMException('the cue is not in this track', 'NotFoundError');
      data.track = null;
      state.cues.splice(state.cues.indexOf(cue), 1);
      state.active.delete(cue);
      sync(this);
      later(state.owner);
    }
  }
  const read = name => [function () { return tracks.get(this)[name]; }];
  attributes(TextTrack, {
    kind: read('kind'), label: read('label'), language: read('language'), id: read('id'),
    inBandMetadataTrackDispatchType: [function () { return ''; }],
    // No text track comes from a `SourceBuffer` here; the read still checks the receiver.
    sourceBuffer: [Object.getOwnPropertyDescriptor({
      get sourceBuffer() { return tracks.get(this).sourceBuffer ?? null; },
    }, 'sourceBuffer').get, undefined],
    mode: [function () { return tracks.get(this).mode; }, function (v) {
      const state = tracks.get(this);
      v = String(v);
      if (!oneOf(v, ['disabled', 'hidden', 'showing']) || v === state.mode) return;
      state.mode = v;
      if (v === 'disabled') { state.active.clear(); sync(this); }
      const list = state.owner && lists.get(state.owner);
      if (list && !list.changing) { list.changing = true; setTimeout(() => { list.changing = false; fire(list.object, 'change'); }, 0); }
      if (state.element) load(state.element);
      advance(state.owner);
    }],
    cues: [function () { const s = tracks.get(this); return s.mode === 'disabled' ? null : s.list; }],
    activeCues: [function () { const s = tracks.get(this); return s.mode === 'disabled' ? null : s.activeList; }],
  });
  event(TextTrack.prototype, 'track', 'cuechange');

  const track = (fields, element) => {
    const object = new EventTarget();
    Object.setPrototypeOf(object, TextTrack.prototype);
    tracks.set(object, Object.assign({ id: '', mode: 'disabled', cues: [], list: cueList(), activeList: cueList(),
      active: new Set(), owner: null, element }, fields));
    return object;
  };

  class TextTrackList extends EventTarget {
    constructor() { illegal(); }
    get length() { return lists.get(media.get(this)).state.length; }
    getTrackById(id) {
      id = String(id);
      for (let i = 0; i < this.length; i++) if (this[i].id === id) return this[i];
      return null;
    }
  }
  for (const type of ['change', 'addtrack', 'removetrack']) event(TextTrackList.prototype, 'list', type);
  class TrackEvent extends Event {
    constructor(type, init) {
      super(...arguments);
      const value = init?.track ?? null;
      if (value !== null && !tracks.has(value) && !avTracks.has(value)) throw new TypeError('value is not a track');
      eventTracks.set(this, value);
    }
    get track() { return eventTracks.get(this); }
  }

  // The list holds the <track> children's tracks in tree order, then addTextTrack's.
  const refresh = element => {
    const list = lists.get(element);
    const found = Array.from(element.children).filter(c => c instanceof HTMLTrackElement).map(elementTrack);
    const items = found.concat(list.added);
    for (const t of list.items) if (!items.includes(t)) { tracks.get(t).owner = null; queue(list.object, 'removetrack', t); }
    for (const t of items) if (!list.items.includes(t)) { tracks.get(t).owner = element; queue(list.object, 'addtrack', t); }
    list.items = items;
    fill(list.object, items, list.state);
    later(element);
    for (const t of found) select(tracks.get(t).element);
  };
  // Queued on the media element's own task queue, ahead of the events a later call queues.
  const select = element => {
    const state = elementState(element);
    // A selected track only needs to catch up with its parent and mode.
    if (state.honored) return load(element);
    if (state.selecting) return;
    state.selecting = true;
    queueSelection(element);
  };
  const listFor = element => {
    let list = lists.get(element);
    if (list) return list;
    const object = baseList(element);
    Object.setPrototypeOf(object, TextTrackList.prototype);
    delete object.length;
    delete object.getTrackById;
    media.set(object, element);
    lists.set(element, list = { object, items: [], added: [], state: { length: 0 }, changing: false,
      poster: element.paused && !element.currentTime });
    // The poster is what shows until the element plays or seeks, and again once it loads anew.
    for (const type of ['play', 'playing', 'timeupdate', 'seeked', 'emptied'])
      element.addEventListener(type, () => { list.poster = false; advance(element); list.poster = type === 'emptied'; });
    new MutationObserver(records => {
      if (records.some(r => r.type === 'childList' && r.target === element)) refresh(element);
    }).observe(element, { childList: true });
    refresh(element);
    return list;
  };

  // Position changes need no cue parsing. Keep text as text, even when a
  // caption contains markup or a decoded entity resembles an HTML tag.
  const captions = (element, list) => {
    const active = [];
    for (const track of list.items) {
      const t = tracks.get(track);
      if (t.mode !== 'showing' || (t.kind !== 'captions' && t.kind !== 'subtitles')) continue;
      for (const cue of t.active) active.push(cue);
    }
    if (!active.length || !element.isConnected) {
      if (list.overlay) {
        list.removal.disconnect();
        list.overlay.remove();
        document.removeEventListener('scroll', list.position, true);
        window.removeEventListener('resize', list.position);
        list.overlay = list.position = list.removal = list.shown = null;
      }
      return;
    }
    if (list.shown && list.shown.length === active.length &&
        active.every((c,i) => list.shown[i] === cues.get(c).text)) return;
    if (!list.overlay) {
      const overlay = list.overlay = document.createElement('div');
      overlay.setAttribute('role','status');
      overlay.style.cssText = 'position:fixed;pointer-events:none;white-space:pre-line;text-align:center;overflow:hidden;color:white;background:rgba(0,0,0,0.8);font:16px/1.3 sans-serif;transform:translateY(-100%);z-index:2147483647';
      list.position = () => {
        if (!element.isConnected) return captions(element, list);
        const box = element.getBoundingClientRect();
        overlay.style.left = (box.left + box.width * 0.05) + 'px';
        overlay.style.top = (box.bottom - (element.controls ? 40 : box.height * 0.05)) + 'px';
        overlay.style.width = (box.width * 0.9) + 'px';
        overlay.style.maxHeight = box.height + 'px';
      };
      list.position();
      document.addEventListener('scroll', list.position, true);
      window.addEventListener('resize', list.position);
      list.removal = new MutationObserver(() => {
        if (!element.isConnected) captions(element, list);
      });
      for (let parent = element.parentNode; parent; parent = parent.parentNode)
        list.removal.observe(parent, { childList: true });
      (document.body || document.documentElement).appendChild(overlay);
    }
    list.shown = active.map(c => cues.get(c).text);
    list.overlay.textContent = active.map(c => c.getCueAsHTML().textContent).join('\n');
  };

  // Cue activation at the current playback position ("time marches on").
  const advance = element => {
    const list = element && lists.get(element);
    if (!list || list.poster) return;
    const now = element.currentTime;
    for (const t of list.items) {
      const state = tracks.get(t);
      if (state.mode === 'disabled') continue;
      let changed = false;
      for (const cue of state.cues) {
        const { startTime, endTime, pauseOnExit } = cues.get(cue);
        const active = element.readyState > 0 && startTime <= now && now < endTime;
        if (active === state.active.has(cue)) continue;
        changed = true;
        if (active) state.active.add(cue); else { state.active.delete(cue); if (pauseOnExit) element.pause(); }
        queue(cue, active ? 'enter' : 'exit');
      }
      if (changed) {
        sync(t);
        queue(t, 'cuechange');
        if (state.element) queue(state.element, 'cuechange');
      }
    }
    captions(element, list);
  };

  const kinds = ['subtitles', 'captions', 'descriptions', 'chapters', 'metadata'];
  const kindOf = element => {
    const value = element.getAttribute('kind');
    if (value === null) return 'subtitles';
    const lower = value.replace(/[A-Z]/g, c => c.toLowerCase());
    return kinds.includes(lower) ? lower : 'metadata';
  };
  const elementState = element => {
    let state = elements.get(element);
    if (state) return state;
    const object = track({ kind: kindOf(element) }, element);
    const data = tracks.get(object);
    for (const [name, attribute] of [['kind', 'kind'], ['label', 'label'], ['language', 'srclang'], ['id', 'id']])
      Object.defineProperty(data, name, { get: () => name === 'kind' ? kindOf(element) : element.getAttribute(attribute) ?? '' });
    elements.set(element, state = { track: object, readyState: 0, url: null, generation: 0, honored: false });
    new MutationObserver(records => {
      for (const r of records) {
        if (r.attributeName === 'src') load(element);
        else if (r.attributeName === 'default') { state.honored = false; select(element); }
      }
    }).observe(element, { attributes: true, attributeFilter: ['src', 'default'] });
    return state;
  };
  const elementTrack = element => elementState(element).track;

  // "Honor user preferences": a default track turns on unless a sibling of its group already has.
  const honor = element => {
    const state = elementState(element), parent = element.parentNode;
    if (!(parent instanceof HTMLMediaElement)) return;
    if (!state.honored) {
      state.honored = true;
      const data = tracks.get(state.track), kind = data.kind;
      if (element.hasAttribute('default') && data.mode === 'disabled') {
        const group = kind === 'subtitles' || kind === 'captions' ? ['subtitles', 'captions'] : [kind];
        const taken = kind !== 'metadata' && lists.get(parent)?.items.some(t =>
          group.includes(tracks.get(t).kind) && tracks.get(t).mode === 'showing');
        if (!taken) state.track.mode = kind === 'metadata' ? 'hidden' : 'showing';
      }
    }
    load(element);
  };

  const load = element => {
    const state = elementState(element);
    if (tracks.get(state.track).mode === 'disabled' || !(element.parentNode instanceof HTMLMediaElement)) return;
    const src = element.getAttribute('src'), url = src ? element.src : '';
    if (state.url === url) return;
    state.url = url;
    const generation = ++state.generation;
    forget(state);
    // `readyState` turns to loading at a stable state; the fetch starts now, so that a
    // `blob:` URL revoked by the same script still loads.
    queueMicrotask(() => { if (generation === state.generation) state.readyState = 1; });
    const data = tracks.get(state.track);
    const settle = text => {
      if (generation !== state.generation) return;
      const parsed = text === null ? null : parse(text);
      state.readyState = parsed ? 2 : 3;
      if (parsed) {
        for (const cue of parsed) { Object.assign(cues.get(cue), { track: state.track, order: ++added }); data.cues.push(cue); }
        data.cues.sort(before);
        sync(state.track);
        later(data.owner);
      }
      fire(element, parsed ? 'load' : 'error');
    };
    if (!url) { setTimeout(() => settle(null), 0); return; }
    const cors = element.parentNode.getAttribute('crossorigin');
    fetch(url, cors === null ? { mode: 'same-origin' } :
      { mode: 'cors', credentials: cors.toLowerCase() === 'use-credentials' ? 'include' : 'same-origin' })
      .then(r => r.ok ? r.text() : null).then(settle, () => settle(null));
  };
  // A new track URL empties the list at once.
  const forget = state => {
    const data = tracks.get(state.track);
    for (const cue of data.cues.splice(0)) cues.get(cue).track = null;
    data.active.clear();
    sync(state.track);
  };

  const stamp = text => {
    const m = /^(?:(\d{2,}):)?(\d{2}):(\d{2})\.(\d{3})$/.exec(text) ?? /^(\d+):(\d{2}):(\d{2})\.(\d{3})$/.exec(text);
    if (!m || +m[2] > 59 || +m[3] > 59) return null;
    return (+(m[1] ?? 0)) * 3600 + +m[2] * 60 + +m[3] + +m[4] / 1000;
  };
  const percent = text => /^\d+(\.\d+)?%$/.test(text) && parseFloat(text) <= 100 ? parseFloat(text) : null;
  const settings = (cue, text) => {
    const data = cues.get(cue);
    for (const setting of text.split(/[ \t\f]+/)) {
      const colon = setting.indexOf(':');
      if (colon <= 0 || colon === setting.length - 1) continue;
      const name = setting.slice(0, colon), value = setting.slice(colon + 1), [first, second] = value.split(',');
      if (name === 'vertical') { if (value === 'rl' || value === 'lr') data.vertical = value; }
      else if (name === 'line') {
        const share = percent(first);
        if (share === null && !/^-?\d+$/.test(first)) continue;
        if (second !== undefined && !oneOf(second, ['start', 'center', 'end'])) continue;
        data.line = share ?? Number(first);
        data.snapToLines = share === null;
        if (second) data.lineAlign = second;
      } else if (name === 'position') {
        const share = percent(first);
        if (share === null || (second !== undefined && !oneOf(second, ['line-left', 'center', 'line-right']))) continue;
        data.position = share;
        if (second) data.positionAlign = second;
      } else if (name === 'size') { const share = percent(value); if (share !== null) data.size = share; }
      else if (name === 'align') { if (oneOf(value, ['start', 'center', 'end', 'left', 'right'])) data.align = value; }
    }
  };
  // The cues of a WebVTT file, or null when it is not one.
  const parse = text => {
    const source = text.replace(/^﻿/, '').replace(/\0/g, '�').replace(/\r\n?/g, '\n');
    if (!/^WEBVTT([ \t\n]|$)/.test(source)) return null;
    const out = [], all = source.split('\n');
    let i = 1;
    while (i < all.length && all[i] !== '' && !all[i].includes('-->')) i++;
    while (i < all.length) {
      if (all[i] === '') { i++; continue; }
      let id = '';
      if (!all[i].includes('-->')) {
        if (/^(NOTE|STYLE|REGION)([ \t]|$)/.test(all[i])) { while (i < all.length && all[i] !== '' && !all[i].includes('-->')) i++; continue; }
        id = all[i++];
        if (i >= all.length || !all[i].includes('-->')) { while (i < all.length && all[i] !== '' && !all[i].includes('-->')) i++; continue; }
      }
      const m = /^[ \t\f]*([\d:.]+)[ \t\f]*-->[ \t\f]*([\d:.]+)(.*)$/.exec(all[i++]);
      const body = [];
      while (i < all.length && all[i] !== '' && !all[i].includes('-->')) body.push(all[i++]);
      const start = m && stamp(m[1]), end = m && stamp(m[2]);
      if (start === null || end === null || !m) continue;
      const cue = new VTTCue(start, end, body.join('\n'));
      cue.id = id;
      settings(cue, m[3]);
      out.push(cue);
    }
    return out;
  };

  const own = element => { if (!(element instanceof HTMLTrackElement)) throw new TypeError('Illegal invocation'); return element; };
  // A <track> touched before it has a parent is looked at again once this script has run.
  const revisit = element => {
    if (element.parentNode || deferred.has(element)) return;
    deferred.add(element);
    queueMicrotask(() => {
      deferred.delete(element);
      if (element.parentNode instanceof HTMLMediaElement) { listFor(element.parentNode); refresh(element.parentNode); }
    });
  };
  // `audioTracks` / `videoTracks`: one object per track, listed by its
  // SourceBuffer and by the media element.
  const avTracks = new WeakMap(), avItems = new WeakMap(), avOwners = new WeakMap();
  let trackId = 0;
  // Ahead of the element's own queued events: a new `src` removes the tracks
  // before it can report an error.
  const soon = (target, type, track) => queueMicrotask(() => fireTrack(target, type, track));
  class AudioTrack { constructor() { illegal(); } }
  class VideoTrack { constructor() { illegal(); } }
  class AudioTrackList extends EventTarget {
    constructor() { illegal(); }
    get length() { return avItems.get(this).items.length; }
    getTrackById(id) { id = String(id); return avItems.get(this).items.find(t => t.id === id) ?? null; }
  }
  class VideoTrackList extends EventTarget {
    constructor() { illegal(); }
    get length() { return avItems.get(this).items.length; }
    get selectedIndex() { return avItems.get(this).items.findIndex(t => avTracks.get(t).on); }
    getTrackById(id) { id = String(id); return avItems.get(this).items.find(t => t.id === id) ?? null; }
  }
  for (const Class of [AudioTrackList, VideoTrackList])
    for (const type of ['change', 'addtrack', 'removetrack']) event(Class.prototype, 'list', type);
  const avList = (owner, kind) => {
    let pair = avOwners.get(owner);
    if (!pair) avOwners.set(owner, pair = {});
    let list = pair[kind];
    if (!list) {
      const object = new EventTarget();
      Object.setPrototypeOf(object, (kind === 'audio' ? AudioTrackList : VideoTrackList).prototype);
      pair[kind] = list = { object, items: [], state: { length: 0 } };
      avItems.set(object, list);
    }
    return list;
  };
  const avChanged = (data, kind) => {
    for (const owner of [data.buffer, data.element]) if (owner) soon(avList(owner, kind).object, 'change');
  };
  const setOn = (data, on) => {
    data.on = on;
    if (data.buffer) setActive(data.buffer, data.type === 'audio', on);
  };
  // A getter from a literal, so that it is named `get …`.
  const readOnly = (name, slot = name) => [Object.getOwnPropertyDescriptor({
    get [name]() { return avTracks.get(this)[slot]; },
  }, name).get, undefined];
  for (const Class of [AudioTrack, VideoTrack])
    attributes(Class, {
      id: readOnly('id'), kind: readOnly('kind'), label: readOnly('label'), language: readOnly('language'),
      sourceBuffer: readOnly('sourceBuffer', 'buffer'),
    });
  attributes(AudioTrack, { enabled: [function () { return avTracks.get(this).on; }, function (value) {
    const data = avTracks.get(this);
    if (data.on === !!value) return;
    setOn(data, !!value);
    avChanged(data, 'audio');
  }] });
  attributes(VideoTrack, { selected: [function () { return avTracks.get(this).on; }, function (value) {
    const data = avTracks.get(this);
    if (data.on === !!value) return;
    const owner = data.element ?? data.buffer;
    if (value && owner) for (const other of avList(owner, 'video').items) {
      const was = avTracks.get(other);
      if (was !== data && was.on) setOn(was, false);
    }
    setOn(data, !!value);
    avChanged(data, 'video');
  }] });
  const addTracks = (buffer, element, audio, video) => {
    for (const [type, language] of [['audio', audio], ['video', video]]) {
      const list = avList(buffer, type);
      if (language === null || list.items.length) continue;
      const track = Object.create((type === 'audio' ? AudioTrack : VideoTrack).prototype);
      const own = buffer === element;
      const shared = !own && element ? avList(element, type) : null;
      const data = { type, id: String(++trackId), kind: 'main', label: '', language,
        buffer: own ? null : buffer, element, on: true };
      avTracks.set(track, data);
      // One video track at a time is selected.
      if (type === 'video' && shared?.items.some(t => avTracks.get(t).on)) setOn(data, false);
      for (const to of [list, shared]) {
        if (!to) continue;
        to.items.push(track);
        fill(to.object, to.items, to.state);
        soon(to.object, 'addtrack', track);
      }
    }
  };
  const removeTracks = buffer => {
    for (const type of ['audio', 'video']) {
      const list = avList(buffer, type);
      for (const track of list.items.splice(0)) {
        const data = avTracks.get(track);
        fill(list.object, list.items, list.state);
        soon(list.object, 'removetrack', track);
        if (data.element && data.element !== buffer) {
          const shared = avList(data.element, type);
          shared.items.splice(shared.items.indexOf(track), 1);
          fill(shared.object, shared.items, shared.state);
          soon(shared.object, 'removetrack', track);
          if (data.on) soon(shared.object, 'change');
        }
        data.buffer = data.element = null;
      }
    }
  };

  const bufferTracks = new WeakMap();
  const bufferTextTracks = buffer => {
    let object = bufferTracks.get(buffer);
    if (!object) {
      bufferTracks.set(buffer, object = new EventTarget());
      Object.setPrototypeOf(object, TextTrackList.prototype);
      media.set(object, object);
      lists.set(object, { state: { length: 0 } });
    }
    return object;
  };

  const reflected = { label: 'label', srclang: 'srclang' };
  return {
    bufferTextTracks,
    AudioTrack, VideoTrack, AudioTrackList, VideoTrackList, addTracks, removeTracks,
    avList: (owner, kind) => avList(owner, kind).object,
    VTTCue, TextTrack, TextTrackList, TextTrackCue, TextTrackCueList, TrackEvent,
    // Children inserted by the running script are listed before the observer reports them.
    list: element => { const list = listFor(element); refresh(element); return list.object; },
    add(element, record) {
      if (!kinds.includes(record.kind)) throw new TypeError('not a text track kind');
      const list = listFor(element);
      const object = track({ kind: record.kind, label: record.label, language: record.language, mode: 'hidden' }, null);
      list.added.push(object);
      refresh(element);
      return object;
    },
    scan() {
      // Markup tracks are selected before the media element reports anything.
      for (const element of document.querySelectorAll('video > track, audio > track')) {
        listFor(element.parentNode);
        honor(element);
      }
    },
    selected(element) {
      elementState(element).selecting = false;
      honor(element);
    },
    get(element, name) {
      own(element);
      if (element.parentNode instanceof HTMLMediaElement) {
        listFor(element.parentNode);
        // Inserted by the running script: its selection is queued from here, not from the observer.
        if (tracks.get(elementTrack(element)).owner !== element.parentNode) refresh(element.parentNode);
      } else revisit(element);
      if (name === 'kind') return kindOf(element);
      if (name === 'default') return element.hasAttribute('default');
      if (name === 'readyState') return elementState(element).readyState;
      if (name === 'track') return elementTrack(element);
      if (name === 'src') {
        const value = element.getAttribute('src');
        if (value === null) return '';
        try { return new URL(value, element.baseURI).href; } catch { return value; }
      }
      return element.getAttribute(reflected[name]) ?? '';
    },
    set(element, name, value) {
      own(element);
      const state = elementState(element);
      if (name === 'default') element.toggleAttribute('default', !!value);
      else {
        const before = element.getAttribute(name);
        element.setAttribute(name, String(value));
        if (name === 'src' && before !== String(value)) forget(state);
      }
      if (element.parentNode instanceof HTMLMediaElement) listFor(element.parentNode); else revisit(element);
    },
  };
})"#;

fn install_text_tracks(vm: &mut Vm, h: &WebHost) {
    macro_rules! globals { ($($name:literal),+) => { $({
        let global = vm.global;
        accessor(vm, global, $name, Some(|cx, _, _| {
            let api = text_track_api(cx)?;
            let class = prop(cx, api, $name)?;
            crate::mse_js::replace_global(cx, $name, class)?;
            Ok(class)
        }), Some(|cx, _, a| crate::mse_js::replace_global(cx, $name, arg(a, 0))));
    })+ }; }
    globals!("VTTCue", "TextTrack", "TextTrackList", "TextTrackCue", "TextTrackCueList", "TrackEvent");
    globals!("AudioTrack", "VideoTrack", "AudioTrackList", "VideoTrackList");

    let media = h.proto(vm, "HTMLMediaElement");
    macro_rules! av_lists { ($(($name:literal, $kind:literal)),+) => { $(
        accessor(vm, media, $name, Some(|cx, t, _| {
            with_host(cx, |vm, h| media_node(vm, h, t).map(|_| ()))?;
            let kind = cx.vm.new_string($kind);
            text_track_call(cx, "avList", &[t, kind])
        }), None);
    )+ }; }
    av_lists!(("audioTracks", "audio"), ("videoTracks", "video"));
    accessor(vm, media, "textTracks", Some(|cx, t, _| {
        with_host(cx, |vm, h| media_node(vm, h, t).map(|_| ()))?;
        text_track_call(cx, "list", &[t])
    }), None);
    method(vm, media, "addTextTrack", 1, |cx, t, a| {
        if a.is_empty() { return Err(cx.vm.type_error("addTextTrack requires 1 argument")); }
        let kind = cx.to_string(a[0])?.to_string();
        let label = if arg(a, 1).is_undefined() { String::new() } else { cx.to_string(a[1])?.to_string() };
        let lang = if arg(a, 2).is_undefined() { String::new() } else { cx.to_string(a[2])?.to_string() };
        let record = with_host(cx, |vm, h| {
            media_node(vm, h, t)?;
            Ok(crate::media_youtube_apis::make_text_track(vm, &kind, &label, &lang))
        })?;
        let mark = cx.root_mark();
        cx.root(record);
        let track = text_track_call(cx, "add", &[t, record]);
        cx.root_reset(mark);
        track
    });

    let track = h.proto(vm, "HTMLTrackElement");
    macro_rules! reflected { ($($name:literal),+) => { $(
        accessor(vm, track, $name, Some(|cx, t, _| {
            let name = cx.vm.new_string($name);
            text_track_call(cx, "get", &[t, name])
        }), Some(|cx, t, a| {
            let name = cx.vm.new_string($name);
            text_track_call(cx, "set", &[t, name, arg(a, 0)])
        }));
    )+ }; }
    reflected!("kind", "src", "srclang", "label", "default");
    macro_rules! read_only { ($($name:literal),+) => { $(
        accessor(vm, track, $name, Some(|cx, t, _| {
            let name = cx.vm.new_string($name);
            text_track_call(cx, "get", &[t, name])
        }), None);
    )+ }; }
    read_only!("readyState", "track");
    let constructor = own(vm, track, "constructor").as_obj().unwrap();
    for (name, value) in [("NONE", 0), ("LOADING", 1), ("LOADED", 2), ("ERROR", 3)] {
        let key = vm.atoms.intern(name);
        for obj in [track, constructor] { vm.define_value(obj, key, JsValue::from_i32(value), PropFlags(PropFlags::ENUMERABLE)); }
    }
}

/// The compiled module, kept for the document's lifetime.
fn text_track_api(cx: &mut JsContext) -> JsResult<JsValue> {
    if let Some(api) = with_host(cx, |_, h| Ok(h.media_playback.text_track_api))? {
        return Ok(JsValue::from_obj(api));
    }
    let factory = crate::cache_js::compile_function(cx, TEXT_TRACKS, "text-tracks")?;
    let fire = cx.vm.new_native_fn("fire", 3, crate::mse_js::managed_fire, false);
    let base = cx.vm.new_native_fn("baseList", 1, |cx, _, a| with_host(cx, |vm, h| {
        let n = media_node(vm, h, arg(a, 0))?;
        Ok(crate::media_youtube_apis::wrap_text_track_list(vm, h, n))
    }), false);
    let set_active = cx.vm.new_native_fn("setActive", 3, |cx, _, a| {
        let (audio, on) = (arg(a, 1) == JsValue::TRUE, arg(a, 2) == JsValue::TRUE);
        with_host(cx, |vm, h| {
            crate::mse_js::set_track_active(vm, h, arg(a, 0), audio, on);
            Ok(JsValue::UNDEFINED)
        })
    }, false);
    let select = cx.vm.new_native_fn("queueSelection", 1, |cx, _, a| with_host(cx, |vm, h| {
        let track = h.node(vm, arg(a, 0), HostClass::Node)?;
        h.media_playback.pending_node_events.push_back((track, TRACK_SELECTION));
        Ok(JsValue::UNDEFINED)
    }), false);
    let api = cx.call(JsValue::from_obj(factory), JsValue::UNDEFINED, &[JsValue::from_obj(fire), JsValue::from_obj(base), JsValue::from_obj(set_active), JsValue::from_obj(select)])?;
    with_host(cx, |_, h| { h.media_playback.text_track_api = api.as_obj(); Ok(()) })?;
    Ok(api)
}

/// Adds and removes the `AudioTrack` / `VideoTrack` objects that media source
/// changes queued.
pub(crate) fn apply_track_ops(cx: &mut JsContext) -> JsResult<()> {
    while let Some(op) = with_host(cx, |_, h| Ok(h.media_playback.pending_track_ops.pop_front()))? {
        let mark = cx.root_mark();
        let result = match op {
            TrackOp::Add { buffer, node, audio, video } => {
                let buffer = JsValue::from_obj(buffer);
                cx.root(buffer);
                let element = match node {
                    Some(node) => with_host(cx, |vm, h| Ok(h.wrap_node(vm, node)))?,
                    None => JsValue::NULL,
                };
                cx.root(element);
                let audio = audio.map_or(JsValue::NULL, |language| cx.vm.new_string(&language));
                cx.root(audio);
                let video = video.map_or(JsValue::NULL, |language| cx.vm.new_string(&language));
                text_track_call(cx, "addTracks", &[buffer, element, audio, video])
            }
            TrackOp::Remove(buffer) => {
                let buffer = JsValue::from_obj(buffer);
                cx.root(buffer);
                text_track_call(cx, "removeTracks", &[buffer])
            }
            TrackOp::Resource { node, tracks } => {
                // The element owns these, so it stands where the `SourceBuffer` would.
                let element = with_host(cx, |vm, h| Ok(h.wrap_node(vm, node)))?;
                cx.root(element);
                match tracks {
                    Some((audio, video)) => {
                        let audio = audio.map_or(JsValue::NULL, |language| cx.vm.new_string(&language));
                        cx.root(audio);
                        let video = video.map_or(JsValue::NULL, |language| cx.vm.new_string(&language));
                        text_track_call(cx, "addTracks", &[element, element, audio, video])
                    }
                    None => text_track_call(cx, "removeTracks", &[element]),
                }
            }
        };
        cx.root_reset(mark);
        result?;
    }
    Ok(())
}

pub(crate) fn text_track_call(cx: &mut JsContext, name: &str, args: &[JsValue]) -> JsResult<JsValue> {
    let api = text_track_api(cx)?;
    let function = prop(cx, api, name)?;
    cx.call(function, api, args)
}
