//! WebAudio's `MediaStreamTrack`s as a connection sends them: the engine captures from the ring
//! that the audio graph fills.

use crate::js_host::WebHost;
use makepad_web_audio::AudioSampleRing;
use makepad_web_rtc::{LiveAudioTrackSource, MediaStreamTrack, TrackCapabilities};
use makepad_web_types::rtc::{AudioCaptureHandle, CapturedAudioChunk};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

/// What the engine's encoders take.
const RATE: u32 = 48_000;
/// Frames of sound from before it is first listened to: 20 ms.
const BACKLOG: u64 = 960;
/// The cursor of a capture nobody has listened to.
const FRESH: u64 = u64::MAX;

/// One listener on a track's ring, which never holds up the audio thread.
struct RingCapture {
    ring: Arc<AudioSampleRing>,
    /// The next frame at `RATE`, counted from the start of the stream. Several connections may ask
    /// at once; whoever moves it on has the frames before it.
    cursor: AtomicU64,
}

impl AudioCaptureHandle for RingCapture {
    fn actual_settings(&self) -> (u32, u8, bool) { (RATE, 2, false) }

    fn drain_chunks(&self, out: &mut Vec<CapturedAudioChunk>) {
        let (to, from) = (u64::from(RATE), u64::from(self.ring.sample_rate()));
        let written = self.ring.write_pos();
        if written == 0 { return; }
        // Frames up to the last one written, so that every one has both neighbours.
        let end = (written - 1) * to / from + 1;
        let seen = self.cursor.load(Ordering::Acquire);
        let late = (self.ring.capacity_frames() / 2) as u64 * to / from;
        let start = if seen == FRESH || end.saturating_sub(seen) > late { end.saturating_sub(BACKLOG) } else { seen };
        if start >= end || self.cursor.compare_exchange(seen, end, Ordering::AcqRel, Ordering::Relaxed).is_err() { return; }
        let first = start * from / to;
        let count = (written - first) as usize;
        let (mut left, mut right) = (vec![0.0; count], vec![0.0; count]);
        self.ring.read_planar_at(&mut Some(first), 0, &mut left, &mut right);
        let samples = (start..end).flat_map(|frame| {
            let (whole, part) = (frame * from / to, (frame * from % to) as f32 / RATE as f32);
            let i = (whole - first) as usize;
            let next = (i + 1).min(count - 1);
            [&left, &right].map(|side| side[i] + (side[next] - side[i]) * part)
        }).collect();
        out.push(CapturedAudioChunk { samples, sample_rate: RATE, channels: 2, timestamp_us: start * 1_000_000 / to });
    }

    fn stop(&self) {}
}

/// The engine's view of WebAudio track `id`, for as long as a connection has it.
pub(crate) fn engine_track(h: &mut WebHost, id: u64) -> Arc<MediaStreamTrack> {
    if let Some((_, track)) = h.sub.rtc.web_audio.get(&id) { return track.clone(); }
    let source = &h.sub.audio.tracks[&id];
    let capture = RingCapture { ring: source.ring.clone(), cursor: AtomicU64::new(FRESH) };
    let capabilities = TrackCapabilities { sample_rate: RATE, channel_count: 2, ..Default::default() };
    let track = MediaStreamTrack::new_audio(String::new(), LiveAudioTrackSource::new_capture(Box::new(capture), String::new(), String::new(), capabilities));
    let track = Arc::new(track.with_id_string(source.id.clone()));
    track.set_enabled(source.enabled.load(Ordering::Acquire));
    if source.ended.load(Ordering::Acquire) { track.stop(); }
    let obj = source.obj;
    h.sub.rtc.track_ids.insert(track.id(), id);
    h.sub.rtc.web_audio.insert(id, (obj, track.clone()));
    track
}
