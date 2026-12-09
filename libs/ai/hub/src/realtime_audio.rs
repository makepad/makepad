//! Audio live sessions (`LiveMediaKind::Audio`): the input queue between the
//! HTTP route thread and the worker, and the worker loop that steps an audio
//! backend (`ContentBackend::live_audio_step`) one 40 ms codec frame at a
//! time. Video sessions never come here (`crate::realtime::run_live`
//! delegates by the session's media kind).
//!
//! The route thread is not a realtime audio callback, so the queue is a
//! `Mutex` + `Condvar` (like the video mailbox): strict FIFO, nothing
//! coalesced, and a wake counter so no notification is lost between the
//! worker's checks and its wait. Latency stays bounded by the catch-up
//! watermark (`max_queue_ms`, default 320 ms = the model's causal offset):
//! past it, whole codec frames drop from the front. `max_queue_ms = 0`
//! keeps everything (scripted feeds, tests).
//!
//! The output side is bounded per listener too: each step's messages go out
//! through `RealtimeSession::push_step`, which skips a step for a listener
//! whose connection writer is `MAX_AUDIO_IN_FLIGHT` messages behind.

use crate::backend::{pacing_interval, CancelToken, ContentBackend, LiveAudioIn, LoopMode, OutputEncoding};
use crate::error::AssetAiError;
use crate::realtime::{RealtimeSession, StepSnapshot};
use crate::realtime_wire::{self, AudioFrameHeader, AudioFrameKind};
use std::collections::VecDeque;
use std::sync::atomic::Ordering;
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

/// The only input rate a live audio session takes (a per-chunk resampler
/// would click and drift; whole clips resample in `POST /generate`).
pub const AUDIO_SAMPLE_RATE_HZ: u32 = 48_000;
/// Stereo pairs per codec frame: 40 ms at 48 kHz.
pub const AUDIO_CODEC_FRAME: usize = 1920;
const PAIRS_PER_MS: usize = AUDIO_SAMPLE_RATE_HZ as usize / 1000;
/// How long the worker sleeps before it re-checks cancel, stop, idle and
/// loop mode without any wake.
const WAIT_TICK: Duration = Duration::from_millis(250);

struct AudioQueueState {
    /// Interleaved stereo samples, oldest first.
    samples: VecDeque<f32>,
    max_queue_ms: u32,
    /// Codec frames dropped by the catch-up watermark.
    dropped: u64,
    /// Pushes that went over the watermark.
    overruns: u64,
    /// Bumped by every push and every [`AudioSessionChannel::notify`].
    wakes: u64,
}

impl AudioQueueState {
    fn pop_frame(&mut self) -> Option<Vec<f32>> {
        (self.samples.len() >= AUDIO_CODEC_FRAME * 2).then(|| self.samples.drain(..AUDIO_CODEC_FRAME * 2).collect())
    }

    /// Drops whole codec frames from the front while more complete frames
    /// are queued than the watermark holds. Only complete frames count: the
    /// partial tail (the start of the next frame, under 1920 pairs) is never
    /// dropped, and the newest complete frame always stays, so a client
    /// whose packets do not line up with codec frames is never starved.
    fn trim(&mut self) {
        if self.max_queue_ms == 0 {
            return;
        }
        // u32 ms * 48 fits u64 with room to spare.
        let max_frames = (u64::from(self.max_queue_ms) * PAIRS_PER_MS as u64 / AUDIO_CODEC_FRAME as u64).max(1);
        let complete = (self.samples.len() / (AUDIO_CODEC_FRAME * 2)) as u64;
        let dropped = complete.saturating_sub(max_frames);
        if dropped > 0 {
            // `dropped < complete`, which came from a usize.
            self.samples.drain(..dropped as usize * AUDIO_CODEC_FRAME * 2);
            self.dropped += dropped;
            self.overruns += 1;
            if self.overruns <= 3 || self.overruns % 100 == 0 {
                eprintln!(
                    "realtime audio: input ran {dropped} codec frame(s) past the {} ms watermark, dropped ({} so far)",
                    self.max_queue_ms, self.dropped
                );
            }
        }
    }
}

/// The input side of an audio session: pushed by the route thread
/// ([`Self::push_wire_frame`]), drained one codec frame at a time by
/// [`run_live_audio`].
pub struct AudioSessionChannel {
    state: Mutex<AudioQueueState>,
    cv: Condvar,
}

impl AudioSessionChannel {
    pub fn new(max_queue_ms: u32) -> Self {
        Self {
            state: Mutex::new(AudioQueueState {
                samples: VecDeque::new(),
                max_queue_ms,
                dropped: 0,
                overruns: 0,
                wakes: 0,
            }),
            cv: Condvar::new(),
        }
    }

    /// A live `audio.max_queue_ms`; a lower watermark applies at once.
    pub fn set_max_queue_ms(&self, max_queue_ms: u32) {
        let mut state = self.state.lock().unwrap();
        if state.max_queue_ms != max_queue_ms {
            state.max_queue_ms = max_queue_ms;
            state.trim();
        }
    }

    /// Queues one decoded input frame: 48 kHz only, mono duplicated to
    /// stereo, then the watermark applies. Wakes the worker.
    pub fn push_wire_frame(&self, header: &AudioFrameHeader, payload: &[u8]) -> Result<(), AssetAiError> {
        if header.sample_rate_hz != AUDIO_SAMPLE_RATE_HZ {
            return Err(AssetAiError::Params(format!(
                "realtime audio: input is {} Hz; a live session takes {AUDIO_SAMPLE_RATE_HZ} Hz",
                header.sample_rate_hz
            )));
        }
        if !(1..=realtime_wire::AUDIO_MAX_CHANNELS).contains(&header.channels) {
            return Err(AssetAiError::Params(format!(
                "realtime audio: {} channels, expected 1 or 2",
                header.channels
            )));
        }
        let samples = realtime_wire::audio_payload_to_f32(header.kind, payload);
        if samples.iter().any(|v| !v.is_finite()) {
            return Err(AssetAiError::Params("realtime audio: input holds non-finite samples".to_string()));
        }
        let mut state = self.state.lock().unwrap();
        if header.channels == 1 {
            for v in samples {
                state.samples.extend([v, v]);
            }
        } else {
            state.samples.extend(samples);
        }
        state.trim();
        state.wakes += 1;
        self.cv.notify_all();
        Ok(())
    }

    /// The wake counter: read it BEFORE checking the session's flags, then
    /// pass it to [`Self::wait`] / [`Self::wait_frame`], so a stop, mode
    /// flip or push that lands in between ends the wait at once.
    pub fn wake_seq(&self) -> u64 {
        self.state.lock().unwrap().wakes
    }

    /// Wakes a waiting worker (stop, socket attach, mode flip, reset).
    pub fn notify(&self) {
        let mut state = self.state.lock().unwrap();
        state.wakes += 1;
        self.cv.notify_all();
    }

    /// The next complete codec frame (1920 interleaved stereo pairs), if one is queued.
    pub fn try_pop_frame(&self) -> Option<Vec<f32>> {
        self.state.lock().unwrap().pop_frame()
    }

    /// Waits up to `timeout` unless a wake happened since `seen`.
    pub fn wait(&self, seen: u64, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        let mut state = self.state.lock().unwrap();
        while state.wakes == seen {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            state = self.cv.wait_timeout(state, deadline - now).unwrap().0;
        }
    }

    /// The next codec frame, waiting up to `timeout` for one unless a wake
    /// happened since `seen`. `None`: no frame yet (re-check and retry).
    pub fn wait_frame(&self, seen: u64, timeout: Duration) -> Option<Vec<f32>> {
        let deadline = Instant::now() + timeout;
        let mut state = self.state.lock().unwrap();
        loop {
            if let Some(frame) = state.pop_frame() {
                return Some(frame);
            }
            let now = Instant::now();
            if state.wakes != seen || now >= deadline {
                return None;
            }
            state = self.cv.wait_timeout(state, deadline - now).unwrap().0;
        }
    }

    /// Queued input in ms.
    pub fn buffered_ms(&self) -> f64 {
        let pairs = self.state.lock().unwrap().samples.len() / 2;
        pairs as f64 / PAIRS_PER_MS as f64
    }

    /// `(dropped codec frames, overruns)` so far.
    pub fn counters(&self) -> (u64, u64) {
        let state = self.state.lock().unwrap();
        (state.dropped, state.overruns)
    }
}

/// The wire kind of an audio output encoding (`None`: send no frames).
fn audio_kind(encoding: OutputEncoding) -> Option<AudioFrameKind> {
    match encoding {
        OutputEncoding::Pcm16 => Some(AudioFrameKind::Pcm16),
        OutputEncoding::F32 => Some(AudioFrameKind::F32),
        _ => None,
    }
}

/// Encodes interleaved stereo output as wire frames (one per 65535 pairs,
/// the header's limit; one frame for a 1920-pair step).
fn encode_output(kind: AudioFrameKind, pcm_stereo: &[f32], sample_rate_hz: u32, frame_index: u32) -> Vec<Vec<u8>> {
    let pairs = pcm_stereo.len() / 2;
    pcm_stereo[..pairs * 2]
        .chunks(usize::from(u16::MAX) * 2)
        .map(|chunk| {
            let header = AudioFrameHeader {
                kind,
                channels: 2,
                frames_per_ch: (chunk.len() / 2) as u16,
                sample_rate_hz,
                frame_index,
            };
            realtime_wire::encode_audio_frame(header, &realtime_wire::f32_to_audio_payload(kind, chunk))
        })
        .collect()
}

/// `generate` for an audio live job, called by `crate::realtime::run_live`
/// for sessions of `LiveMediaKind::Audio`. Same contract as `run_live`:
/// cancel -> `Err(Cancelled)`; `stop`, or every socket gone for
/// `idle_timeout_s`, -> `Ok(())`. `loop_mode = "feed"` steps once per queued
/// input frame; `"feedback"` (autonomous accompaniment) takes a queued
/// frame when there is one and otherwise steps without input, paced by
/// `max_fps` (0 = as fast as it runs; 25 = real time), and holds while no
/// socket listens. Every wait is bounded by `WAIT_TICK` and ends early on
/// stop, cancel, a socket, a control or input, so pacing never delays them;
/// the pacing deadline holds across those wakes. Every step pushes the `aux`
/// packet, the output frame in the session's `output_encoding`, and a
/// `stats` message, as one unit per listener (`RealtimeSession::push_step`).
pub fn run_live_audio(
    session: &RealtimeSession,
    backend: &mut dyn ContentBackend,
    cancel: &CancelToken,
    mut progress: impl FnMut(&str, u64, u64, f64),
) -> Result<(), AssetAiError> {
    let Some(audio) = session.audio() else {
        return Err(AssetAiError::Backend(format!("realtime {}: audio session without an input queue", session.job_id)));
    };
    let started = Instant::now();
    {
        let codec = session.codec_stats();
        eprintln!(
            "realtime {}: live audio session open — model {}, {} in, {} out",
            session.job_id, session.model_id, codec.input, codec.output
        );
    }
    let mut frame_index: u64 = 0;
    let mut idle_since: Option<Instant> = None;
    let mut last_step: Option<Instant> = None;
    let mut last_progress_push = Instant::now();
    let mut worker = || -> Result<(), AssetAiError> {
        loop {
            let seen = audio.wake_seq();
            cancel.check()?;
            if session.stop_requested() {
                return Ok(());
            }
            let listening = session.socket_count() > 0;
            if listening {
                idle_since = None;
            } else {
                let idle_timeout_s = session.idle_timeout_s();
                let since = *idle_since.get_or_insert_with(Instant::now);
                if idle_timeout_s > 0 && since.elapsed() >= Duration::from_secs(idle_timeout_s) {
                    return Ok(());
                }
            }
            let frame_start = Instant::now();
            let input = match session.loop_mode() {
                LoopMode::Feed => match audio.wait_frame(seen, WAIT_TICK) {
                    Some(frame) => Some(frame),
                    None => continue,
                },
                LoopMode::Feedback => {
                    if !listening {
                        // Nobody to hear it: hold (input keeps queueing) and
                        // let the idle timeout above end the session.
                        audio.wait(seen, WAIT_TICK);
                        continue;
                    }
                    // Paced: wait out the interval since the last step. Any
                    // wake re-runs the checks above and reads the rate again;
                    // the deadline itself stays.
                    let due = last_step
                        .zip(pacing_interval(session.max_fps()))
                        .and_then(|(last, interval)| last.checked_add(interval));
                    if let Some(due) = due {
                        let now = Instant::now();
                        if now < due {
                            audio.wait(seen, (due - now).min(WAIT_TICK));
                            continue;
                        }
                    }
                    audio.try_pop_frame()
                }
            };
            // Read after the frame arrived, under one lock with the pending
            // reset: a control that landed while the worker waited applies to
            // this very frame, and a seed + reset is seen whole. `None`: a
            // feedback -> feed flip raced this step, which has no input; feed
            // mode waits for some instead.
            let Some(StepSnapshot { config, loop_mode, output_encoding, reset, .. }) = session.step_snapshot(input.is_some())
            else {
                continue;
            };
            last_step = Some(frame_start);
            let (dropped, overruns) = audio.counters();
            let prep_ms = frame_start.elapsed().as_secs_f64() * 1000.0;
            cancel.check()?;
            let step = backend.live_audio_step(
                LiveAudioIn {
                    pcm_stereo: input.as_deref(),
                    sample_rate_hz: AUDIO_SAMPLE_RATE_HZ,
                    frame_index,
                    reset,
                    buffered_in_ms: audio.buffered_ms(),
                    dropped_frames: dropped,
                    overruns,
                    config: &config,
                },
                cancel,
            );
            let out = match step {
                Ok(out) => out,
                Err(e) => {
                    if !matches!(e, AssetAiError::Cancelled) {
                        session.push_bytes(realtime_wire::encode_error_message(&e.to_string()).into_bytes());
                    }
                    return Err(e);
                }
            };
            let mut messages = Vec::with_capacity(3);
            if let Some(aux_json) = out.aux_json.as_deref() {
                messages.push(realtime_wire::encode_aux_message(frame_index, aux_json));
            }
            let post_start = Instant::now();
            if let Some(kind) = audio_kind(output_encoding) {
                messages.extend(encode_output(kind, &out.pcm_stereo, out.sample_rate_hz, frame_index as u32));
            }
            let post_ms = post_start.elapsed().as_secs_f64() * 1000.0;
            let frames_out = session.frames_out.fetch_add(1, Ordering::Relaxed) + 1;
            let frames_in = session.frames_in.load(Ordering::Relaxed);
            let frame_ms = frame_start.elapsed().as_secs_f64() * 1000.0;
            let fps = if frame_ms > 0.0 { 1000.0 / frame_ms } else { 0.0 };
            messages.push(
                realtime_wire::encode_stats_message(realtime_wire::StatsMessageJson {
                    kind: String::new(),
                    frame_index,
                    fps,
                    frame_ms,
                    stage_ms: realtime_wire::StageMsJson {
                        prep: prep_ms,
                        model: out.model_ms,
                        text_encode: 0.0,
                        encode: out.encode_ms,
                        denoise: out.transformer_ms,
                        decode: out.decode_ms,
                        post: post_ms,
                    },
                    frames_in,
                    frames_out,
                    dropped: audio.counters().0,
                    codec: session.codec_stats_for(output_encoding),
                    loop_mode: loop_mode.as_str().to_string(),
                    frame_diff: None,
                })
                .into_bytes(),
            );
            session.push_step(&messages);
            if last_progress_push.elapsed() >= Duration::from_millis(100) {
                progress("live", frames_in, frames_out, fps);
                last_progress_push = Instant::now();
            }
            frame_index += 1;
        }
    };
    let result = worker();
    let elapsed = started.elapsed().as_secs_f64();
    let frames_out = session.frames_out.load(Ordering::Relaxed);
    let (dropped, overruns) = audio.counters();
    eprintln!(
        "realtime {}: audio session closed after {elapsed:.1} s — {} input packets, {frames_out} frames out \
         ({:.1} fps), {dropped} codec frames dropped in {overruns} overruns{}",
        session.job_id,
        session.frames_in.load(Ordering::Relaxed),
        if elapsed > 0.0 { frames_out as f64 / elapsed } else { 0.0 },
        match &result {
            Ok(()) => String::new(),
            Err(e) => format!(", error: {e}"),
        }
    );
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{LiveAudioOut, LiveConfig, LiveMediaKind, LiveParams};
    use crate::realtime_wire::AudioFrameHeader;
    use std::sync::{mpsc, Arc};

    fn frame(kind: AudioFrameKind, channels: u8, pairs: usize, value: f32) -> (AudioFrameHeader, Vec<u8>) {
        let header = AudioFrameHeader {
            kind,
            channels,
            frames_per_ch: pairs as u16,
            sample_rate_hz: AUDIO_SAMPLE_RATE_HZ,
            frame_index: 0,
        };
        (header, realtime_wire::f32_to_audio_payload(kind, &vec![value; pairs * channels as usize]))
    }

    #[test]
    fn audio_queue_fifo_catch_up_watermark_and_wakeups() {
        let lossless = AudioSessionChannel::new(0);
        for i in 0..5 {
            let (h, p) = frame(AudioFrameKind::F32, 2, AUDIO_CODEC_FRAME, i as f32 * 0.1);
            lossless.push_wire_frame(&h, &p).unwrap();
        }
        assert_eq!(lossless.buffered_ms(), 200.0, "five 40 ms frames queued");
        for i in 0..5 {
            let f = lossless.try_pop_frame().expect("lossless keeps every frame");
            assert_eq!(f.len(), AUDIO_CODEC_FRAME * 2);
            assert_eq!(f[0], i as f32 * 0.1, "strict FIFO");
        }
        assert!(lossless.try_pop_frame().is_none());
        assert_eq!(lossless.counters(), (0, 0), "lossless never drops");

        // Mono duplicates to stereo; partial frames wait for the rest.
        let (h, p) = frame(AudioFrameKind::Pcm16, 1, AUDIO_CODEC_FRAME / 2, 0.5);
        lossless.push_wire_frame(&h, &p).unwrap();
        assert!(lossless.try_pop_frame().is_none(), "half a frame is not a frame");
        lossless.push_wire_frame(&h, &p).unwrap();
        let f = lossless.try_pop_frame().unwrap();
        assert!(f.iter().all(|v| (*v - 0.5).abs() < 1e-4), "mono duplicated to both channels");

        // Only 48 kHz is taken live.
        let (mut h, p) = frame(AudioFrameKind::F32, 2, 4, 0.0);
        h.sample_rate_hz = 44_100;
        assert!(matches!(lossless.push_wire_frame(&h, &p), Err(AssetAiError::Params(_))));

        // 80 ms watermark: a 240 ms burst keeps the newest two codec frames.
        let bounded = AudioSessionChannel::new(80);
        let burst: Vec<f32> = (0..6 * AUDIO_CODEC_FRAME).flat_map(|i| [(i / AUDIO_CODEC_FRAME) as f32; 2]).collect();
        let h = AudioFrameHeader { kind: AudioFrameKind::F32, channels: 2, frames_per_ch: (6 * AUDIO_CODEC_FRAME) as u16, sample_rate_hz: 48_000, frame_index: 0 };
        bounded.push_wire_frame(&h, &realtime_wire::f32_to_audio_payload(AudioFrameKind::F32, &burst)).unwrap();
        assert_eq!(bounded.counters(), (4, 1), "4 stale codec frames dropped in one overrun");
        assert_eq!(bounded.try_pop_frame().unwrap()[0], 4.0, "the oldest frames went first");
        // A lower live watermark trims at once, but never below one frame.
        let (h, p) = frame(AudioFrameKind::F32, 2, 3 * AUDIO_CODEC_FRAME, 0.0);
        bounded.push_wire_frame(&h, &p).unwrap();
        bounded.set_max_queue_ms(10);
        assert_eq!(bounded.buffered_ms(), 40.0, "watermark under a codec frame keeps one");

        // Packets off the codec-frame grid at a one-frame watermark: one stray
        // pair, then whole packets. The partial tail is kept and every packet
        // still yields a frame (dropping 1920 of 1921 pairs would starve feed).
        let odd = AudioSessionChannel::new(40);
        let (h, p) = frame(AudioFrameKind::F32, 2, 1, 0.0);
        odd.push_wire_frame(&h, &p).unwrap();
        for i in 0..6 {
            let (h, p) = frame(AudioFrameKind::F32, 2, AUDIO_CODEC_FRAME, 0.1 * i as f32);
            odd.push_wire_frame(&h, &p).unwrap();
            assert!(odd.try_pop_frame().is_some(), "packet {i} yields a frame");
            assert_eq!(odd.buffered_ms(), 1.0 / 48.0, "the one-pair tail stays");
        }
        assert_eq!(odd.counters(), (0, 0), "nothing over the watermark, nothing dropped");
        for i in 0..5 {
            let (h, p) = frame(AudioFrameKind::F32, 2, AUDIO_CODEC_FRAME, i as f32);
            odd.push_wire_frame(&h, &p).unwrap();
        }
        assert_eq!(odd.counters(), (4, 4), "a backlog of 5 frames keeps the newest");
        assert!((odd.buffered_ms() - 1921.0 / 48.0).abs() < 1e-9, "one frame plus the partial tail");
        assert!(odd.try_pop_frame().is_some() && odd.try_pop_frame().is_none());

        // A wake since `seen` ends a wait at once; without one it times out.
        let seen = bounded.wake_seq();
        bounded.notify();
        let t = Instant::now();
        bounded.wait(seen, Duration::from_secs(5));
        assert!(t.elapsed() < Duration::from_secs(1), "a missed wake must not be waited out");
        let seen = bounded.wake_seq();
        let t = Instant::now();
        bounded.wait(seen, Duration::from_millis(20));
        assert!(t.elapsed() >= Duration::from_millis(15), "no wake: the wait runs its timeout");
    }

    /// Echoes its input (silence without), records resets and frame indices.
    struct EchoAudioBackend {
        seen: Arc<Mutex<Vec<(u64, bool, bool)>>>,
    }

    impl ContentBackend for EchoAudioBackend {
        fn model_id(&self) -> &str {
            "echo-audio"
        }
        fn ensure_loaded(&mut self, _ctx: &mut crate::backend::BackendCtx) -> Result<(), AssetAiError> {
            Ok(())
        }
        fn generate(
            &mut self,
            _params: &crate::backend::GenerateParams,
            _progress: crate::backend::ProgressSink,
            _cancel: &CancelToken,
        ) -> Result<Vec<crate::backend::ArtifactData>, AssetAiError> {
            Err(AssetAiError::Backend("live only".into()))
        }
        fn live_supported(&self) -> bool {
            true
        }
        fn live_media_kind(&self) -> LiveMediaKind {
            LiveMediaKind::Audio
        }
        fn live_audio_step(&mut self, frame: LiveAudioIn<'_>, _cancel: &CancelToken) -> Result<LiveAudioOut, AssetAiError> {
            self.seen.lock().unwrap().push((frame.frame_index, frame.pcm_stereo.is_some(), frame.reset));
            let pcm: Vec<f32> = frame.pcm_stereo.map_or_else(|| vec![0.0; AUDIO_CODEC_FRAME * 2], <[f32]>::to_vec);
            Ok(LiveAudioOut {
                pcm_stereo: pcm.into(),
                sample_rate_hz: frame.sample_rate_hz,
                aux_json: Some(format!("{{\"dropped\":{}}}", frame.dropped_frames)),
                model_ms: 0.1,
                encode_ms: 0.0,
                transformer_ms: 0.0,
                decode_ms: 0.0,
            })
        }
    }

    fn audio_params(loop_mode: LoopMode) -> LiveParams {
        let mut config = LiveConfig::default();
        config.audio.max_queue_ms = 0;
        LiveParams {
            model: "echo-audio".to_string(),
            config,
            loop_mode,
            input_encoding: OutputEncoding::Pcm16,
            output_encoding: OutputEncoding::Pcm16,
            max_fps: 0.0,
            idle_timeout_s: 0,
            media_kind: LiveMediaKind::Audio,
        }
    }

    #[test]
    fn run_live_audio_feeds_in_order_switches_encoding_resets_and_runs_autonomously() {
        let session = Arc::new(RealtimeSession::new("job-a".to_string(), &audio_params(LoopMode::Feed)));
        let (tx, rx) = mpsc::channel();
        session.add_socket(1, tx);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let worker = {
            let (session, seen) = (session.clone(), seen.clone());
            std::thread::spawn(move || {
                run_live_audio(&session, &mut EchoAudioBackend { seen }, &CancelToken::new(), |_, _, _, _| {})
            })
        };
        // A live listener: it reads as the steps come (a stalled one misses steps).
        let received = Mutex::new(Vec::new());
        let wait_steps = |n: usize| {
            let deadline = Instant::now() + Duration::from_secs(10);
            while seen.lock().unwrap().len() < n {
                assert!(Instant::now() < deadline, "worker stalled before {n} steps");
                received.lock().unwrap().extend(rx.try_iter());
                std::thread::sleep(Duration::from_millis(2));
            }
        };
        for i in 0..3u32 {
            let (mut h, p) = frame(AudioFrameKind::Pcm16, 2, AUDIO_CODEC_FRAME, 0.25 * i as f32);
            h.frame_index = i;
            session.handle_binary(&realtime_wire::encode_audio_frame(h, &p)).unwrap();
        }
        wait_steps(3);
        let control = |text: &str| session.handle_text(text).unwrap();
        control(r#"{"type":"control","output_encoding":"f32","reset":true}"#);
        control(r#"{"type":"control","output_encoding":"raw"}"#);
        let (h, p) = frame(AudioFrameKind::F32, 2, AUDIO_CODEC_FRAME, 0.75);
        session.handle_binary(&realtime_wire::encode_audio_frame(h, &p)).unwrap();
        wait_steps(4);
        // Autonomous: no input at all, the loop keeps stepping.
        control(r#"{"type":"control","loop_mode":"feedback"}"#);
        wait_steps(7);
        session.request_stop();
        worker.join().unwrap().unwrap();

        let steps = seen.lock().unwrap().clone();
        assert_eq!(&steps[..4], &[(0, true, false), (1, true, false), (2, true, false), (3, true, true)], "feed: one step per frame, reset on the 4th");
        assert!(steps[4..].iter().all(|s| !s.1), "feedback without input steps on silence");
        let mut kinds = Vec::new();
        let mut first_values = Vec::new();
        let (mut aux, mut stats) = (0, 0);
        let mut received = received.into_inner().unwrap();
        received.extend(rx.try_iter());
        for message in received {
            let makepad_network::http_server::WebSocketOut::TrackedBinary(bytes, _) = message else { continue };
            if realtime_wire::is_frame_message(&bytes) {
                let (h, payload) = realtime_wire::decode_audio_frame(&bytes).unwrap();
                assert_eq!((h.channels, h.frames_per_ch as usize, h.sample_rate_hz), (2, AUDIO_CODEC_FRAME, 48_000));
                kinds.push(h.kind);
                first_values.push(realtime_wire::audio_payload_to_f32(h.kind, payload)[0]);
            } else if std::str::from_utf8(&bytes).unwrap().starts_with("{\"type\":\"aux\"") {
                aux += 1;
            } else if std::str::from_utf8(&bytes).unwrap().contains("\"codec\":{\"input\":\"pcm16\"") {
                stats += 1;
            }
        }
        assert_eq!(&kinds[..4], &[AudioFrameKind::Pcm16, AudioFrameKind::Pcm16, AudioFrameKind::Pcm16, AudioFrameKind::F32], "f32 switch applies, raw is ignored");
        assert!((first_values[1] - 0.25).abs() < 1e-3 && first_values[3] == 0.75, "frames come out in input order: {first_values:?}");
        // Unpaced feedback outruns this listener's 2 ms reads, so it may miss steps
        // (MAX_AUDIO_IN_FLIGHT); every step it gets arrives whole.
        assert!(stats >= 4 && aux == stats && kinds.len() == stats, "whole steps: {aux} aux, {} frames, {stats} stats", kinds.len());
    }

    #[test]
    fn run_live_audio_paces_feedback_without_delaying_stop_or_mode_flips() {
        let session = Arc::new(RealtimeSession::new("job-p".to_string(), &audio_params(LoopMode::Feedback)));
        let (tx, rx) = mpsc::channel();
        session.add_socket(1, tx);
        // A rate whose reciprocal is no Duration: raised to the slowest paced rate, 1000 s per step.
        session.handle_text(r#"{"type":"control","max_fps":1e-300}"#).unwrap();
        assert_eq!(session.max_fps(), crate::backend::MIN_PACED_FPS);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let worker = {
            let (session, seen) = (session.clone(), seen.clone());
            std::thread::spawn(move || {
                run_live_audio(&session, &mut EchoAudioBackend { seen }, &CancelToken::new(), |_, _, _, _| {})
            })
        };
        let wait_steps = |n: usize| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while seen.lock().unwrap().len() < n {
                assert!(Instant::now() < deadline, "worker stalled before {n} steps");
                std::thread::sleep(Duration::from_millis(2));
            }
        };
        wait_steps(1);
        // Input arriving mid-interval wakes the worker but keeps the deadline.
        let (h, p) = frame(AudioFrameKind::F32, 2, AUDIO_CODEC_FRAME, 0.5);
        session.handle_binary(&realtime_wire::encode_audio_frame(h, &p)).unwrap();
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(seen.lock().unwrap().len(), 1, "paced: no second step inside the interval");
        // A flip to feed steps on the queued frame at once.
        let flipped = Instant::now();
        session.handle_text(r#"{"type":"control","loop_mode":"feed"}"#).unwrap();
        wait_steps(2);
        assert!(flipped.elapsed() < Duration::from_secs(1), "a mode flip is not held by the pacing wait");
        assert!(seen.lock().unwrap()[1].1, "the feed step took the queued frame");
        // Back to feedback: the deadline from the last step holds; stop still ends it at once.
        session.handle_text(r#"{"type":"control","loop_mode":"feedback"}"#).unwrap();
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(seen.lock().unwrap().len(), 2);
        let stopped = Instant::now();
        session.request_stop();
        worker.join().unwrap().unwrap();
        assert!(stopped.elapsed() < Duration::from_secs(1), "stop is not held by the pacing wait");
        drop(rx);
    }
}
