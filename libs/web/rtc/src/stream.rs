//! W3C `MediaStream` and `MediaStreamTrack` abstractions with drop-oldest 1-slot
//! `LatestFrameSlot` backpressure and guaranteed RAII hardware capture teardown.
//!
//! A source is shared by the page, its players and every connection that sends it. None of them
//! takes a lock: whoever finds a slot in use looks again on its next poll.

use makepad_lock_free::Slot;
use makepad_web_types::{
    media::VideoFrameSurface,
    rtc::{
        AudioCaptureHandle, CapturedAudioChunk, LiveAudioOutputSink, VideoCaptureHandle,
        VideoCaptureParams,
    },
};
use std::sync::{
    atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering},
    Arc,
};

const MAX_BUFFERED_AUDIO_CHUNKS: usize = 32;

static NEXT_TRACK_ID: AtomicU64 = AtomicU64::new(1);

/// A random RFC 9562 version 4 UUID, the form browsers give stream, track and sender ids.
pub(crate) fn uuid_v4() -> String {
    let mut b = [0u8; 16];
    let _ = makepad_network::os_random(&mut b);
    let v = u128::from_be_bytes(b) & !(0xf << 76 | 0x3 << 62) | 0x4 << 76 | 0x2 << 62;
    let s = format!("{v:032x}");
    format!("{}-{}-{}-{}-{}", &s[..8], &s[8..12], &s[12..16], &s[16..20], &s[20..])
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TrackId(pub u64);

impl TrackId {
    pub fn next() -> Self {
        Self(NEXT_TRACK_ID.fetch_add(1, Ordering::Relaxed))
    }
}

rtc_enum! {
    #[derive(Hash)]
    TrackKind {
        Audio => "audio",
        Video => "video",
    }
}

rtc_enum! {
    TrackReadyState {
        Live => "live",
        Ended => "ended",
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
#[derive(Default)]
pub struct LatestFrameSlot {
    seq: AtomicU64,
    slot: Slot<(u64, VideoFrameSurface)>,
}

impl LatestFrameSlot {
    pub fn publish(&self, surface: VideoFrameSurface) -> u64 {
        let seq = self.seq.fetch_add(1, Ordering::AcqRel) + 1;
        drop(self.slot.replace(Some((seq, surface))));
        seq
    }

    pub fn seq(&self) -> u64 {
        self.seq.load(Ordering::Acquire)
    }

    /// Clones the latest `VideoFrameSurface` cheaply (`Arc` bytes / `FrameLease` refcount).
    /// `None` also while it changes hands: a poll that saw a new `seq` finds it the next time.
    pub fn latest(&self) -> Option<(u64, VideoFrameSurface)> {
        self.slot.with(|latest| latest.clone())
    }

    pub fn clear(&self) {
        drop(self.slot.replace(None));
    }
}

/// The last chunks of an audio source, numbered, for readers that each go at their own pace. One
/// that falls behind misses the oldest.
#[derive(Default)]
struct ChunkRing {
    /// The number the next chunk gets.
    next: AtomicU64,
    slots: [Slot<(u64, CapturedAudioChunk)>; MAX_BUFFERED_AUDIO_CHUNKS],
}

impl ChunkRing {
    fn slot(&self, n: u64) -> &Slot<(u64, CapturedAudioChunk)> { &self.slots[(n % self.slots.len() as u64) as usize] }

    fn push(&self, chunk: CapturedAudioChunk) {
        let n = self.next.fetch_add(1, Ordering::AcqRel);
        let slot = self.slot(n);
        if slot.with(|(found, _)| *found > n).unwrap_or(false) {
            return;
        }
        drop(slot.replace(Some((n, chunk))));
    }

    /// Clones the chunks from number `at` on, and returns the number to go on from.
    fn read(&self, at: u64, out: &mut Vec<CapturedAudioChunk>) -> u64 {
        let end = self.next.load(Ordering::Acquire);
        for n in at.max(end.saturating_sub(self.slots.len() as u64))..end {
            // A chunk still being written, or read by someone else, is there on the next poll.
            let Some((found, chunk)) = self.slot(n).with(|(found, chunk)| (*found, (*found == n).then(|| chunk.clone()))) else { return n };
            if found < n { return n; }
            out.extend(chunk);
        }
        end.max(at)
    }

    fn clear(&self) { for slot in &self.slots { drop(slot.replace(None)); } }
}

/// Whether a source is muted. A remote one stays so until the media its peer announced arrives.
#[derive(Default)]
struct Mute(AtomicU8);

impl Mute {
    const OFF: u8 = 0;
    const ON: u8 = 1;
    const UNTIL_MEDIA: u8 = 2;

    fn set(&self, muted: bool) { self.0.store(if muted { Self::ON } else { Self::OFF }, Ordering::Release); }
    fn get(&self) -> bool { self.0.load(Ordering::Acquire) != Self::OFF }

    fn expect_media(&self, expected: bool) {
        if !expected { return self.set(true); }
        let _ = self.0.compare_exchange(Self::ON, Self::UNTIL_MEDIA, Ordering::AcqRel, Ordering::Acquire);
    }

    fn awaits_media(&self) -> bool { self.0.load(Ordering::Acquire) == Self::UNTIL_MEDIA }

    fn media_arrived(&self) {
        let _ = self.0.compare_exchange(Self::UNTIL_MEDIA, Self::OFF, Ordering::AcqRel, Ordering::Acquire);
    }

    fn media_ended(&self) {
        let _ = self.0.compare_exchange(Self::OFF, Self::UNTIL_MEDIA, Ordering::AcqRel, Ordering::Acquire);
    }
}

// A track has its own enabled/ended flags. The mute state and the lifetime
// of the capture belong to the source shared by all its clones.
struct SourceState {
    stopped: AtomicBool,
    muted: Mute,
    live_clones: AtomicU32,
    capabilities: TrackCapabilities,
}

impl SourceState {
    fn new(capabilities: TrackCapabilities) -> Self {
        Self {
            stopped: AtomicBool::new(false),
            muted: Mute::default(),
            live_clones: AtomicU32::new(1),
            capabilities,
        }
    }

    fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    fn live_tracks(&self) -> u32 {
        if self.is_stopped() { 0 } else { self.live_clones.load(Ordering::Acquire) }
    }
}

// Both handle types stop in the same order. Only the media to release differs.
macro_rules! source_lifecycle {
    ($source:ident, |$this:ident| $clear:block) => {
        impl $source {
            pub fn capabilities(&self) -> TrackCapabilities {
                self.state.capabilities.clone()
            }

            pub fn set_muted(&self, muted: bool) {
                self.state.muted.set(muted);
            }

            /// Media of the peer came in.
            pub(crate) fn awaits_media(&self) -> bool { self.state.muted.awaits_media() }
            pub(crate) fn media_arrived(&self) { self.state.muted.media_arrived(); }
            pub(crate) fn media_ended(&self) { self.state.muted.media_ended(); }

            pub fn is_muted(&self) -> bool {
                self.state.muted.get()
            }

            pub fn is_stopped(&self) -> bool {
                self.state.is_stopped()
            }

            /// Immediately stops hardware capture and releases the OS handle. Idempotent.
            pub fn force_stop(&self) {
                let stopped = self.state.stopped.swap(true, Ordering::AcqRel);
                if let (false, Some(handle)) = (stopped, &self.capture) {
                    handle.stop();
                }
                let $this = self;
                $clear
            }

            /// How many live tracks share this source; none once it has stopped.
            pub fn live_tracks(&self) -> u32 {
                self.state.live_tracks()
            }
        }

        impl Drop for $source {
            fn drop(&mut self) {
                self.force_stop();
            }
        }
    };
}

/// Shared backing source for a local camera or remote WebRTC video track.
/// Guaranteed RAII teardown: calls `capture.stop()` when `stop()` is invoked OR when dropped.
pub struct LiveVideoTrackSource {
    frame_slot: LatestFrameSlot,
    capture: Option<Box<dyn VideoCaptureHandle>>,
    state: SourceState,
    device_id: String,
    group_id: String,
    width: AtomicU32,
    height: AtomicU32,
    frame_rate: AtomicU32,
}

impl LiveVideoTrackSource {
    pub fn new_remote(width: u32, height: u32, fps: u32) -> Arc<Self> {
        let capabilities = TrackCapabilities { max_width: width, max_height: height, max_fps: fps, ..Default::default() };
        Self::new((width, height, fps), None, String::new(), String::new(), capabilities)
    }

    pub fn new_capture(
        handle: Box<dyn VideoCaptureHandle>,
        device_id: String,
        group_id: String,
        capabilities: TrackCapabilities,
    ) -> Arc<Self> {
        Self::new(handle.actual_settings(), Some(handle), device_id, group_id, capabilities)
    }

    fn new(
        (width, height, fps): (u32, u32, u32),
        capture: Option<Box<dyn VideoCaptureHandle>>,
        device_id: String,
        group_id: String,
        capabilities: TrackCapabilities,
    ) -> Arc<Self> {
        Arc::new(Self {
            frame_slot: LatestFrameSlot::default(),
            capture,
            state: SourceState::new(capabilities),
            device_id, group_id,
            width: AtomicU32::new(width), height: AtomicU32::new(height), frame_rate: AtomicU32::new(fps),
        })
    }

    pub fn push_frame(&self, surface: VideoFrameSurface) -> Option<u64> {
        if self.is_stopped() {
            return None;
        }
        self.width.store(surface.width, Ordering::Release);
        self.height.store(surface.height, Ordering::Release);
        let seq = self.frame_slot.publish(surface);
        if self.is_stopped() {
            self.frame_slot.clear();
            return None;
        }
        Some(seq)
    }

    /// Polls the underlying hardware `VideoCaptureHandle` (if any) and publishes its latest frame.
    pub fn poll_capture(&self) -> Option<u64> {
        if self.is_stopped() {
            return None;
        }
        self.push_frame(self.capture.as_ref()?.poll_latest_frame()?.surface)
    }

    pub fn frame_seq(&self) -> u64 {
        self.frame_slot.seq()
    }

    pub fn latest_frame(&self) -> Option<(u64, VideoFrameSurface)> {
        self.frame_slot.latest()
    }

    /// Check the published number before taking the slot, then the number on
    /// the frame itself in case a new publication is still in progress.
    pub(crate) fn latest_after(&self, seen: &mut u64) -> Option<VideoFrameSurface> {
        if self.frame_seq() == *seen { return None; }
        let (seq, picture) = self.latest_frame()?;
        if seq == *seen { return None; }
        *seen = seq;
        Some(picture)
    }

    pub fn settings(&self) -> TrackSettings {
        TrackSettings {
            device_id: self.device_id.clone(),
            group_id: self.group_id.clone(),
            width: Some(self.width.load(Ordering::Acquire)),
            height: Some(self.height.load(Ordering::Acquire)),
            frame_rate: Some(self.frame_rate.load(Ordering::Acquire)),
            ..Default::default()
        }
    }

    pub fn apply_constraints(&self, params: &VideoCaptureParams) -> Result<TrackSettings, String> {
        if let Some(handle) = self.capture.as_ref().filter(|_| !self.is_stopped()) {
            let (w, h, fps) = handle.apply_constraints(params)?;
            self.width.store(w, Ordering::Release);
            self.height.store(h, Ordering::Release);
            self.frame_rate.store(fps, Ordering::Release);
        }
        Ok(self.settings())
    }
}

source_lifecycle!(LiveVideoTrackSource, |source| {
    source.frame_slot.clear();
});

/// Shared backing source for a local microphone or remote WebRTC audio track.
/// Guaranteed RAII teardown: calls `capture.stop()` when `stop()` is invoked OR when dropped.
pub struct LiveAudioTrackSource {
    chunks: ChunkRing,
    /// How far `drain_chunks` has read.
    drained: AtomicU64,
    capture: Option<Box<dyn AudioCaptureHandle>>,
    polling_capture: AtomicBool,
    output_sink: Slot<Box<dyn LiveAudioOutputSink>>,
    state: SourceState,
    settings: TrackSettings,
    /// Of the newest sound.
    channels: AtomicU8,
}

impl LiveAudioTrackSource {
    pub fn new_remote(sample_rate: u32, channels: u8) -> Arc<Self> {
        let settings = TrackSettings { sample_rate: Some(sample_rate), channel_count: Some(channels), ..Default::default() };
        Self::new(None, settings, TrackCapabilities { sample_rate, channel_count: channels, ..Default::default() })
    }

    pub fn new_capture(
        handle: Box<dyn AudioCaptureHandle>,
        device_id: String,
        group_id: String,
        capabilities: TrackCapabilities,
    ) -> Arc<Self> {
        let (rate, ch, aec) = handle.actual_settings();
        let settings = TrackSettings {
            device_id, group_id, sample_rate: Some(rate), channel_count: Some(ch), echo_cancellation: Some(aec),
            ..Default::default()
        };
        Self::new(Some(handle), settings, capabilities)
    }

    fn new(capture: Option<Box<dyn AudioCaptureHandle>>, settings: TrackSettings, capabilities: TrackCapabilities) -> Arc<Self> {
        Arc::new(Self {
            chunks: ChunkRing::default(),
            drained: AtomicU64::new(0),
            capture,
            polling_capture: AtomicBool::new(false),
            output_sink: Slot::default(),
            state: SourceState::new(capabilities),
            channels: AtomicU8::new(settings.channel_count.unwrap_or(1)),
            settings,
        })
    }

    pub fn attach_output_sink(&self, sink: Option<Box<dyn LiveAudioOutputSink>>) {
        drop(self.output_sink.replace(sink));
    }

    pub fn push_chunk(&self, chunk: CapturedAudioChunk) {
        if self.is_stopped() {
            return;
        }
        // Forward directly to attached live playback sink (upmixing mono -> stereo if needed).
        self.output_sink.with(|sink| {
            if chunk.channels == 2 {
                sink.push_pcm_48k_stereo(&chunk.samples);
            } else {
                let stereo: Vec<f32> = chunk.samples.iter().flat_map(|s| [*s, *s]).collect();
                sink.push_pcm_48k_stereo(&stereo);
            }
        });
        self.channels.store(chunk.channels, Ordering::Release);
        self.chunks.push(chunk);
        if self.is_stopped() {
            self.chunks.clear();
        }
    }

    pub fn poll_capture(&self) {
        let Some(handle) = self.capture.as_ref().filter(|_| !self.is_stopped()) else { return };
        if self.polling_capture.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire).is_err() {
            return;
        }
        struct Reset<'a>(&'a AtomicBool);
        impl Drop for Reset<'_> {
            fn drop(&mut self) { self.0.store(false, Ordering::Release); }
        }
        let _guard = Reset(&self.polling_capture);
        let mut captured = Vec::new();
        handle.drain_chunks(&mut captured);
        for c in captured {
            self.push_chunk(c);
        }
    }

    /// Takes the chunks since the last call. That is for one consumer; others `read_chunks`.
    pub fn drain_chunks(&self, out: &mut Vec<CapturedAudioChunk>) {
        let mut at = self.drained.load(Ordering::Acquire);
        self.read_chunks(&mut at, out);
        self.drained.store(at, Ordering::Release);
    }

    /// Clones the chunks since `at`, which the caller keeps, and moves it on. Every connection that
    /// sends a microphone hears all of it this way.
    pub fn read_chunks(&self, at: &mut u64, out: &mut Vec<CapturedAudioChunk>) {
        self.poll_capture();
        *at = self.chunks.read(*at, out);
    }

    pub fn settings(&self) -> TrackSettings {
        TrackSettings { channel_count: Some(self.channels.load(Ordering::Acquire)), ..self.settings.clone() }
    }
}

source_lifecycle!(LiveAudioTrackSource, |source| {
    source.attach_output_sink(None);
    source.chunks.clear();
});

#[derive(Clone)]
pub enum TrackSource {
    Video(Arc<LiveVideoTrackSource>),
    Audio(Arc<LiveAudioTrackSource>),
}

impl TrackSource {
    pub fn kind(&self) -> TrackKind {
        match self {
            Self::Video(_) => TrackKind::Video,
            Self::Audio(_) => TrackKind::Audio,
        }
    }

    fn state(&self) -> &SourceState {
        match self {
            Self::Video(v) => &v.state,
            Self::Audio(a) => &a.state,
        }
    }

    pub fn is_stopped(&self) -> bool {
        self.state().is_stopped()
    }

    /// How many live tracks share this source; none once it has stopped.
    pub fn live_tracks(&self) -> u32 {
        self.state().live_tracks()
    }

    /// Stops the source at once, and with it every track that shares it.
    pub fn force_stop(&self) {
        match self {
            Self::Video(v) => v.force_stop(),
            Self::Audio(a) => a.force_stop(),
        }
    }
}

/// W3C `MediaStreamTrack` handle. Stopping a track decrements the source's live clone count
/// so OS hardware stops immediately once no live track references remain.
pub struct MediaStreamTrack {
    id: TrackId,
    uuid: String,
    label: String,
    source: TrackSource,
    enabled: AtomicBool,
    ended: AtomicBool,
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
        Self::new(label, TrackSource::Video(source))
    }

    pub fn new_audio(label: String, source: Arc<LiveAudioTrackSource>) -> Self {
        Self::new(label, TrackSource::Audio(source))
    }

    fn new(label: String, source: TrackSource) -> Self {
        Self {
            id: TrackId::next(),
            uuid: uuid_v4(),
            label,
            source,
            enabled: AtomicBool::new(true),
            ended: AtomicBool::new(false),
            constraints: TrackConstraints::default(),
        }
    }

    pub fn id(&self) -> TrackId {
        self.id
    }

    /// A track that script knows by another id already.
    pub fn with_id_string(mut self, id: String) -> Self {
        self.uuid = id;
        self
    }

    /// The `id` script sees: unique and unguessable.
    pub fn id_string(&self) -> String {
        self.uuid.clone()
    }

    pub fn kind(&self) -> TrackKind {
        self.source.kind()
    }

    /// What this track and its clones read.
    pub fn source(&self) -> &TrackSource {
        &self.source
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
        self.source.state().muted.get()
    }

    /// Whether the peer sends this remote track: it mutes at once when that stops, and unmutes
    /// with the first media after it starts.
    pub(crate) fn expect_media(&self, expected: bool) {
        self.source.state().muted.expect_media(expected);
    }

    pub fn ready_state(&self) -> TrackReadyState {
        if self.source.is_stopped() || self.ended.load(Ordering::Acquire) {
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
        self.source.state().capabilities.clone()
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
        if !self.ended.swap(true, Ordering::AcqRel)
            && self.source.state().live_clones.fetch_sub(1, Ordering::AcqRel) == 1
        {
            self.source.force_stop();
        }
    }

    /// Force-revokes the underlying source immediately (used by browser `[Stop & Revoke]` / teardown).
    pub fn revoke_source(&self) {
        self.ended.store(true, Ordering::Release);
        self.source.force_stop();
    }

    /// W3C `track.clone()` — creates an independent track ID sharing the underlying source.
    pub fn clone_track(&self) -> Self {
        let is_live = self.ready_state() == TrackReadyState::Live;
        if is_live {
            self.source.state().live_clones.fetch_add(1, Ordering::AcqRel);
        }
        Self {
            id: TrackId::next(),
            uuid: uuid_v4(),
            label: self.label.clone(),
            source: self.source.clone(),
            enabled: AtomicBool::new(self.enabled()),
            ended: AtomicBool::new(!is_live),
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
        Self::with_id(uuid_v4())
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

    pub fn into_parts(self) -> (String, Vec<Arc<MediaStreamTrack>>) {
        (self.id, self.tracks)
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

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(n: u64) -> CapturedAudioChunk {
        CapturedAudioChunk { samples: vec![n as f32], channels: 1, sample_rate: 48_000, timestamp_us: n }
    }

    #[test]
    fn every_reader_hears_every_chunk_and_a_late_one_the_newest() {
        let source = LiveAudioTrackSource::new_remote(48_000, 1);
        let read = |at: &mut u64| {
            let mut out = Vec::new();
            source.read_chunks(at, &mut out);
            out.iter().map(|c| c.timestamp_us).collect::<Vec<_>>()
        };
        let (mut a, mut b) = (0, 0);
        for n in 0..3 { source.push_chunk(chunk(n)); }
        assert_eq!((read(&mut a), read(&mut b), read(&mut a)), (vec![0, 1, 2], vec![0, 1, 2], vec![]));
        for n in 3..43 { source.push_chunk(chunk(n)); }
        assert_eq!(read(&mut b), (11..43).collect::<Vec<_>>());
        let mut drained = Vec::new();
        source.drain_chunks(&mut drained);
        source.drain_chunks(&mut drained);
        assert_eq!(drained.len(), MAX_BUFFERED_AUDIO_CHUNKS);
        source.force_stop();
        source.push_chunk(chunk(43));
        assert!(read(&mut a).is_empty());
    }

    #[test]
    fn readers_and_writers_on_threads_neither_repeat_nor_reorder() {
        const EACH: u64 = 1_000;
        let source = LiveAudioTrackSource::new_remote(48_000, 1);
        std::thread::scope(|s| {
            for writer in [0, 1] {
                let source = &source;
                s.spawn(move || for n in 1..=EACH { source.push_chunk(chunk(writer * EACH + n)); });
                s.spawn(|| {
                    let (mut at, mut last) = (0, [0, EACH]);
                    while at < 2 * EACH {
                        let mut out = Vec::new();
                        source.read_chunks(&mut at, &mut out);
                        for n in out.iter().map(|c| c.timestamp_us) {
                            let last = &mut last[usize::from(n > EACH)];
                            assert!(n > *last, "{n} after {last}");
                            *last = n;
                        }
                    }
                });
            }
        });
    }
}
