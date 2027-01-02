#![forbid(unsafe_code)]

//! The platform decoders under [`AutonomousPlayback`](crate::feeder::AutonomousPlayback). A
//! platform video decoder gives a picture some time after the push that fed it, so the worker
//! collects pictures on its own steps and looks again soon while pushed frames are still inside
//! ([`PlaybackDecoder::collect_video`]). Audio decodes to 48 kHz stereo straight into the
//! element's mixer voice; what the voice has no room for waits here, decoded, until it has.

use crate::audio_dec::HostAudioDecoder;
use crate::audio_mixer::{AudioVoice, MIXER_SAMPLE_RATE};
use crate::feeder::PlaybackDecoder;
use crate::session::{avcc_to_annex_b, forget_lost, picture_frame, PictureDecoder, PictureFormat, RECYCLE_CHANNEL_CAP};
use makepad_video::{DecodedFrame, StreamVideoCodec, VideoFileError, VideoStreamDecoder};
use makepad_web_types::media::{EncodedAudioPacket, MediaDecodeError, VideoFrameSurface};
use makepad_web_types::media_store::CodedFrame;
use std::collections::HashMap;
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::Arc;

/// Opens a video decoder for a stream; every playback (a load or a seek) starts a new one at a
/// keyframe, so no picture of the one before reaches it.
pub type OpenPictureDecoder = Box<dyn FnMut() -> Result<Box<dyn PictureDecoder>, VideoFileError> + Send>;

/// An element's audio decoder and the mixer voice it plays through.
pub struct AudioOutput {
    pub decoder: HostAudioDecoder,
    pub voice: Arc<AudioVoice>,
}

pub struct StreamPlaybackDecoder {
    open_video: OpenPictureDecoder,
    video: Option<Box<dyn PictureDecoder>>,
    /// The length prefix of AVCC/HVCC NAL units; 0 when packets go in as they are.
    nal_length_size: u8,
    format: PictureFormat,
    /// The time and duration of each frame inside the decoder, by the 100 ns time its picture carries.
    inside: HashMap<i64, (i64, i64)>,
    /// The times of frames the last push settled without a picture.
    lost: Vec<i64>,
    batch: Vec<DecodedFrame>,
    recycle_tx: SyncSender<Vec<u8>>,
    recycle_rx: Receiver<Vec<u8>>,
    audio: Option<AudioOutput>,
    generation: u64,
    /// The playback's start: decoded audio before it is not queued.
    target_ns: i64,
    packet: EncodedAudioPacket,
    pcm: Vec<f32>,
    /// The start time of `pcm` and its first frame the voice has not taken.
    unqueued: Option<(i64, usize)>,
    /// The media time at which the decoded audio ends.
    audio_end_ns: i64,
    audio_flushed: bool,
}

impl StreamPlaybackDecoder {
    pub fn new(open_video: OpenPictureDecoder, nal_length_size: u8, format: PictureFormat, audio: Option<AudioOutput>) -> Self {
        let (recycle_tx, recycle_rx) = mpsc::sync_channel(RECYCLE_CHANNEL_CAP);
        let generation = audio.as_ref().map_or(0, |audio| audio.voice.generation());
        let packet = EncodedAudioPacket { pts_ns: 0, duration_ns: 0, discard_padding_ns: 0, config_gen: 0, bytes: Vec::new() };
        Self {
            open_video, video: None, nal_length_size, format, inside: HashMap::new(), lost: Vec::new(), batch: Vec::new(),
            recycle_tx, recycle_rx, audio, generation, target_ns: 0, packet, pcm: Vec::new(), unqueued: None, audio_end_ns: 0,
            audio_flushed: false,
        }
    }

    /// Over the platform's decoder for `codec`: on the GPU unless `prefer_cpu`.
    pub fn platform(
        codec: StreamVideoCodec, prefer_cpu: bool, nal_length_size: u8, format: PictureFormat, audio: Option<AudioOutput>,
    ) -> Self {
        let open: OpenPictureDecoder = Box::new(move || {
            let decoder = if prefer_cpu { VideoStreamDecoder::new(codec) } else { VideoStreamDecoder::new_gpu(codec) }?;
            Ok(Box::new(decoder) as Box<dyn PictureDecoder>)
        });
        Self::new(open, nal_length_size, format, audio)
    }

    /// The video decoder, opened for this playback on first use, with returned picture storage.
    fn opened<'a>(
        video: &'a mut Option<Box<dyn PictureDecoder>>, open: &mut OpenPictureDecoder, recycled: &Receiver<Vec<u8>>,
    ) -> Result<&'a mut dyn PictureDecoder, MediaDecodeError> {
        let video = match video {
            Some(video) => video,
            none => none.insert(open().map_err(|e| MediaDecodeError::DecodeFailed(format!("open video decoder: {e}")))?),
        };
        while let Ok(storage) = recycled.try_recv() {
            video.recycle(storage);
        }
        Ok(video.as_mut())
    }

    /// The frames of the pictures in `batch`, into `out`.
    fn take_pictures(&mut self, out: &mut Vec<VideoFrameSurface>) -> Result<(), MediaDecodeError> {
        for picture in self.batch.drain(..) {
            let (pts_ns, duration_ns) =
                self.inside.remove(&picture.pts_100ns).unwrap_or((picture.pts_100ns.saturating_mul(100), 0));
            out.push(picture_frame(picture, pts_ns, duration_ns, self.format, &self.recycle_tx)?);
        }
        Ok(())
    }

    /// Queues the decoded `pcm` from `start_ns`, less what plays before the playback's start.
    fn decoded(&mut self, start_ns: i64) {
        let frames = self.pcm.len() / 2;
        let rate = u128::from(MIXER_SAMPLE_RATE);
        self.audio_end_ns = start_ns.saturating_add((frames as u128 * 1_000_000_000 / rate) as i64);
        // The packet covering a seek can start before it; skip the samples before, rounding up.
        let lead_ns = self.target_ns.saturating_sub(start_ns).max(0) as u128;
        let skip = (lead_ns * rate).div_ceil(1_000_000_000).min(frames as u128) as usize;
        self.unqueued = Some((start_ns, skip));
    }

    /// Hands the voice what it has room for. `false` while decoded audio still waits.
    fn queue_pcm(&mut self) -> bool {
        let (Some((start_ns, first)), Some(audio)) = (self.unqueued, &self.audio) else { return true };
        let pcm = self.pcm.as_slice();
        let first = first.min(pcm.len() / 2);
        let first = first + audio.voice.push_stereo_from(self.generation, start_ns, pcm, first);
        self.unqueued = (first * 2 < pcm.len()).then_some((start_ns, first));
        self.unqueued.is_none()
    }
}

impl PlaybackDecoder for StreamPlaybackDecoder {
    fn push_video(&mut self, frame: &CodedFrame, out: &mut Vec<VideoFrameSurface>) -> Result<(), MediaDecodeError> {
        let video = Self::opened(&mut self.video, &mut self.open_video, &self.recycle_rx)?;
        let annex_b = match self.nal_length_size {
            0 => None,
            n => avcc_to_annex_b(&frame.bytes, usize::from(n)),
        };
        let pts_100ns = frame.pts_ns / 100;
        let payload = annex_b.as_deref().unwrap_or(&frame.bytes);
        self.lost.clear();
        self.lost.extend(self.inside.insert(pts_100ns, (frame.pts_ns, frame.duration_ns)).map(|(pts_ns, _)| pts_ns));
        self.batch.clear();
        if let Err(e) = video.push_packet_into(payload, pts_100ns, &mut self.batch) {
            self.inside.remove(&pts_100ns);
            return Err(MediaDecodeError::DecodeFailed(format!("video decode: {e}")));
        }
        if frame.is_keyframe && video.settles_earlier(payload) {
            forget_lost(&mut self.inside, pts_100ns, &self.batch, |&(pts_ns, _)| self.lost.push(pts_ns));
        }
        self.take_pictures(out)
    }

    fn take_lost_video(&mut self, out: &mut Vec<i64>) {
        out.append(&mut self.lost);
    }

    fn collect_video(&mut self, out: &mut Vec<VideoFrameSurface>) -> Result<bool, MediaDecodeError> {
        if self.inside.is_empty() {
            return Ok(false);
        }
        let video = Self::opened(&mut self.video, &mut self.open_video, &self.recycle_rx)?;
        self.batch.clear();
        video.ready_into(&mut self.batch).map_err(|e| MediaDecodeError::DecodeFailed(format!("video decode: {e}")))?;
        self.take_pictures(out)?;
        Ok(!self.inside.is_empty())
    }

    fn finish_video(&mut self, out: &mut Vec<VideoFrameSurface>) -> Result<(), MediaDecodeError> {
        let Some(video) = self.video.as_deref_mut() else { return Ok(()) };
        self.batch.clear();
        video.flush_into(&mut self.batch).map_err(|e| MediaDecodeError::DecodeFailed(format!("video flush: {e}")))?;
        self.take_pictures(out)?;
        // What gave no picture by now never will.
        self.inside.clear();
        Ok(())
    }

    fn reset_video(&mut self) {
        self.video = None;
        self.batch.clear();
        self.inside.clear();
        self.lost.clear();
    }

    fn push_audio(&mut self, frame: &CodedFrame) -> Result<bool, MediaDecodeError> {
        if !self.queue_pcm() {
            return Ok(false);
        }
        if let Some(audio) = self.audio.as_mut().filter(|a| a.decoder.discontinuity(frame.pts_ns)) {
            let start_ns = audio.decoder.flush(&mut self.pcm)?.unwrap_or(self.audio_end_ns);
            self.decoded(start_ns);
            if !self.queue_pcm() { return Ok(false); }
        }
        let Some(audio) = &mut self.audio else { return Ok(true) };
        let packet = &mut self.packet;
        (packet.pts_ns, packet.duration_ns, packet.discard_padding_ns, packet.config_gen) =
            (frame.pts_ns, frame.duration_ns, frame.discard_padding_ns, frame.config_gen);
        packet.bytes.clear();
        packet.bytes.extend_from_slice(&frame.bytes);
        let start_ns = audio.decoder.decode_packet(packet, &mut self.pcm)?;
        self.decoded(start_ns);
        self.queue_pcm();
        Ok(true)
    }

    fn finish_audio(&mut self) -> Result<bool, MediaDecodeError> {
        if !self.queue_pcm() {
            return Ok(false);
        }
        let Some(audio) = &mut self.audio else { return Ok(true) };
        if !self.audio_flushed {
            self.audio_flushed = true;
            let start_ns = audio.decoder.flush(&mut self.pcm)?.unwrap_or(self.audio_end_ns);
            self.decoded(start_ns);
            if !self.queue_pcm() {
                return Ok(false);
            }
        }
        if let Some(audio) = &self.audio {
            audio.voice.mark_eos(self.generation);
        }
        Ok(true)
    }

    fn reset_audio(&mut self, generation: u64, target_ns: i64) {
        (self.generation, self.target_ns, self.audio_end_ns) = (generation, target_ns, target_ns);
        (self.unqueued, self.audio_flushed) = (None, false);
        if let Some(audio) = &mut self.audio {
            audio.voice.flush(generation, target_ns);
            audio.decoder.reset();
        }
    }

    /// Measured from what of this playback played, so audio of an earlier one that the output
    /// has not dropped yet does not count.
    fn audio_queued_ns(&self) -> i64 {
        let Some(audio) = &self.audio else { return 0 };
        let clock = audio.voice.clock_snapshot();
        if clock.generation != self.generation {
            return 0;
        }
        self.audio_end_ns.saturating_sub(clock.played_pts_ns).max(0)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::audio_mixer::{BrowserAudioMixer, VoiceHandle};
    use crate::feeder::{coded_source, AutonomousPlayback, CodedSnapshot, CodedSource, NextStep, PlaybackStats, REORDER_DEPTH};
    use crate::session::tests::OrderingDecoder;
    use crate::sink::{SinkWakes, SurfaceControl, SurfaceSource, VideoSurface};
    use makepad_video::{CloseRequest, VideoColor};
    use makepad_web_types::media::{
        AudioCodecConfig, AudioCodecKind, SinkClockMode, VideoFrameStamp, VideoPresentedMeta, VideoSurfaceControl,
        VideoSurfaceSource,
    };
    use makepad_web_types::media_store::FrameIndex;
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const MS: i64 = 1_000_000;
    const FRAME_NS: i64 = 40 * MS;
    const AUDIO_FRAME_NS: i64 = 20 * MS;
    const VSYNC_NS: u64 = 16_666_667;
    const BLOCK: usize = 480;

    /// A platform decoder without a completion callback: a picture is ready on the second look
    /// after its push, and pictures come out in decode order.
    #[derive(Default)]
    pub(crate) struct LateDecoder {
        inside: VecDeque<(i64, bool)>,
    }

    impl PictureDecoder for LateDecoder {
        fn push_packet_into(&mut self, _: &[u8], pts_100ns: i64, _: &mut Vec<DecodedFrame>) -> Result<(), VideoFileError> {
            self.inside.push_back((pts_100ns, false));
            Ok(())
        }
        fn ready_into(&mut self, out: &mut Vec<DecodedFrame>) -> Result<(), VideoFileError> {
            while let Some(&(pts_100ns, true)) = self.inside.front() {
                self.inside.pop_front();
                out.push(picture(pts_100ns));
            }
            self.inside.iter_mut().for_each(|(_, seen)| *seen = true);
            Ok(())
        }
        fn flush_into(&mut self, out: &mut Vec<DecodedFrame>) -> Result<(), VideoFileError> {
            out.extend(self.inside.drain(..).map(|(pts_100ns, _)| picture(pts_100ns)));
            Ok(())
        }
        fn recycle(&mut self, _: Vec<u8>) {}
        fn allocated_buffers(&self) -> u64 {
            0
        }
    }

    fn picture(pts_100ns: i64) -> DecodedFrame {
        DecodedFrame { width: 2, height: 2, nv12: vec![0; 6], pts_100ns, gpu: None, color: VideoColor::default() }
    }

    /// 25 fps video in GOPs of 12 with B-frames (I P B P B ... in decode order), and 16-bit
    /// stereo PCM at 48 kHz in 20 ms packets.
    fn media(seconds: i64) -> CodedSnapshot<()> {
        let (frames, mut video) = (seconds * 25, Vec::new());
        for n in 0..frames {
            let (gop, k) = (n / 12 * 12, n % 12);
            // Each B-frame follows the P-frame after it; the last frame of a GOP is a P-frame.
            let shown = match k {
                k if k % 2 == 1 && gop + k + 1 < frames.min(gop + 12) => k + 1,
                k if k % 2 == 0 && k > 0 => k - 1,
                k => k,
            };
            video.push(CodedFrame {
                dts_ns: (n - 1) * FRAME_NS, pts_ns: (gop + shown) * FRAME_NS, duration_ns: FRAME_NS, discard_padding_ns: 0,
                is_keyframe: k == 0, config_gen: 1, bytes: vec![0; 64],
            });
        }
        let audio: Vec<_> = (0..seconds * 50).map(|i| CodedFrame {
            dts_ns: i * AUDIO_FRAME_NS, pts_ns: i * AUDIO_FRAME_NS, duration_ns: AUDIO_FRAME_NS, discard_padding_ns: 0,
            is_keyframe: true, config_gen: 1, bytes: [0, 64, 0, 64].repeat(960),
        }).collect();
        let index = |frames: Vec<CodedFrame>| {
            let n = frames.len();
            FrameIndex::from_sorted(&mut frames.into_iter(), &mut |_| (), n)
        };
        CodedSnapshot { revision: 1, video: index(video), audio: index(audio), ended: true }
    }

    fn playback(seek_gen: u64) -> VideoFrameStamp {
        VideoFrameStamp { placement_id: 3, load_gen: 1, seek_gen, config_gen: 1, presentation_id: 0 }
    }

    struct Rig {
        player: AutonomousPlayback<(), StreamPlaybackDecoder>,
        source: SurfaceSource,
        control: SurfaceControl,
        page: CodedSource<()>,
        mixer: Arc<BrowserAudioMixer>,
        voice: VoiceHandle,
        opened: Arc<AtomicUsize>,
        worker_wakes: Arc<AtomicUsize>,
        /// The worker's wakes it saw, and when its next step is due without one.
        seen_wakes: usize,
        deadline: Option<u64>,
        underruns: u64,
        /// The media time at which the stream ends.
        end_ns: i64,
    }

    impl Rig {
        fn new(seconds: i64) -> Self {
            Self::playing(media(seconds), seconds, || Box::new(LateDecoder::default()))
        }

        fn playing(media: CodedSnapshot<()>, seconds: i64, decoder: fn() -> Box<dyn PictureDecoder>) -> Self {
            let worker_wakes = Arc::new(AtomicUsize::new(0));
            let wake = {
                let n = worker_wakes.clone();
                Arc::new(move || { n.fetch_add(1, Ordering::Relaxed); }) as Arc<dyn Fn() + Send + Sync>
            };
            let VideoSurface { sink, source, control } =
                VideoSurface::new(playback(1), SinkClockMode::Held { media_ns: 0 }, SinkWakes { decoder: wake.clone(), ..SinkWakes::none() });
            let (mut page, snapshots) = coded_source(wake);
            let mixer = Arc::new(BrowserAudioMixer::new());
            let voice = mixer.allocate_voice().unwrap();
            let config = AudioCodecConfig {
                codec: AudioCodecKind::Pcm, sample_rate: MIXER_SAMPLE_RATE, channels: 2, pre_skip_frames: 0,
                output_gain_q8: 0, extra_data: Vec::new(),
            };
            let audio = AudioOutput {
                decoder: HostAudioDecoder::open(&config, CloseRequest::default()).unwrap(), voice: Arc::clone(voice.voice()),
            };
            let opened = Arc::new(AtomicUsize::new(0));
            let open: OpenPictureDecoder = {
                let opened = opened.clone();
                Box::new(move || {
                    opened.fetch_add(1, Ordering::Relaxed);
                    Ok(decoder())
                })
            };
            let decoder = StreamPlaybackDecoder::new(open, 0, PictureFormat::default(), Some(audio));
            let player = AutonomousPlayback::new(decoder, sink, snapshots);
            page.publish(media);
            Rig {
                player, source, control, page, mixer, voice, opened, worker_wakes, seen_wakes: 0, deadline: None, underruns: 0,
                end_ns: seconds * 1_000 * MS,
            }
        }

        /// What the page does for play, pause and rate: the voice and the frames follow one clock.
        fn pace(&mut self, playing: bool, media_ns: i64, now: u64) {
            self.voice.voice().set_playback_state(playing, 1.0, false, 1.0);
            self.control.set_clock(SinkClockMode::of_element(playing, 1.0, true, media_ns, now));
        }

        /// Runs the worker, the realtime audio callback (every 10 ms) and the display (every vsync)
        /// on one simulated timeline. The worker runs when a wake arrived or its deadline passed.
        /// Returns its timer wakes, and those of them that found nothing to do.
        fn run(&mut self, from: u64, to: u64, shown: &mut Vec<i64>) -> (u64, u64) {
            let (mut now, mut next_vsync, mut next_audio) = (from, from, from);
            let (mut timer_wakes, mut idle_wakes) = (0, 0);
            let (mut left, mut right) = ([0.0; BLOCK], [0.0; BLOCK]);
            let work = |s: PlaybackStats| (s.video_fed, s.audio_fed, s.published, s.preroll_dropped, s.stale_dropped);
            while now < to {
                let woken = self.worker_wakes.load(Ordering::Relaxed) != self.seen_wakes;
                if woken || self.deadline.is_some_and(|at| at <= now) {
                    self.seen_wakes = self.worker_wakes.load(Ordering::Relaxed);
                    let before = work(self.player.stats());
                    self.deadline = match self.player.step(now).unwrap() {
                        NextStep::Wait => None,
                        NextStep::At(at) => Some(at.max(now + 1)),
                    };
                    if !woken {
                        timer_wakes += 1;
                        idle_wakes += u64::from(work(self.player.stats()) == before);
                    }
                    continue;
                }
                if now >= next_audio {
                    let voice = self.voice.voice();
                    let clock = voice.clock_snapshot();
                    let queued_end = clock.played_pts_ns + i64::from(clock.buffered_frames) * 1_000_000_000 / 48_000;
                    if voice.is_playing() && (clock.buffered_frames as usize) < BLOCK && queued_end < self.end_ns - 10 * MS {
                        self.underruns += 1;
                    }
                    self.mixer.render(48_000.0, now, &mut left, &mut right);
                    next_audio += 10 * MS as u64;
                }
                if now >= next_vsync {
                    let audio = Some(self.voice.voice().clock_snapshot());
                    if let Some((stamp, frame)) = self.source.take_due(now, audio) {
                        shown.push(frame.pts_ns / MS);
                        self.source.presented(VideoPresentedMeta {
                            stamp, presented_host_ns: now, expected_display_host_ns: now + VSYNC_NS, media_time_ns: frame.pts_ns,
                            width: frame.width, height: frame.height, presented_frames: 0, skipped_frames: 0,
                            processing_ns: None, rtp: None,
                        });
                    }
                    next_vsync += VSYNC_NS;
                }
                now = next_audio.min(next_vsync).min(self.deadline.unwrap_or(u64::MAX)).min(to);
            }
            (timer_wakes, idle_wakes)
        }
    }

    #[test]
    fn platform_pictures_collected_later_play_in_order_through_a_page_stall_to_the_end() {
        let mut rig = Rig::new(2);
        // The page publishes two seconds once and starts playback, then runs a long task: it
        // calls nothing while the worker, the audio callback and the display carry on.
        rig.pace(true, 0, 0);
        let mut shown = Vec::new();
        rig.run(0, 2_200 * MS as u64, &mut shown);
        let expected: Vec<i64> = (0..50).map(|i| i * 40).collect();
        assert_eq!(shown, expected, "every picture shown once, in presentation order");
        let counts = rig.source.counts();
        assert_eq!((counts.skipped, counts.discarded), (0, 0), "no picture dropped");
        assert_eq!(rig.underruns, 0, "the audio never ran dry");
        let stats = rig.player.stats();
        assert_eq!((stats.video_fed, stats.published, stats.preroll_dropped, stats.stale_dropped), (50, 50, 0, 0));
        assert!(rig.voice.voice().clock_snapshot().drained_eos, "all audio played out");
        assert!(rig.control.ended(), "drained, shown and played out");
        assert_eq!(rig.opened.load(Ordering::Relaxed), 1);
    }

    /// Every IDR after the first drops the 16 pictures that wait in the decoder. Their packets do not
    /// count as inside any longer, or the next 8 would reach `DECODER_DEPTH` with no picture to come.
    #[test]
    fn a_key_frame_that_drops_a_full_picture_buffer_never_stalls() {
        const GOP: i64 = 30;
        let mut film = media(4);
        let video: Vec<_> = (0..100).map(|i| CodedFrame {
            dts_ns: i * FRAME_NS, pts_ns: i * FRAME_NS, duration_ns: FRAME_NS, discard_padding_ns: 0, is_keyframe: i % GOP == 0,
            config_gen: 1, bytes: vec![u8::from(i > 0 && i % GOP == 0); 16],
        }).collect();
        film.video = FrameIndex::from_sorted(&mut video.into_iter(), &mut |_| (), 100);
        let mut rig = Rig::playing(film, 4, || Box::new(OrderingDecoder { waiting: Vec::new(), depth: REORDER_DEPTH }));
        rig.pace(true, 0, 0);
        let mut shown = Vec::new();
        rig.run(0, 4_200 * MS as u64, &mut shown);
        let kept = (0..100).filter(|i| i % GOP < GOP - REORDER_DEPTH as i64 || *i >= 90).map(|i| i * 40);
        assert!(shown.iter().copied().eq(kept), "{shown:?}");
        assert!(rig.control.ended(), "{:?}", rig.player.stats());
        assert_eq!(rig.underruns, 0);
    }

    #[test]
    fn a_paused_element_previews_and_sleeps_and_a_playing_one_idles_at_most_four_times_a_second() {
        let mut rig = Rig::new(30);
        // The page is still loading: no end yet.
        rig.page.publish(CodedSnapshot { ended: false, ..media(30) });
        let mut shown = Vec::new();
        rig.run(0, 500 * MS as u64, &mut shown);
        assert_eq!(shown, [0], "paused: the first picture previews");
        let before = rig.player.stats();
        let wakes = rig.run(500 * MS as u64, 2_500 * MS as u64, &mut shown);
        assert_eq!(wakes, (0, 0), "paused with the queue full, the worker sleeps: {before:?} -> {:?}", rig.player.stats());
        assert_eq!(rig.voice.voice().buffered_frames(), 24_000, "a paused voice holds only what a resume needs at once");
        let start = 2_500 * MS as u64;
        rig.pace(true, 0, start);
        let (_, idle_wakes) = rig.run(start, start + 10_000 * MS as u64, &mut shown);
        assert!(idle_wakes <= 40, "{idle_wakes} wakes without work in 10 s");
        assert_eq!(rig.underruns, 0);
        assert_eq!(rig.source.counts().skipped, 0);
        assert!(shown.len() > 240 && shown.windows(2).all(|w| w[1] - w[0] == 40), "every picture after the preview, in order");
    }

    #[test]
    fn a_seek_reopens_the_decoder_and_resumes_sound_and_pictures_at_the_target() {
        let mut rig = Rig::new(4);
        let mut shown = Vec::new();
        rig.run(0, 100 * MS as u64, &mut shown);
        assert_eq!(shown, [0]);
        // 1.25 s is frame 31, of the GOP starting at frame 24: seven preroll pictures never show.
        rig.control.start(playback(2), SinkClockMode::of_element(false, 1.0, true, 1_250 * MS, 100 * MS as u64));
        rig.run(100 * MS as u64, 300 * MS as u64, &mut shown);
        assert_eq!(shown, [0, 1_240], "the picture covering 1250 ms previews");
        assert_eq!(rig.player.stats().preroll_dropped, 7);
        assert_eq!(rig.opened.load(Ordering::Relaxed), 2, "the seek started a new decoder");
        let clock = rig.voice.voice().clock_snapshot();
        assert_eq!((clock.generation, clock.played_pts_ns), (2, 1_250 * MS), "the voice waits at the target");
        rig.pace(true, 1_250 * MS, 300 * MS as u64);
        rig.run(300 * MS as u64, 500 * MS as u64, &mut shown);
        assert_eq!(&shown[..4], &[0, 1_240, 1_280, 1_320], "playback continues from the target");
        assert!(rig.voice.voice().clock_snapshot().played_pts_ns >= 1_250 * MS);
        assert_eq!((rig.source.counts().skipped, rig.underruns), (0, 0));
    }
}
