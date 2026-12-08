//! W3C `MediaStream` and `MediaStreamTrack` abstractions with drop-oldest 1-slot
//! `LatestFrameSlot` backpressure and guaranteed RAII hardware capture teardown.

use crate::transceiver::SenderBinding;
use makepad_web_types::{
    media::VideoFrameSurface,
    rtc::{
        AudioCaptureHandle, CapturedAudioChunk, LiveAudioOutputSink, VideoCaptureHandle,
        VideoCaptureParams,
    },
};
use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
        Arc, Mutex,
    },
};

const MAX_BUFFERED_AUDIO_CHUNKS: usize = 32;

static NEXT_TRACK_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_STREAM_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TrackId(pub u64);

impl TrackId {
    pub fn next() -> Self {
        Self(NEXT_TRACK_ID.fetch_add(1, Ordering::Relaxed))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TrackKind {
    Audio,
    Video,
}

impl TrackKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Audio => "audio",
            Self::Video => "video",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrackReadyState {
    Live,
    Ended,
}

impl TrackReadyState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Live => "live",
            Self::Ended => "ended",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TrackSettings {
    pub device_id: String,
    pub group_id: String,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub frame_rate: Option<u32>,
    pub sample_rate: Option<u32>,
    pub channel_count: Option<u8>,
    pub echo_cancellation: Option<bool>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TrackCapabilities {
    pub device_id: String,
    pub group_id: String,
    pub min_width: u32,
    pub max_width: u32,
    pub min_height: u32,
    pub max_height: u32,
    pub max_fps: u32,
    pub sample_rate: u32,
    pub channel_count: u8,
    pub echo_cancellation: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TrackConstraints {
    pub device_id: Option<String>,
    pub ideal_width: Option<u32>,
    pub ideal_height: Option<u32>,
    pub ideal_fps: Option<u32>,
    pub echo_cancellation: Option<bool>,
}

/// Drop-oldest 1-slot video frame handoff. Overwriting frame N with frame N+1 drops
/// frame N's `FrameLease` immediately so its CPU/GPU backing recycles with zero lag buildup.
pub struct LatestFrameSlot {
    seq: AtomicU64,
    slot: Mutex<Option<(u64, VideoFrameSurface)>>,
}

impl Default for LatestFrameSlot {
    fn default() -> Self {
        Self {
            seq: AtomicU64::new(0),
            slot: Mutex::new(None),
        }
    }
}

impl LatestFrameSlot {
    pub fn publish(&self, surface: VideoFrameSurface) -> u64 {
        let seq = self.seq.fetch_add(1, Ordering::AcqRel) + 1;
        let mut guard = self.slot.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some((seq, surface));
        seq
    }

    pub fn seq(&self) -> u64 {
        self.seq.load(Ordering::Acquire)
    }

    /// Clones the latest `VideoFrameSurface` cheaply (`Arc` bytes / `FrameLease` refcount).
    pub fn latest(&self) -> Option<(u64, VideoFrameSurface)> {
        self.slot.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn clear(&self) {
        *self.slot.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

/// Shared backing source for a local camera or remote WebRTC video track.
/// Guaranteed RAII teardown: calls `capture.stop()` when `stop()` is invoked OR when dropped.
pub struct LiveVideoTrackSource {
    sender: Option<SenderBinding>,
    frame_slot: LatestFrameSlot,
    capture: Mutex<Option<Box<dyn VideoCaptureHandle>>>,
    stopped: AtomicBool,
    muted: AtomicBool,
    live_clones: AtomicU32,
    settings: Mutex<TrackSettings>,
    capabilities: TrackCapabilities,
}

impl LiveVideoTrackSource {
    pub fn new_remote(width: u32, height: u32, fps: u32) -> Arc<Self> {
        Self::with_sender(width, height, fps, None)
    }

    pub(crate) fn with_sender(width: u32, height: u32, fps: u32, sender: Option<SenderBinding>) -> Arc<Self> {
        Arc::new(Self {
            frame_slot: LatestFrameSlot::default(),
            sender,
            capture: Mutex::new(None),
            stopped: AtomicBool::new(false),
            muted: AtomicBool::new(false),
            live_clones: AtomicU32::new(1),
            settings: Mutex::new(TrackSettings {
                width: Some(width),
                height: Some(height),
                frame_rate: Some(fps),
                ..Default::default()
            }),
            capabilities: TrackCapabilities {
                max_width: width,
                max_height: height,
                max_fps: fps,
                ..Default::default()
            },
        })
    }

    pub fn new_capture(
        handle: Box<dyn VideoCaptureHandle>,
        device_id: String,
        group_id: String,
        capabilities: TrackCapabilities,
    ) -> Arc<Self> {
        let (w, h, fps) = handle.actual_settings();
        Arc::new(Self {
            frame_slot: LatestFrameSlot::default(),
            sender: None,
            capture: Mutex::new(Some(handle)),
            stopped: AtomicBool::new(false),
            muted: AtomicBool::new(false),
            live_clones: AtomicU32::new(1),
            settings: Mutex::new(TrackSettings {
                device_id,
                group_id,
                width: Some(w),
                height: Some(h),
                frame_rate: Some(fps),
                ..Default::default()
            }),
            capabilities,
        })
    }

    pub fn push_frame(&self, surface: VideoFrameSurface) -> Option<u64> {
        if self.stopped.load(Ordering::Acquire) {
            return None;
        }
        {
            let mut s = self.settings.lock().unwrap_or_else(|e| e.into_inner());
            s.width = Some(surface.width);
            s.height = Some(surface.height);
        }
        Some(self.frame_slot.publish(surface))
    }

    /// Polls the underlying hardware `VideoCaptureHandle` (if any) and publishes its latest frame.
    pub fn poll_capture(&self) -> Option<u64> {
        if self.stopped.load(Ordering::Acquire) {
            return None;
        }
        if let Some(binding) = &self.sender {
            let frame = binding.next_video_frame(self);
            return frame.and_then(|frame| self.push_frame(frame));
        }
        let captured = {
            let guard = self.capture.lock().unwrap_or_else(|e| e.into_inner());
            guard.as_ref().and_then(|h| h.poll_latest_frame())
        };
        captured.and_then(|frame| self.push_frame(frame.surface))
    }

    pub(crate) fn clear_frame(&self) {
        self.frame_slot.clear();
    }

    pub fn frame_seq(&self) -> u64 {
        self.frame_slot.seq()
    }

    pub fn latest_frame(&self) -> Option<(u64, VideoFrameSurface)> {
        self.frame_slot.latest()
    }

    pub fn settings(&self) -> TrackSettings {
        self.settings.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn capabilities(&self) -> TrackCapabilities {
        self.capabilities.clone()
    }

    pub fn apply_constraints(&self, params: &VideoCaptureParams) -> Result<TrackSettings, String> {
        let guard = self.capture.lock().unwrap_or_else(|e| e.into_inner());
        let Some(handle) = guard.as_ref() else {
            return Ok(self.settings());
        };
        let (w, h, fps) = handle.apply_constraints(params)?;
        let mut s = self.settings.lock().unwrap_or_else(|e| e.into_inner());
        s.width = Some(w);
        s.height = Some(h);
        s.frame_rate = Some(fps);
        Ok(s.clone())
    }

    pub fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Release);
    }

    pub fn is_muted(&self) -> bool {
        self.muted.load(Ordering::Acquire)
    }

    pub fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    /// Immediately stops hardware capture and releases the OS handle. Idempotent.
    pub fn force_stop(&self) {
        self.stopped.store(true, Ordering::Release);
        if let Some(handle) = self.capture.lock().unwrap_or_else(|e| e.into_inner()).take() {
            handle.stop();
        }
        self.frame_slot.clear();
    }

    fn inc_clone(&self) {
        self.live_clones.fetch_add(1, Ordering::AcqRel);
    }

    fn dec_clone(&self) {
        if self.live_clones.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.force_stop();
        }
    }
}

impl Drop for LiveVideoTrackSource {
    fn drop(&mut self) {
        self.force_stop();
    }
}

/// Shared backing source for a local microphone or remote WebRTC audio track.
/// Guaranteed RAII teardown: calls `capture.stop()` when `stop()` is invoked OR when dropped.
pub struct LiveAudioTrackSource {
    sender: Option<SenderBinding>,
    chunks: Mutex<VecDeque<CapturedAudioChunk>>,
    capture: Mutex<Option<Box<dyn AudioCaptureHandle>>>,
    output_sink: Mutex<Option<Box<dyn LiveAudioOutputSink>>>,
    stopped: AtomicBool,
    muted: AtomicBool,
    live_clones: AtomicU32,
    settings: Mutex<TrackSettings>,
    capabilities: TrackCapabilities,
}

impl LiveAudioTrackSource {
    pub fn new_remote(sample_rate: u32, channels: u8) -> Arc<Self> {
        Self::with_sender(sample_rate, channels, None)
    }

    pub(crate) fn with_sender(sample_rate: u32, channels: u8, sender: Option<SenderBinding>) -> Arc<Self> {
        Arc::new(Self {
            chunks: Mutex::new(VecDeque::with_capacity(MAX_BUFFERED_AUDIO_CHUNKS)),
            sender,
            capture: Mutex::new(None),
            output_sink: Mutex::new(None),
            stopped: AtomicBool::new(false),
            muted: AtomicBool::new(false),
            live_clones: AtomicU32::new(1),
            settings: Mutex::new(TrackSettings {
                sample_rate: Some(sample_rate),
                channel_count: Some(channels),
                ..Default::default()
            }),
            capabilities: TrackCapabilities {
                sample_rate,
                channel_count: channels,
                ..Default::default()
            },
        })
    }

    pub fn new_capture(
        handle: Box<dyn AudioCaptureHandle>,
        device_id: String,
        group_id: String,
        capabilities: TrackCapabilities,
    ) -> Arc<Self> {
        let (rate, ch, aec) = handle.actual_settings();
        Arc::new(Self {
            chunks: Mutex::new(VecDeque::with_capacity(MAX_BUFFERED_AUDIO_CHUNKS)),
            sender: None,
            capture: Mutex::new(Some(handle)),
            output_sink: Mutex::new(None),
            stopped: AtomicBool::new(false),
            muted: AtomicBool::new(false),
            live_clones: AtomicU32::new(1),
            settings: Mutex::new(TrackSettings {
                device_id,
                group_id,
                sample_rate: Some(rate),
                channel_count: Some(ch),
                echo_cancellation: Some(aec),
                ..Default::default()
            }),
            capabilities,
        })
    }

    pub fn attach_output_sink(&self, sink: Option<Box<dyn LiveAudioOutputSink>>) {
        *self.output_sink.lock().unwrap_or_else(|e| e.into_inner()) = sink;
    }

    pub fn push_chunk(&self, chunk: CapturedAudioChunk) {
        if self.stopped.load(Ordering::Acquire) {
            return;
        }
        // Forward directly to attached live playback sink (upmixing mono -> stereo if needed).
        if let Some(sink) = self.output_sink.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            if chunk.channels == 2 {
                sink.push_pcm_48k_stereo(&chunk.samples);
            } else {
                let mut stereo = Vec::with_capacity(chunk.samples.len() * 2);
                for &s in &chunk.samples {
                    stereo.push(s);
                    stereo.push(s);
                }
                sink.push_pcm_48k_stereo(&stereo);
            }
        }
        let mut q = self.chunks.lock().unwrap_or_else(|e| e.into_inner());
        while q.len() >= MAX_BUFFERED_AUDIO_CHUNKS {
            q.pop_front();
        }
        q.push_back(chunk);
    }

    pub fn poll_capture(&self) {
        if self.stopped.load(Ordering::Acquire) {
            return;
        }
        let mut drained = Vec::new();
        {
            let guard = self.capture.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(handle) = guard.as_ref() {
                handle.drain_chunks(&mut drained);
            }
        }
        for c in drained {
            self.push_chunk(c);
        }
    }

    pub fn drain_chunks(&self, out: &mut Vec<CapturedAudioChunk>) {
        if let Some(binding) = &self.sender {
            binding.drain_audio(self, out);
            return;
        }
        self.poll_capture();
        let mut q = self.chunks.lock().unwrap_or_else(|e| e.into_inner());
        out.extend(q.drain(..));
    }

    pub fn settings(&self) -> TrackSettings {
        self.settings.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn capabilities(&self) -> TrackCapabilities {
        self.capabilities.clone()
    }

    pub fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Release);
    }

    pub fn is_muted(&self) -> bool {
        self.muted.load(Ordering::Acquire)
    }

    pub fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    /// Immediately stops hardware mic capture and releases the OS handle. Idempotent.
    pub fn force_stop(&self) {
        self.stopped.store(true, Ordering::Release);
        if let Some(handle) = self.capture.lock().unwrap_or_else(|e| e.into_inner()).take() {
            handle.stop();
        }
        *self.output_sink.lock().unwrap_or_else(|e| e.into_inner()) = None;
        self.chunks.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    fn inc_clone(&self) {
        self.live_clones.fetch_add(1, Ordering::AcqRel);
    }

    fn dec_clone(&self) {
        if self.live_clones.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.force_stop();
        }
    }
}

impl Drop for LiveAudioTrackSource {
    fn drop(&mut self) {
        self.force_stop();
    }
}

#[derive(Clone)]
pub enum TrackSource {
    Video(Arc<LiveVideoTrackSource>),
    Audio(Arc<LiveAudioTrackSource>),
}

/// W3C `MediaStreamTrack` handle. Stopping a track decrements the source's live clone count
/// so OS hardware stops immediately once no live track references remain.
pub struct MediaStreamTrack {
    id: TrackId,
    label: String,
    source: TrackSource,
    enabled: Arc<AtomicBool>,
    ended: Arc<AtomicBool>,
    constraints: TrackConstraints,
}

impl MediaStreamTrack {
    pub(crate) fn captured_video(label: &str, handle: Box<dyn VideoCaptureHandle>) -> Arc<Self> {
        let src = LiveVideoTrackSource::new_capture(handle, String::new(), String::new(), Default::default());
        Arc::new(Self::new_video(label.into(), src))
    }

    pub(crate) fn captured_audio(label: &str, handle: Box<dyn AudioCaptureHandle>) -> Arc<Self> {
        let src = LiveAudioTrackSource::new_capture(handle, String::new(), String::new(), Default::default());
        Arc::new(Self::new_audio(label.into(), src))
    }

    pub fn new_video(label: String, source: Arc<LiveVideoTrackSource>) -> Self {
        Self {
            id: TrackId::next(),
            label,
            source: TrackSource::Video(source),
            enabled: Arc::new(AtomicBool::new(true)),
            ended: Arc::new(AtomicBool::new(false)),
            constraints: TrackConstraints::default(),
        }
    }

    pub fn new_audio(label: String, source: Arc<LiveAudioTrackSource>) -> Self {
        Self {
            id: TrackId::next(),
            label,
            source: TrackSource::Audio(source),
            enabled: Arc::new(AtomicBool::new(true)),
            ended: Arc::new(AtomicBool::new(false)),
            constraints: TrackConstraints::default(),
        }
    }

    pub fn id(&self) -> TrackId {
        self.id
    }

    pub fn id_string(&self) -> String {
        format!("track-{}", self.id.0)
    }

    pub fn kind(&self) -> TrackKind {
        match &self.source {
            TrackSource::Video(_) => TrackKind::Video,
            TrackSource::Audio(_) => TrackKind::Audio,
        }
    }

    pub fn label(&self) -> &str {
        &self.label
    }

    pub fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Acquire)
    }

    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Release);
    }

    pub fn muted(&self) -> bool {
        match &self.source {
            TrackSource::Video(v) => v.is_muted(),
            TrackSource::Audio(a) => a.is_muted(),
        }
    }

    pub fn ready_state(&self) -> TrackReadyState {
        let src_stopped = match &self.source {
            TrackSource::Video(v) => v.is_stopped(),
            TrackSource::Audio(a) => a.is_stopped(),
        };
        if src_stopped || self.ended.load(Ordering::Acquire) {
            TrackReadyState::Ended
        } else {
            TrackReadyState::Live
        }
    }

    pub fn settings(&self) -> TrackSettings {
        match &self.source {
            TrackSource::Video(v) => v.settings(),
            TrackSource::Audio(a) => a.settings(),
        }
    }

    pub fn capabilities(&self) -> TrackCapabilities {
        match &self.source {
            TrackSource::Video(v) => v.capabilities(),
            TrackSource::Audio(a) => a.capabilities(),
        }
    }

    pub fn constraints(&self) -> &TrackConstraints {
        &self.constraints
    }

    pub fn video_source(&self) -> Option<Arc<LiveVideoTrackSource>> {
        match &self.source {
            TrackSource::Video(v) => Some(Arc::clone(v)),
            TrackSource::Audio(_) => None,
        }
    }

    pub fn audio_source(&self) -> Option<Arc<LiveAudioTrackSource>> {
        match &self.source {
            TrackSource::Audio(a) => Some(Arc::clone(a)),
            TrackSource::Video(_) => None,
        }
    }

    /// Stops this track instance. When the last live clone stops, the underlying hardware handle stops.
    pub fn stop(&self) {
        if !self.ended.swap(true, Ordering::AcqRel) {
            match &self.source {
                TrackSource::Video(v) => v.dec_clone(),
                TrackSource::Audio(a) => a.dec_clone(),
            }
        }
    }

    /// Force-revokes the underlying source immediately (used by browser `[Stop & Revoke]` / teardown).
    pub fn revoke_source(&self) {
        self.ended.store(true, Ordering::Release);
        match &self.source {
            TrackSource::Video(v) => v.force_stop(),
            TrackSource::Audio(a) => a.force_stop(),
        }
    }

    /// W3C `track.clone()` — creates an independent track ID sharing the underlying source.
    pub fn clone_track(&self) -> Self {
        let is_live = self.ready_state() == TrackReadyState::Live;
        if is_live {
            match &self.source {
                TrackSource::Video(v) => v.inc_clone(),
                TrackSource::Audio(a) => a.inc_clone(),
            }
        }
        Self {
            id: TrackId::next(),
            label: self.label.clone(),
            source: self.source.clone(),
            enabled: Arc::new(AtomicBool::new(self.enabled())),
            ended: Arc::new(AtomicBool::new(!is_live)),
            constraints: self.constraints.clone(),
        }
    }
}

impl Drop for MediaStreamTrack {
    fn drop(&mut self) {
        self.stop();
    }
}

/// W3C `MediaStream` container of audio and video `MediaStreamTrack`s.
pub struct MediaStream {
    id: String,
    tracks: Vec<Arc<MediaStreamTrack>>,
}

impl MediaStream {
    pub fn new() -> Self {
        let n = NEXT_STREAM_ID.fetch_add(1, Ordering::Relaxed);
        Self {
            id: format!("stream-{n}"),
            tracks: Vec::new(),
        }
    }

    pub fn with_id(id: String) -> Self {
        Self { id, tracks: Vec::new() }
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn active(&self) -> bool {
        self.tracks.iter().any(|t| t.ready_state() == TrackReadyState::Live)
    }

    pub fn add_track(&mut self, track: Arc<MediaStreamTrack>) {
        if !self.tracks.iter().any(|t| t.id() == track.id()) {
            self.tracks.push(track);
        }
    }

    pub fn remove_track(&mut self, id: TrackId) -> bool {
        let before = self.tracks.len();
        self.tracks.retain(|t| t.id() != id);
        self.tracks.len() != before
    }

    pub fn tracks(&self) -> &[Arc<MediaStreamTrack>] {
        &self.tracks
    }

    pub fn audio_tracks(&self) -> Vec<Arc<MediaStreamTrack>> {
        self.tracks.iter().filter(|t| t.kind() == TrackKind::Audio).cloned().collect()
    }

    pub fn video_tracks(&self) -> Vec<Arc<MediaStreamTrack>> {
        self.tracks.iter().filter(|t| t.kind() == TrackKind::Video).cloned().collect()
    }

    pub fn track_by_id(&self, id: TrackId) -> Option<Arc<MediaStreamTrack>> {
        self.tracks.iter().find(|t| t.id() == id).cloned()
    }
}

impl Default for MediaStream {
    fn default() -> Self {
        Self::new()
    }
}
