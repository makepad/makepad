//! The audio callbacks' halves of a call. [`VoiceIn`] lives in the app's audio input callback: it
//! frames, gates and encodes the microphone and queues the frames for the network worker.
//! [`VoiceOut`] lives in the audio output callback: it plays every peer's jitter buffer and adds
//! the mix into the device block. The callbacks pass voice frames through an atomic ring and
//! exchange peer sets with the network worker through two atomic slots.

use crate::aec::{AecProcessor, RenderRefRing, AEC_BLOCK, AEC_SAMPLE_RATE, RENDER_RING_CAP};
use crate::wire::{stream, voice_flags};
use makepad_opus::{packet, Bandwidth, Channels, Decoder, Encoder, EncoderConfig, FrameSize};
use makepad_teamtalk::jitter::{JitterRing, Playout};
use makepad_teamtalk::resample::Resampler;
use makepad_teamtalk::{Framer, FramerConfig, PlayoutConfig, INTERNAL_RATE};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use super::{handoff::Handoff, PeerId};

/// The microphone and echo canceller's working rate.
pub const VOICE_RATE: f64 = 16_000.0;
/// Samples per voice frame: 20 ms.
pub const VOICE_FRAME: usize = 320;
const OPUS_FRAME: usize = FrameSize::Ms20 as usize;
const BITRATE: u32 = 32_000;
pub(crate) const VOICE_PAYLOAD: usize = BITRATE as usize * OPUS_FRAME / (8 * makepad_opus::RATE as usize);
/// Frames the input ring holds: 1.28 s, far beyond any wake of the network worker. A frame that
/// finds it full is dropped and counted (voice that late is useless to play).
const QUEUE: usize = 64;
/// A slot's payload room in 64-bit words.
const WORDS: usize = 32;
/// The longest run the output callback renders at once; longer blocks go in pieces.
const CHUNK: usize = 1024;
/// A backlog beyond twice the 64 ms burst slack indicates a gap in capture.
const CAPTURE_GAP_SAMPLES: usize = 128 * AEC_SAMPLE_RATE / 1000;

/// A participant's voice marks, written by whichever callback hears them, read by the UI.
#[derive(Default)]
pub struct VoiceMarks {
    pub(super) standby_us: AtomicU64,
    level: AtomicU32,
    talking: AtomicBool,
}

impl VoiceMarks {
    /// The voice's level, 0 to 1 (the RMS of the last frame or block heard).
    pub fn level(&self) -> f32 {
        f32::from_bits(self.level.load(Ordering::Relaxed))
    }

    pub fn talking(&self) -> bool {
        self.talking.load(Ordering::Relaxed)
    }

    fn set(&self, level: f32, talking: bool) {
        self.level.store(level.to_bits(), Ordering::Relaxed);
        self.talking.store(talking, Ordering::Relaxed);
    }
}

/// Playback controls for one audio stream from one participant.
pub struct SourceLevel {
    gain: AtomicU32,
    muted: AtomicBool,
}

impl Default for SourceLevel {
    fn default() -> Self {
        Self { gain: AtomicU32::new(1.0f32.to_bits()), muted: AtomicBool::new(false) }
    }
}

impl SourceLevel {
    pub fn set_gain(&self, gain: f32) {
        self.gain.store(gain.max(0.0).to_bits(), Ordering::Relaxed);
    }

    pub fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Relaxed);
    }

    fn volume(&self) -> f32 {
        let gain = f32::from_bits(self.gain.load(Ordering::Relaxed));
        if self.muted.load(Ordering::Relaxed) { 0.0 } else { gain }
    }
}

/// Net publishes the control when the first frame arrives. Polling the UI is unnecessary.
#[derive(Default)]
pub(super) struct AudioLevels {
    voice: OnceLock<Arc<SourceLevel>>,
}

impl AudioLevels {
    pub(super) fn slot(&self, stream: u8) -> Option<&OnceLock<Arc<SourceLevel>>> {
        match stream {
            stream::VOICE => Some(&self.voice),
            _ => None,
        }
    }
}

fn rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    (samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32).sqrt().min(1.0)
}

struct Slot {
    /// seq (32 bits) | flags (8) | payload length (16)
    meta: AtomicU64,
    capture_us: AtomicU64,
    words: [AtomicU64; WORDS],
}

/// The ring between the input callback (the only writer) and the network worker (the only
/// reader). Its slots are atomics, so it needs no `unsafe`: the head's release store publishes a
/// slot's contents, the tail's release store gives the slot back.
struct VoiceQueue {
    soft_muted: Arc<AtomicBool>,
    loss: AtomicU8,
    tap_on: AtomicBool,
    tap: OnceLock<TapRing>,
    slots: Box<[Slot]>,
    head: AtomicUsize,
    tail: AtomicUsize,
    dropped: AtomicU64,
}

/// One voice frame as the network worker takes it from the ring.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VoiceFrame {
    pub seq: u32,
    pub flags: u8,
    pub capture_us: u64,
}

impl VoiceQueue {
    fn new(soft_muted: Arc<AtomicBool>) -> Self {
        let slot = || Slot { meta: AtomicU64::new(0), capture_us: AtomicU64::new(0), words: std::array::from_fn(|_| AtomicU64::new(0)) };
        VoiceQueue { soft_muted, loss: 0.into(), tap_on: AtomicBool::new(false), tap: OnceLock::new(), slots: (0..QUEUE).map(|_| slot()).collect(), head: AtomicUsize::new(0), tail: AtomicUsize::new(0), dropped: AtomicU64::new(0) }
    }

    fn push(&self, frame: VoiceFrame, payload: &[u8]) {
        let head = self.head.load(Ordering::Relaxed);
        if payload.len() > WORDS * 8 || head.wrapping_sub(self.tail.load(Ordering::Acquire)) >= QUEUE {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let slot = &self.slots[head % QUEUE];
        for (word, bytes) in slot.words.iter().zip(payload.chunks(8)) {
            let mut b = [0u8; 8];
            b[..bytes.len()].copy_from_slice(bytes);
            word.store(u64::from_le_bytes(b), Ordering::Relaxed);
        }
        let meta = u64::from(frame.seq) << 32 | u64::from(frame.flags) << 16 | payload.len() as u64;
        slot.meta.store(meta, Ordering::Relaxed);
        slot.capture_us.store(frame.capture_us, Ordering::Relaxed);
        self.head.store(head.wrapping_add(1), Ordering::Release);
    }

    fn pop(&self, payload: &mut Vec<u8>) -> Option<VoiceFrame> {
        if self.soft_muted.load(Ordering::Acquire) {
            // Discard any pre-mute backlog on the consumer side of the SPSC ring.
            self.tail.store(self.head.load(Ordering::Acquire), Ordering::Release);
            return None
        }
        let tail = self.tail.load(Ordering::Relaxed);
        if tail == self.head.load(Ordering::Acquire) {
            return None;
        }
        let slot = &self.slots[tail % QUEUE];
        let meta = slot.meta.load(Ordering::Relaxed);
        let len = (meta & 0xffff) as usize;
        payload.clear();
        for word in &slot.words[..len.div_ceil(8)] {
            payload.extend_from_slice(&word.load(Ordering::Relaxed).to_le_bytes());
        }
        payload.truncate(len);
        let frame = VoiceFrame { seq: (meta >> 32) as u32, flags: (meta >> 16) as u8, capture_us: slot.capture_us.load(Ordering::Relaxed) };
        self.tail.store(tail.wrapping_add(1), Ordering::Release);
        Some(frame)
    }
}

/// Flags and capture time of one frame after gating and mute.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TapFrame {
    pub silent: bool,
    pub talk_start: bool,
    pub capture_us: u64,
}

struct TapSlot {
    samples: [AtomicU32; VOICE_FRAME],
    flags: AtomicU8,
    capture_us: AtomicU64,
}

// Over two seconds of microphone frames. A slow transcriber cannot stall the call.
const TAP_FRAMES: usize = 128;

struct TapRing {
    slots: Box<[TapSlot]>,
    head: AtomicUsize,
    tail: AtomicUsize,
    dropped: AtomicU64,
}

impl TapRing {
    fn new() -> Self {
        let slots = (0..TAP_FRAMES).map(|_| TapSlot {
            samples: std::array::from_fn(|_| AtomicU32::new(0)),
            flags: 0.into(),
            capture_us: 0.into(),
        }).collect();
        Self { slots, head: 0.into(), tail: 0.into(), dropped: 0.into() }
    }

    fn push(&self, f: &makepad_teamtalk::Frame<'_>, flags: u8) {
        self.push_samples(f.samples, flags, f.capture_us);
    }

    /// The single writer's side: one frame of up to VOICE_FRAME samples (none for silence).
    fn push_samples(&self, samples: &[f32], flags: u8, capture_us: u64) {
        let head = self.head.load(Ordering::Relaxed);
        if head.wrapping_sub(self.tail.load(Ordering::Acquire)) >= TAP_FRAMES {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let slot = &self.slots[head % TAP_FRAMES];
        for (word, sample) in slot.samples.iter().zip(samples) {
            word.store(sample.to_bits(), Ordering::Relaxed);
        }
        slot.flags.store(flags, Ordering::Relaxed);
        slot.capture_us.store(capture_us, Ordering::Relaxed);
        self.head.store(head.wrapping_add(1), Ordering::Release);
    }

    /// The single reader's side: the frame at `next`, if the writer has published it.
    fn read(&self, next: &mut usize, samples: &mut Vec<f32>) -> Option<TapFrame> {
        samples.clear();
        if *next == self.head.load(Ordering::Acquire) {
            return None;
        }
        let slot = &self.slots[*next % TAP_FRAMES];
        let flags = slot.flags.load(Ordering::Relaxed);
        let frame = TapFrame {
            silent: flags & voice_flags::SILENT != 0,
            talk_start: flags & voice_flags::TALK_START != 0,
            capture_us: slot.capture_us.load(Ordering::Relaxed),
        };
        if !frame.silent {
            samples.extend(slot.samples.iter().map(|word| f32::from_bits(word.load(Ordering::Relaxed))));
        }
        *next = next.wrapping_add(1);
        self.tail.store(*next, Ordering::Release);
        Some(frame)
    }
}

/// The transcriber's end of the local microphone, after the call's gate and mute.
/// Each frame spans 20 ms at 16 kHz. The control thread can switch it off while the reader works.
pub struct TranscriptTap {
    queue: Arc<VoiceQueue>,
    // Only pop takes this lock. Sharing the tap to toggle it never locks the callback or the UI.
    next: Mutex<usize>,
}

impl TranscriptTap {
    /// Enables or disables writing new microphone frames. Initially off.
    pub fn set_on(&self, on: bool) {
        self.queue.tap_on.store(on, Ordering::Release);
    }

    /// Clears `samples`, then fills it with VOICE_FRAME samples for speech or none for silence.
    pub fn pop(&self, samples: &mut Vec<f32>) -> Option<TapFrame> {
        samples.clear();
        let ring = self.queue.tap.get()?;
        ring.read(&mut self.next.lock().unwrap_or_else(|e| e.into_inner()), samples)
    }

    /// Frames the callback dropped because the tap was full.
    pub fn dropped(&self) -> u64 {
        self.queue.tap.get().unwrap().dropped.load(Ordering::Relaxed)
    }
}

impl Drop for TranscriptTap {
    fn drop(&mut self) {
        self.set_on(false);
    }
}

/// One remote voice's 16 kHz transcript ring and switch. The sound worker is its only writer, the
/// newest [`PeerTranscriptTap`] its only reader. It exists only once remote transcription was
/// switched on for this voice: a call that never transcribes allocates none.
pub(super) struct PeerTap {
    on: AtomicBool,
    /// The reader that owns the switch; an older reader dropped late leaves a newer one on.
    reader: AtomicU64,
    ring: TapRing,
}

impl PeerTap {
    pub(super) fn new() -> Self {
        Self { on: AtomicBool::new(false), reader: AtomicU64::new(0), ring: TapRing::new() }
    }

    pub(super) fn is_on(&self) -> bool { self.on.load(Ordering::Acquire) }

    /// Stops writing at once, whichever reader holds the tap.
    pub(super) fn switch_off(&self) { self.on.store(false, Ordering::Release); }
}

/// The transcriber's end of one remote participant's decoded voice: 20 ms frames of 320 samples
/// at 16 kHz, filtered and decimated from the 48 kHz decoder output. Same ring as the local
/// [`TranscriptTap`]; a slow reader loses frames (counted), never stalls the call.
pub struct PeerTranscriptTap {
    tap: Arc<PeerTap>,
    reader: u64,
    next: Mutex<usize>,
}

impl PeerTranscriptTap {
    /// A new reader of `tap`, switched on, starting at the newest frame: frames from an earlier
    /// stretch of transcription never reach it.
    pub(super) fn open(tap: &Arc<PeerTap>) -> Self {
        let reader = tap.reader.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
        let head = tap.ring.head.load(Ordering::Acquire);
        tap.ring.tail.store(head, Ordering::Release);
        tap.on.store(true, Ordering::Release);
        Self { tap: tap.clone(), reader, next: Mutex::new(head) }
    }

    fn current(&self) -> bool { self.tap.reader.load(Ordering::Acquire) == self.reader }

    /// Enables or disables writing this peer's frames. A reader replaced by a newer one has no say.
    pub fn set_on(&self, on: bool) {
        if self.current() { self.tap.on.store(on, Ordering::Release); }
    }

    /// Clears `samples`, then fills it with VOICE_FRAME samples for speech or none for silence.
    pub fn pop(&self, samples: &mut Vec<f32>) -> Option<TapFrame> {
        self.tap.ring.read(&mut self.next.lock().unwrap_or_else(|e| e.into_inner()), samples)
    }

    /// Frames the sound worker dropped because this tap was full.
    pub fn dropped(&self) -> u64 {
        self.tap.ring.dropped.load(Ordering::Relaxed)
    }
}

impl Drop for PeerTranscriptTap {
    fn drop(&mut self) {
        self.set_on(false);
    }
}

/// Half-width of the decimation filter; it spans 2 * DECIMATE_HALF + 1 = 7 taps.
const DECIMATE_HALF: usize = 3;
/// A symmetric 7-tap low-pass (Hann-windowed sinc, cut-off 7 kHz at 48 kHz, unity DC gain):
/// the centre tap, then the pairs at distance 1, 2 and 3.
const DECIMATE_TAPS: [f32; DECIMATE_HALF + 1] = [0.328_21, 0.242_68, 0.086_52, 0.006_70];

/// 48 kHz to 16 kHz, 3:1, with the filter's last six inputs carried across frames.
#[derive(Default)]
struct Decimator {
    history: [f32; 2 * DECIMATE_HALF],
    /// The history holds real audio (not zeros from a reset).
    warm: bool,
}

impl Decimator {
    fn reset(&mut self) {
        self.history = [0.0; 2 * DECIMATE_HALF];
        self.warm = false;
    }

    /// One decoded frame (960 samples) into one tap frame (320 samples). O(1) per sample: seven
    /// multiply-adds per output.
    fn run(&mut self, input: &[f32; OPUS_FRAME], out: &mut [f32; VOICE_FRAME]) {
        const H: usize = 2 * DECIMATE_HALF;
        let mut buf = [0.0f32; OPUS_FRAME + H];
        buf[..H].copy_from_slice(&self.history);
        buf[H..].copy_from_slice(input);
        for (m, y) in out.iter_mut().enumerate() {
            let c = 3 * m + DECIMATE_HALF;
            let mut acc = DECIMATE_TAPS[0] * buf[c];
            for (k, h) in DECIMATE_TAPS.iter().enumerate().skip(1) {
                acc += h * (buf[c - k] + buf[c + k]);
            }
            *y = acc;
        }
        self.history.copy_from_slice(&buf[OPUS_FRAME..]);
        self.warm = true;
    }
}

/// The network worker's end of the input ring.
pub struct VoiceFrames {
    queue: Arc<VoiceQueue>,
}

impl VoiceFrames {
    pub(super) fn set_expected_loss(&self, percent: u8) {
        self.queue.loss.store(percent, Ordering::Relaxed);
    }

    /// Prepares a transcription reader off the audio thread, once for this source.
    pub fn transcript_tap(&mut self) -> Option<TranscriptTap> {
        if self.queue.tap.get().is_some() {
            return None;
        }
        self.queue.tap.set(TapRing::new()).ok()?;
        Some(TranscriptTap { queue: self.queue.clone(), next: Mutex::new(0) })
    }

    /// The next frame, its encoded payload in `payload` (empty for a silent frame).
    pub fn pop(&self, payload: &mut Vec<u8>) -> Option<VoiceFrame> {
        self.queue.pop(payload)
    }

    /// Frames the input callback dropped because the ring was full.
    pub fn dropped(&self) -> u64 {
        self.queue.dropped.load(Ordering::Relaxed)
    }
}

/// The capture side of the render hand-off, including any partial 4 ms block.
struct RenderDrain {
    ring: Arc<RenderRefRing>,
    last_overflows: u64,
    last_paused_overflows: u64,
    last_reset_epoch: u64,
    scratch: [f32; 512],
    buf: [f32; AEC_BLOCK],
    fill: usize,
}

impl RenderDrain {
    fn new(ring: Arc<RenderRefRing>) -> Self {
        Self {
            ring, last_overflows: 0, last_paused_overflows: 0, last_reset_epoch: 0,
            scratch: [0.0; 512], buf: [0.0; AEC_BLOCK], fill: 0,
        }
    }

    fn has_gap(&self) -> bool {
        self.ring.overflows() != self.last_overflows
            || self.ring.paused_overflows() != self.last_paused_overflows
            || self.ring.reset_epoch() != self.last_reset_epoch
            || self.ring.available() > CAPTURE_GAP_SAMPLES
    }

    fn reset(&mut self) {
        // Leave concurrent reset requests pending and absorb losses on the discarded backlog.
        self.last_reset_epoch = self.ring.reset_epoch();
        self.ring.discard();
        self.last_overflows = self.ring.overflows();
        self.last_paused_overflows = self.ring.paused_overflows();
        self.fill = 0;
    }

    fn feed(&mut self, processor: &mut AecProcessor) {
        if self.has_gap() {
            self.reset();
            processor.reset();
        }
        for _ in 0..RENDER_RING_CAP / self.scratch.len() {
            let n = self.ring.pop_into(&mut self.scratch);
            let mut pos = 0;
            while pos < n {
                let take = (AEC_BLOCK - self.fill).min(n - pos);
                self.buf[self.fill..self.fill + take].copy_from_slice(&self.scratch[pos..pos + take]);
                pos += take;
                self.fill += take;
                if self.fill == AEC_BLOCK {
                    processor.feed_render(&self.buf);
                    self.fill = 0;
                }
            }
            if n < self.scratch.len() { break; }
        }
    }
}

struct AecCapture {
    near_resampler: Resampler,
    render: RenderDrain,
    processor: AecProcessor,
    near_buf: [f32; AEC_BLOCK],
    near_fill: usize,
    near_block_us: u64,
    last_rate: f64,
}

impl AecCapture {
    fn new(ring: Arc<RenderRefRing>) -> Self {
        Self {
            near_resampler: Resampler::new(),
            render: RenderDrain::new(ring),
            processor: AecProcessor::new(), near_buf: [0.0; AEC_BLOCK], near_fill: 0, near_block_us: 0,
            last_rate: 0.0,
        }
    }

    fn reset(&mut self) {
        self.near_resampler.reset();
        self.near_fill = 0;
        self.render.reset();
        self.processor.reset();
    }

    fn push(&mut self, rate: f64, samples: impl Iterator<Item = f32>, block_us: u64, muted: bool,
            mut framed: impl FnMut(&[f32; AEC_BLOCK], u64)) {
        let rate = rate.max(1000.0);
        let mut samples = samples.peekable();
        if samples.peek().is_none() { return; }
        let rate_changed = self.last_rate != 0.0 && (rate - self.last_rate).abs() > 1.0;
        if rate_changed || self.render.has_gap() {
            self.reset();
        }
        self.last_rate = rate;
        if !muted { self.render.ring.note_capture_active(); }
        self.near_resampler.set_ratio(rate, VOICE_RATE, 0.0);
        for (i, x) in samples.enumerate() {
            self.near_resampler.push(if muted { 0.0 } else { x }, |y| {
                if self.near_fill == 0 {
                    self.near_block_us = block_us.saturating_add((i as f64 * 1e6 / rate).round() as u64);
                }
                self.near_buf[self.near_fill] = y;
                self.near_fill += 1;
                if self.near_fill == AEC_BLOCK {
                    self.render.feed(&mut self.processor);
                    if muted {
                        self.processor.process_muted();
                        self.near_buf.fill(0.0);
                    } else {
                        self.processor.process_capture(&mut self.near_buf);
                    }
                    framed(&self.near_buf, self.near_block_us);
                    self.near_fill = 0;
                }
            });
        }
    }
}

/// The input callback's half: `Send`, not `Clone`. Move it into the audio input closure.
pub struct VoiceIn {
    aec: Option<Box<AecCapture>>,
    framer: Framer,
    encoder: VoiceEncoder,
    payload: Vec<u8>,
    queue: Arc<VoiceQueue>,
    marks: Arc<VoiceMarks>,
    muted: Arc<AtomicBool>,
    clock: Instant,
}

/// The input callback's half and the network worker's end of its ring. `clock` is the call's
/// media clock (capture times are µs since it); `muted` is read at every block.
pub fn voice_in(clock: Instant, muted: Arc<AtomicBool>, marks: Arc<VoiceMarks>) -> (VoiceIn, VoiceFrames) {
    voice_in_with_aec(clock, muted, marks, None)
}

pub fn voice_in_with_aec(clock: Instant, muted: Arc<AtomicBool>, marks: Arc<VoiceMarks>, render_ref: Option<Arc<RenderRefRing>>) -> (VoiceIn, VoiceFrames) {
    voice_in_gated(clock, muted, marks, render_ref, Arc::default())
}

pub(super) fn voice_in_gated(clock: Instant, muted: Arc<AtomicBool>, marks: Arc<VoiceMarks>, render_ref: Option<Arc<RenderRefRing>>,
    soft_muted: Arc<AtomicBool>) -> (VoiceIn, VoiceFrames) {
    let aec = render_ref.map(|ring| Box::new(AecCapture::new(ring)));
    let queue = Arc::new(VoiceQueue::new(soft_muted));
    let framer = Framer::new(FramerConfig { out_rate: VOICE_RATE, frame_samples: VOICE_FRAME, gate_threshold_rms: 0.01, gate_hangover_ms: 200 })
        .expect("the voice frame size is valid");
    let input = VoiceIn { aec, framer, encoder: VoiceEncoder::new(), payload: Vec::with_capacity(WORDS * 8), queue: queue.clone(), marks, muted, clock };
    (input, VoiceFrames { queue })
}

impl VoiceIn {
    /// The clock at the first sample of a block of `frames` that just arrived.
    fn block_us(&self, rate: f64, frames: usize) -> u64 {
        let now = super::elapsed_us(self.clock);
        now.saturating_sub((frames as f64 * 1e6 / rate.max(1.0)) as u64)
    }

    // Standby samples never enter a resampler or partial encoder frame, even across unmute.
    fn meter_only(&mut self, rate: f64, mono: impl ExactSizeIterator<Item = f32>) {
        let n = mono.len();
        if n == 0 { return }
        let level = (mono.map(|x| x * x).sum::<f32>() / n as f32).sqrt().min(1.0);
        self.marks.set(level, false);
        self.marks.standby_us.fetch_add((n as f64 * 1e6 / rate.max(1.0)).round() as u64, Ordering::Relaxed);
        self.encoder.restart = true;
    }

    fn begin(&mut self) -> bool {
        let muted = self.muted.load(Ordering::Acquire);
        self.framer.set_muted(muted);
        muted
    }

    pub fn push_mono(&mut self, rate: f64, samples: &[f32]) {
        if self.queue.soft_muted.load(Ordering::Acquire) {
            self.meter_only(rate, samples.iter().copied());
            return
        }
        let muted = self.begin();
        let block_us = self.block_us(rate, samples.len());
        let (encoder, payload, queue, marks) = (&mut self.encoder, &mut self.payload, &*self.queue, &*self.marks);
        let mut send = |f: &makepad_teamtalk::Frame<'_>| emit(encoder, payload, queue, marks, f);
        if let Some(aec) = &mut self.aec {
            aec.push(rate, samples.iter().copied(), block_us, muted, |block, us| self.framer.push_mono(VOICE_RATE, block, us, &mut send));
        } else {
            self.framer.push_mono(rate, samples, block_us, &mut send);
        }
    }

    /// A channel-major block (`AudioBuffer`'s layout), folded to mono.
    pub fn push_planar(&mut self, rate: f64, frames: usize, channels: usize, data: &[f32]) {
        if self.queue.soft_muted.load(Ordering::Acquire) {
            let channels = channels.max(1);
            if frames > data.len() / channels { return }
            self.meter_only(rate, (0..frames).map(|i| (0..channels).map(|c| data[c * frames + i]).sum::<f32>() / channels as f32));
            return
        }
        let muted = self.begin();
        let block_us = self.block_us(rate, frames);
        let (encoder, payload, queue, marks) = (&mut self.encoder, &mut self.payload, &*self.queue, &*self.marks);
        let mut send = |f: &makepad_teamtalk::Frame<'_>| emit(encoder, payload, queue, marks, f);
        if let Some(aec) = &mut self.aec {
            let channels = channels.max(1);
            if frames > data.len() / channels { return; }
            let scale = 1.0 / channels as f32;
            let mono = (0..frames).map(|i| (0..channels).map(|c| data[c * frames + i]).sum::<f32>() * scale);
            aec.push(rate, mono, block_us, muted, |block, us| self.framer.push_mono(VOICE_RATE, block, us, &mut send));
        } else {
            self.framer.push_planar(rate, frames, channels, data, block_us, &mut send);
        }
    }

    pub fn push_interleaved(&mut self, rate: f64, channels: usize, data: &[f32]) {
        if self.queue.soft_muted.load(Ordering::Acquire) {
            let channels = channels.max(1);
            self.meter_only(rate, data.chunks_exact(channels).map(|s| s.iter().sum::<f32>() / channels as f32));
            return
        }
        let muted = self.begin();
        let block_us = self.block_us(rate, data.len() / channels.max(1));
        let (encoder, payload, queue, marks) = (&mut self.encoder, &mut self.payload, &*self.queue, &*self.marks);
        let mut send = |f: &makepad_teamtalk::Frame<'_>| emit(encoder, payload, queue, marks, f);
        if let Some(aec) = &mut self.aec {
            let channels = channels.max(1);
            let scale = 1.0 / channels as f32;
            let mono = data.chunks_exact(channels).map(|s| s.iter().sum::<f32>() * scale);
            aec.push(rate, mono, block_us, muted, |block, us| self.framer.push_mono(VOICE_RATE, block, us, &mut send));
        } else {
            self.framer.push_interleaved(rate, channels, data, block_us, &mut send);
        }
    }
}

/// The state of one microphone, constructed before installing its callback.
pub(crate) struct VoiceEncoder {
    up: Resampler,
    pcm: [f32; OPUS_FRAME],
    opus: Box<Encoder>,
    restart: bool,
    loss: u8,
}

impl VoiceEncoder {
    pub(crate) fn new() -> Self {
        let mut up = Resampler::new();
        up.set_ratio(VOICE_RATE, INTERNAL_RATE, 0.0);
        let opus = Encoder::new(EncoderConfig {
            channels: Channels::Mono, bandwidth: Bandwidth::Wide, frame: FrameSize::Ms20, bitrate: BITRATE,
        });
        Self { up, pcm: [0.0; OPUS_FRAME], opus: Box::new(opus), restart: true, loss: 0 }
    }

    pub(crate) fn encode(&mut self, samples: &[f32], loss: u8, payload: &mut Vec<u8>) -> u8 {
        if self.loss != loss {
            self.opus.set_loss_percent(loss);
            self.loss = loss;
        }
        if samples.is_empty() {
            payload.clear();
            self.restart = true;
            return voice_flags::SILENT;
        }
        let start = std::mem::take(&mut self.restart);
        if start {
            self.up.reset();
            self.opus.reset();
        }
        let mut n = 0;
        for &s in samples {
            self.up.push(s, |x| { self.pcm[n] = x; n += 1; });
        }
        debug_assert_eq!(n, OPUS_FRAME);
        payload.resize(VOICE_PAYLOAD, 0);
        let len = self.opus.encode(&self.pcm, payload);
        payload.truncate(len);
        if start { voice_flags::TALK_START } else { 0 }
    }
}

fn emit(encoder: &mut VoiceEncoder, payload: &mut Vec<u8>, queue: &VoiceQueue, marks: &VoiceMarks, f: &makepad_teamtalk::Frame<'_>) {
    if queue.soft_muted.load(Ordering::Acquire) { return }
    // A gate can reopen immediately after its voiced, faded closing frame.
    encoder.restart |= f.talk_start;
    let flags = encoder.encode(f.samples, queue.loss.load(Ordering::Relaxed), payload);
    marks.set(rms(f.samples), !f.silent);
    if queue.tap_on.load(Ordering::Acquire) {
        queue.tap.get().unwrap().push(f, flags);
    }
    queue.push(VoiceFrame { seq: f.seq, flags, capture_us: f.capture_us }, payload);
}

/// Outcome of processing a voice datagram, independent of the speaker's own playout counters.
#[derive(Default, Debug, PartialEq, Eq)]
pub struct VoiceDecode {
    pub late: bool,
    pub bad: bool,
    pub concealed: u32,
}

/// Owned by the sound worker for the lifetime of one received microphone stream.
pub struct VoiceDecoder {
    opus: Box<Decoder>,
    next: Option<u32>,
    voiced: bool,
    pcm: [f32; OPUS_FRAME],
    slot: [i16; OPUS_FRAME],
    /// Runs only while a transcript tap is on for this voice.
    decimator: Decimator,
    tapped: [f32; VOICE_FRAME],
}

impl Default for VoiceDecoder {
    fn default() -> Self {
        Self { opus: Box::new(Decoder::new(Channels::Mono)), next: None, voiced: false,
            pcm: [0.0; OPUS_FRAME], slot: [0; OPUS_FRAME], decimator: Decimator::default(), tapped: [0.0; VOICE_FRAME] }
    }
}

/// Where the sound worker copies one voice for transcription, and the time it stamps on it.
pub(super) struct TapWrite<'a> {
    pub tap: &'a PeerTap,
    pub now_us: u64,
}

impl VoiceDecoder {
    fn write_pcm(&mut self, ring: &JitterRing, bridge_ring: Option<&JitterRing>, tap: Option<&TapWrite>, seq: u32, flags: u8) {
        for (slot, &sample) in self.slot.iter_mut().zip(&self.pcm) {
            *slot = (sample * 32768.0).round().clamp(-32768.0, 32767.0) as i16;
        }
        ring.insert(seq, &self.slot, false);
        if let Some(bridge) = bridge_ring { bridge.insert(seq, &self.slot, false); }
        if let Some(t) = tap {
            if flags & voice_flags::TALK_START != 0 { self.decimator.reset(); }
            self.decimator.run(&self.pcm, &mut self.tapped);
            t.tap.ring.push_samples(&self.tapped, flags & voice_flags::TALK_START, t.now_us);
        }
    }

    pub fn insert(&mut self, ring: &JitterRing, seq: u32, flags: u8, payload: &[u8]) -> VoiceDecode {
        self.insert_with_bridge(ring, None, seq, flags, payload)
    }

    pub(super) fn insert_with_bridge(&mut self, ring: &JitterRing, bridge_ring: Option<&JitterRing>,
        seq: u32, flags: u8, payload: &[u8]) -> VoiceDecode {
        self.insert_with_tap(ring, bridge_ring, None, seq, flags, payload)
    }

    /// As [`VoiceDecoder::insert_with_bridge`], also copying the decoded voice at 16 kHz into a
    /// transcript tap when one is on. With no tap the filter does no work and keeps no history.
    pub(super) fn insert_with_tap(&mut self, ring: &JitterRing, bridge_ring: Option<&JitterRing>, tap: Option<TapWrite>,
        seq: u32, flags: u8, payload: &[u8]) -> VoiceDecode {
        let tap = tap.as_ref();
        if tap.is_none() && self.decimator.warm { self.decimator.reset(); }
        let next = self.next.unwrap_or(seq);
        let gap = seq.wrapping_sub(next) as i32;
        let mut result = VoiceDecode::default();
        if gap < 0 {
            result.late = true;
            return result;
        }
        self.next = Some(seq.wrapping_add(1));
        let silent = flags & voice_flags::SILENT != 0;
        if !silent && !packet::parse(payload).is_ok_and(|p|
            !p.toc.stereo && usize::from(p.toc.frame) == OPUS_FRAME && p.frames().len() == 1) {
            self.opus.reset();
            self.voiced = false;
            result.bad = true;
            return result;
        }
        if flags & voice_flags::TALK_START != 0 || (silent && self.voiced) || gap > 3 {
            self.opus.reset();
        }
        if self.voiced && (1..=3).contains(&gap) {
            for i in 0..gap as u32 {
                self.opus.conceal(OPUS_FRAME, &mut self.pcm);
                self.write_pcm(ring, bridge_ring, tap, next.wrapping_add(i), 0);
            }
            result.concealed = gap as u32;
        }
        self.voiced = !silent;
        if silent {
            ring.insert(seq, &self.slot, true);
            if let Some(bridge) = bridge_ring { bridge.insert(seq, &self.slot, true); }
            if let Some(t) = tap {
                self.decimator.reset();
                t.tap.ring.push_samples(&[], voice_flags::SILENT, t.now_us);
            }
        } else if self.opus.decode(payload, &mut self.pcm) == Ok(OPUS_FRAME) {
            self.write_pcm(ring, bridge_ring, tap, seq, flags);
        } else {
            self.opus.reset();
            self.voiced = false;
            result.bad = true;
        }
        result
    }
}

fn playout_config() -> PlayoutConfig {
    PlayoutConfig { default_frame: VOICE_FRAME * 3, ..Default::default() }
}

struct MixPeer {
    peer: PeerId,
    stream: u8,
    level: Arc<SourceLevel>,
    ring: Arc<JitterRing>,
    playout: Playout,
    marks: Arc<VoiceMarks>,
}

/// The peers the output callback plays. A new one is built off the audio thread, whole.
pub struct Mix {
    peers: Vec<MixPeer>,
}

struct Mailbox {
    incoming: Handoff<Mix>,
    returned: Handoff<Mix>,
}

/// The output callback's half: `Send`. Move it into the audio output closure.
pub struct VoiceOut {
    mix: Box<Mix>,
    mailbox: Arc<Mailbox>,
    /// A replaced mix the return slot had no room for yet. It goes back before a new one is taken.
    give_back: Option<Box<Mix>>,
    scratch: [f32; CHUNK],
    sum: [f32; CHUNK],
}

/// The network worker's control of the output callback's peers.
pub struct MixControl {
    mailbox: Arc<Mailbox>,
    pending: Option<Box<Mix>>,
}

pub fn voice_out() -> (VoiceOut, MixControl) {
    let mailbox = Arc::new(Mailbox { incoming: Handoff::new(), returned: Handoff::new() });
    let out = VoiceOut { mix: Box::new(Mix { peers: Vec::new() }), mailbox: mailbox.clone(),
        give_back: None, scratch: [0.0; CHUNK], sum: [0.0; CHUNK] };
    (out, MixControl { mailbox, pending: None })
}

impl MixControl {
    /// The peers to play from now on. Each one's playout is fresh here; a peer the callback already
    /// plays keeps its own (the callback moves it across), so its voice carries on.
    pub fn set(&mut self, peers: impl IntoIterator<Item = (PeerId, u8, Arc<JitterRing>, Arc<VoiceMarks>, Arc<SourceLevel>)>) {
        let peers = peers.into_iter().map(|(peer, stream, ring, marks, level)| MixPeer { peer, stream, level, ring, playout: Playout::new(playout_config()), marks }).collect();
        self.pending = Some(Box::new(Mix { peers }));
        self.tick();
    }

    /// Call at every wake: frees what the callback gave back, and hands over a pending set.
    pub fn tick(&mut self) {
        drop(self.mailbox.returned.swap(None));
        if let Some(pending) = self.pending.take() {
            drop(self.mailbox.incoming.swap(Some(pending)));
        }
    }
}

impl VoiceOut {
    pub(super) fn received_ring(&mut self, peer: PeerId, stream: u8) -> Option<&JitterRing> {
        self.take_new_mix();
        let p = self.mix.peers.iter().find(|p| p.peer == peer && p.stream == stream)?;
        p.ring.is_synced().then_some(&p.ring)
    }

    pub(super) fn received_seq(&mut self, peer: PeerId, stream: u8) -> Option<u32> {
        self.received_ring(peer, stream).map(JitterRing::newest_seq)
    }

    fn take_new_mix(&mut self) {
        if let Some(old) = self.give_back.take() {
            if let Err(old) = self.mailbox.returned.offer(old) {
                self.give_back = Some(old);
                return;
            }
        }
        let Some(mut new) = self.mailbox.incoming.swap(None) else { return };
        for old in &mut self.mix.peers {
            if let Some(p) = new.peers.iter_mut().find(|p| {
                p.peer == old.peer && p.stream == old.stream && Arc::ptr_eq(&p.ring, &old.ring)
            }) {
                std::mem::swap(&mut p.playout, &mut old.playout);
            } else if !new.peers.iter().any(|p| Arc::ptr_eq(&p.marks, &old.marks)) {
                old.marks.set(0.0, false);
            }
        }
        let old = std::mem::replace(&mut self.mix, new);
        self.give_back = self.mailbox.returned.offer(old).err();
    }

    /// Mixes every audible peer into `self.sum[..n]` at the device rate.
    fn render_chunk(&mut self, rate: f64, n: usize) {
        self.sum[..n].fill(0.0);
        for p in &mut self.mix.peers {
            if !p.playout.wants_render(&p.ring) {
                p.marks.set(0.0, false);
                continue;
            }
            let s = &mut self.scratch[..n];
            p.playout.render(&p.ring, rate, s);
            let volume = p.level.volume();
            for (o, x) in self.sum[..n].iter_mut().zip(s.iter()) {
                *o += x * volume;
            }
            p.marks.set(rms(s), p.playout.is_talking());
        }
        for sample in &mut self.sum[..n] {
            *sample = sample.clamp(-1.0, 1.0);
        }
    }

    /// Adds the mix into a mono block.
    pub fn mix_into_mono(&mut self, rate: f64, out: &mut [f32]) {
        self.take_new_mix();
        for block in out.chunks_mut(CHUNK) {
            self.render_chunk(rate, block.len());
            for (o, x) in block.iter_mut().zip(&self.sum) {
                *o += x;
            }
        }
    }

    /// Adds the mix to every channel of a channel-major block (`AudioBuffer`'s layout).
    pub fn mix_into_planar(&mut self, rate: f64, frames: usize, channels: usize, data: &mut [f32]) {
        let channels = channels.max(1);
        if data.len() < frames * channels {
            return;
        }
        self.take_new_mix();
        let mut done = 0;
        while done < frames {
            let n = (frames - done).min(CHUNK);
            self.render_chunk(rate, n);
            for c in 0..channels {
                let at = c * frames + done;
                for (o, x) in data[at..at + n].iter_mut().zip(&self.sum[..n]) {
                    *o += x;
                }
            }
            done += n;
        }
    }

    /// Adds the mix to every channel of an interleaved block.
    pub fn mix_into_interleaved(&mut self, rate: f64, channels: usize, data: &mut [f32]) {
        let channels = channels.max(1);
        self.take_new_mix();
        let frames = data.len() / channels;
        let mut done = 0;
        while done < frames {
            let n = (frames - done).min(CHUNK);
            self.render_chunk(rate, n);
            for (frame, x) in data[done * channels..(done + n) * channels].chunks_exact_mut(channels).zip(&self.sum[..n]) {
                for o in frame {
                    *o += x;
                }
            }
            done += n;
        }
    }
}

/// The output port owns the reference clock, including blocks mixed while a call is changing.
pub(crate) struct ReferenceTap {
    ring: Arc<RenderRefRing>,
    on: Arc<AtomicBool>,
    reset_epoch: u64,
    resampler: Resampler,
    scratch: [f32; CHUNK],
}

impl ReferenceTap {
    pub(crate) fn new(ring: Arc<RenderRefRing>, on: Arc<AtomicBool>) -> Self {
        Self { ring, on, reset_epoch: 0, resampler: Resampler::new(), scratch: [0.0; CHUNK] }
    }

    fn push(&mut self, rate: f64, mut mono: impl ExactSizeIterator<Item = f32>) {
        if !self.on.load(Ordering::Acquire) { return }
        let epoch = self.ring.reset_epoch();
        if self.reset_epoch != epoch {
            // A new call can attach between device blocks. Its first samples start with fresh history.
            self.resampler.reset();
            self.reset_epoch = epoch;
        }
        self.resampler.set_ratio(rate.max(1000.0), VOICE_RATE, 0.0);
        // Silence advances the render clock too. Publish each device chunk, flushing
        // the scratch buffer within a chunk as well when upsampling.
        while mono.len() > 0 {
            let mut fill = 0;
            for x in mono.by_ref().take(CHUNK) {
                self.resampler.push(x, |y| {
                    self.scratch[fill] = y;
                    fill += 1;
                    if fill == CHUNK {
                        self.ring.push_mono(&self.scratch);
                        fill = 0;
                    }
                });
            }
            self.ring.push_mono(&self.scratch[..fill]);
        }
    }

    pub(crate) fn push_planar(&mut self, rate: f64, frames: usize, channels: usize, data: &[f32]) {
        if channels == 0 || frames > data.len() / channels { return }
        let (left, rest) = data.split_at(frames);
        if channels == 1 {
            self.push(rate, left.iter().copied());
        } else {
            self.push(rate, left.iter().zip(rest).map(|(l, r)| (l + r) * 0.5));
        }
    }

    pub(crate) fn push_interleaved(&mut self, rate: f64, channels: usize, data: &[f32]) {
        match channels {
            0 => {}
            1 => self.push(rate, data.iter().copied()),
            _ => self.push(rate, data.chunks_exact(channels).map(|s| (s[0] + s[1]) * 0.5)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reference_tap(software: bool) -> (ReferenceTap, Option<Arc<RenderRefRing>>) {
        let ring = RenderRefRing::new();
        let tap = ReferenceTap::new(ring.clone(), Arc::new(AtomicBool::new(software)));
        (tap, software.then_some(ring))
    }

    fn tone(phase: &mut f32, hz: f32, rate: f32, out: &mut [f32]) {
        for s in out.iter_mut() {
            *s = 0.3 * (*phase * std::f32::consts::TAU).sin();
            *phase = (*phase + hz / rate).fract();
        }
    }

    struct SpeechPeer {
        ring: Arc<JitterRing>,
        decoder: VoiceDecoder,
        encoder: VoiceEncoder,
        seed: u32,
        speech: f32,
        packet: Vec<u8>,
    }

    impl SpeechPeer {
        fn new(seed: u32) -> Self {
            Self { ring: Arc::new(JitterRing::new()), decoder: VoiceDecoder::default(),
                encoder: VoiceEncoder::new(), seed, speech: 0.0, packet: Vec::new() }
        }

        fn packet(&mut self, level: impl Fn(f32) -> f32) -> (u8, f32) {
            let pcm = std::array::from_fn::<_, VOICE_FRAME, _>(|_| {
                self.seed = self.seed.wrapping_mul(1664525).wrapping_add(1013904223);
                self.speech = 0.85 * self.speech + 0.225 * (2.0 * (self.seed >> 8) as f32 / 16777216.0 - 1.0);
                level(self.speech)
            });
            self.packet.clear();
            let flags = self.encoder.encode(&pcm, 0, &mut self.packet);
            (flags, rms(&pcm))
        }

        fn send(&mut self, seq: u32, level: impl Fn(f32) -> f32) -> f32 {
            let (flags, level) = self.packet(level);
            assert_eq!(self.decoder.insert(&self.ring, seq, flags, &self.packet), VoiceDecode::default());
            level
        }
    }

    #[test]
    fn native_opt_in_soft_mute_meters_local_level_with_zero_packets_sent() {
        let soft = Arc::new(AtomicBool::new(true));
        let marks = Arc::new(VoiceMarks::default());
        let (mut input, mut frames) = voice_in_gated(Instant::now(), Arc::new(true.into()), marks.clone(), None, soft.clone());
        let tap = frames.transcript_tap().unwrap();
        tap.set_on(true);
        let samples = [0.25; VOICE_FRAME * 2];
        input.push_mono(VOICE_RATE, &samples);
        input.push_planar(VOICE_RATE, VOICE_FRAME, 2, &samples);
        input.push_interleaved(VOICE_RATE, 2, &samples);
        assert_eq!(marks.level(), 0.25);
        assert_eq!(marks.standby_us.load(Ordering::Relaxed), 80_000);
        assert_eq!(input.framer.frames_out(), 0);
        assert!(frames.pop(&mut Vec::new()).is_none());
        assert!(tap.pop(&mut Vec::new()).is_none());
        soft.store(false, Ordering::Release);
        input.muted.store(false, Ordering::Release);
        input.push_mono(VOICE_RATE, &samples);
        assert!(frames.pop(&mut Vec::new()).is_some());
        input.push_mono(VOICE_RATE, &samples);
        soft.store(true, Ordering::Release);
        assert!(frames.pop(&mut Vec::new()).is_none(), "mute also fences queued microphone frames");
        soft.store(false, Ordering::Release);
        assert!(frames.pop(&mut Vec::new()).is_none(), "unmute cannot replay discarded audio");
    }

    #[test]
    fn a_voice_frame_is_one_80_byte_opus_packet() {
        let (mut mic, frames) = voice_in(Instant::now(), Arc::default(), Arc::default());
        let mut samples = [0.0; VOICE_FRAME];
        tone(&mut 0.0, 440.0, VOICE_RATE as f32, &mut samples);
        mic.push_mono(VOICE_RATE, &samples);
        let mut payload = Vec::new();
        let frame = frames.pop(&mut payload).unwrap();
        assert_eq!(frame.flags, voice_flags::TALK_START);
        assert_eq!((payload.len(), payload[0]), (80, 0xb8));
        assert_eq!(packet::parse(&payload).unwrap().frames().len(), 1);
        assert_eq!(packet::duration(&payload), Ok(960));
    }

    #[test]
    fn speech_survives() {
        let mut peer = SpeechPeer::new(141);
        let mut levels = Vec::new();
        for seq in 0..50 {
            // Four syllables per second, with the same filtered noise used by the echo tests.
            let level = 0.55 + 0.45 * (std::f32::consts::TAU * 4.0 * seq as f32 / 50.0).sin();
            let input = peer.send(seq, |x| level * x);
            levels.push((f64::from(input), f64::from(rms(&peer.decoder.pcm))));
            peer.ring.publish_read_seq(seq + 1);
        }
        let mean = |f: fn(&(f64, f64)) -> f64| levels.iter().map(f).sum::<f64>() / levels.len() as f64;
        let (a, b) = (mean(|p| p.0), mean(|p| p.1));
        let (mut aa, mut bb, mut ab) = (0.0, 0.0, 0.0);
        for (input, output) in levels {
            aa += (input - a).powi(2);
            bb += (output - b).powi(2);
            ab += (input - a) * (output - b);
        }
        let correlation = ab / (aa * bb).sqrt();
        eprintln!("voice speech envelope correlation {correlation:.6}");
        assert!(correlation >= 0.9);
    }

    #[test]
    fn talk_start_resets_both_ends() {
        let muted = Arc::new(AtomicBool::new(false));
        let (mut mic, mut frames) = voice_in(Instant::now(), muted.clone(), Arc::default());
        frames.set_expected_loss(4);
        let tap = frames.transcript_tap().unwrap();
        tap.set_on(true);
        let ring = JitterRing::new();
        let mut decoder = VoiceDecoder::default();
        let (mut phase, mut samples, mut tapped, mut payload) = (0.0, [0.0; VOICE_FRAME], Vec::new(), Vec::new());
        for seq in 0..6 {
            muted.store(seq == 4, Ordering::Relaxed);
            tone(&mut phase, 385.0, VOICE_RATE as f32, &mut samples);
            mic.push_mono(VOICE_RATE, &samples);
            let f = frames.pop(&mut payload).unwrap();
            let t = tap.pop(&mut tapped).unwrap();
            let onset = seq == 0 || seq == 5;
            assert_eq!(f.flags & voice_flags::TALK_START != 0, onset);
            assert_eq!(t.talk_start, onset);
            assert_eq!(payload.is_empty(), seq == 4);
            // Miss the mute on receive, so only TALK_START can synchronize this decoder.
            if seq == 4 { continue; }
            assert!(!decoder.insert(&ring, seq, f.flags, &payload).bad);
            if seq == 5 {
                let mut fresh = Vec::new();
                VoiceEncoder::new().encode(&tapped, 4, &mut fresh);
                assert_eq!(payload, fresh, "the encoder and upsampler both start fresh on unmute");
                let mut reference = VoiceDecoder::default();
                reference.insert(&JitterRing::new(), seq, f.flags, &fresh);
                assert_eq!(decoder.pcm, reference.pcm);
            }
        }
    }

    #[test]
    fn a_lost_voice_frame_is_concealed() {
        use makepad_teamtalk::jitter::Take;
        let mut peer = SpeechPeer::new(7);
        let mut slot = [0.0; makepad_teamtalk::MAX_FRAME];
        for seq in 0..5 { peer.send(seq, |x| x); }
        for missing in 1..=3 {
            let next = peer.decoder.next.unwrap();
            for _ in 0..=missing { peer.packet(|x| x); }
            let outcome = peer.decoder.insert(&peer.ring, next + missing, 0, &peer.packet);
            assert_eq!(outcome.concealed, missing);
            for i in 0..missing {
                assert_eq!(peer.ring.take(next + i, &mut slot), Take::Audio(OPUS_FRAME));
                assert!(rms(&slot[..OPUS_FRAME]) > 0.0);
            }
        }
        let next = peer.decoder.next.unwrap();
        for _ in 0..=4 { peer.packet(|x| x); }
        assert_eq!(peer.decoder.insert(&peer.ring, next + 4, 0, &peer.packet), VoiceDecode::default());
        for seq in next..next + 4 { assert_eq!(peer.ring.take(seq, &mut slot), Take::Missing); }
        let mut fresh = VoiceDecoder::default();
        fresh.insert(&JitterRing::new(), next + 4, 0, &peer.packet);
        assert_eq!(peer.decoder.pcm, fresh.pcm, "a long gap clears prediction history");
    }

    #[test]
    fn a_late_voice_frame_is_dropped() {
        let mut peer = SpeechPeer::new(15);
        let ring = JitterRing::new();
        let mut reference = VoiceDecoder::default();
        for seq in 0..4 {
            peer.send(seq, |x| x);
            reference.insert(&ring, seq, 0, &peer.packet);
        }
        let count = peer.ring.accepted.load(Ordering::Relaxed);
        for seq in [2, 3] {
            let outcome = peer.decoder.insert(&peer.ring, seq, voice_flags::TALK_START, &[]);
            assert_eq!(outcome, VoiceDecode { late: true, ..Default::default() });
        }
        assert_eq!(peer.ring.accepted.load(Ordering::Relaxed), count);
        peer.send(4, |x| x);
        reference.insert(&ring, 4, 0, &peer.packet);
        assert_eq!(peer.decoder.pcm, reference.pcm);
    }

    #[test]
    fn a_lost_talk_start_fades_in_and_never_blasts() {
        use makepad_teamtalk::jitter::Take;
        let (mut whole, mut lost) = (VoiceDecoder::default(), VoiceDecoder::default());
        let (full_ring, lost_ring) = (JitterRing::new(), JitterRing::new());
        let mut encoder = VoiceEncoder::new();
        let (mut phase, mut samples, mut payload) = (0.0, [0.0; VOICE_FRAME], Vec::new());
        let mut levels = Vec::new();
        for seq in 0..18 {
            let hz = if seq < 6 { 725.0 } else { 440.0 };
            tone(&mut phase, hz, VOICE_RATE as f32, &mut samples);
            let flags = encoder.encode(if (6..8).contains(&seq) { &[] } else { &samples }, 0, &mut payload);
            assert!(!whole.insert(&full_ring, seq, flags, &payload).bad);
            if seq == 8 {
                assert_eq!(flags, voice_flags::TALK_START);
                continue;
            }
            assert_eq!(lost.insert(&lost_ring, seq, flags, &payload), VoiceDecode::default());
            if seq > 8 { levels.push(20.0 * (rms(&lost.pcm) / rms(&whole.pcm)).log10()); }
        }
        assert_eq!(lost_ring.take(8, &mut [0.0; makepad_teamtalk::MAX_FRAME]), Take::Missing);
        eprintln!("voice lost onset frame 1 missing, frames 2–10 relative RMS {levels:+.3?} dB");
        assert!(levels.iter().all(|&db| db <= 3.0));
        assert!(levels[..6].windows(2).all(|pair| pair[1].abs() <= pair[0].abs()),
            "error must not grow over decoded frames 1–6: {levels:+.3?} dB");
        assert!(levels[5..].iter().all(|db| db.abs() <= 1.0),
            "each decoded frame from the sixth must be within 1 dB: {levels:+.3?}");
    }

    #[derive(Default)]
    struct EchoMeasurement {
        decoder: VoiceDecoder,
        ring: JitterRing,
        uplink: Vec<u8>,
        tapped: Vec<f32>,
        wire_energy: f64,
        tap_energy: f64,
        frames: usize,
        muted_frames: usize,
    }

    impl EchoMeasurement {
        fn drain(&mut self, frames: &VoiceFrames, tap: &TranscriptTap, is_muted: bool, measure: bool) {
            while let Some(frame) = frames.pop(&mut self.uplink) {
                let t = tap.pop(&mut self.tapped).expect("every uplink frame reaches the transcript tap");
                assert_eq!(t.silent, frame.flags & voice_flags::SILENT != 0, "tap and wire agree on silence");
                if is_muted {
                    assert!(t.silent && self.uplink.is_empty() && self.tapped.is_empty(), "muted frames must carry no audio on either path");
                    self.muted_frames += 1;
                }
                let result = self.decoder.insert(&self.ring, frame.seq, frame.flags, &self.uplink);
                assert!(!result.bad && !result.late);
                self.ring.publish_read_seq(frame.seq.wrapping_add(1));
                if measure {
                    self.frames += 1;
                    if !t.silent {
                        let decoded = &self.decoder.pcm;
                        self.wire_energy += decoded.iter().map(|&x| f64::from(x).powi(2)).sum::<f64>();
                        self.tap_energy += self.tapped.iter().map(|&x| f64::from(x).powi(2)).sum::<f64>();
                    }
                }
            }
        }

        fn rms(&self) -> (f64, f64) {
            let count = (self.frames * VOICE_FRAME) as f64;
            ((self.wire_energy / (count * 3.0)).sqrt(), (self.tap_energy / count).sqrt())
        }
    }

    /// RMS on both sides of the encoder for a 50 ms acoustic echo at 48 kHz.
    /// Both ranges count 10 ms device blocks; silent frames count toward the RMS.
    fn echo_rms(software: bool, mute: std::ops::Range<usize>, measure: std::ops::Range<usize>) -> ((f64, f64), usize) {
        let (rms, frames, _) = echo_rms_with(software, 2400, 0, mute, measure);
        (rms, frames)
    }

    fn echo_rms_with(
        software: bool,
        delay_samples: usize,
        pre_render_blocks: usize,
        mute: std::ops::Range<usize>,
        measure: std::ops::Range<usize>,
    ) -> ((f64, f64), usize, u64) {
        let clock = Instant::now();
        let muted = Arc::new(AtomicBool::new(false));
        let (mut render, reference) = reference_tap(software);
        let (mut input, mut frames) = voice_in_with_aec(clock, muted.clone(), Arc::default(), reference.clone());
        let (mut output, mut control) = voice_out();
        let tap = frames.transcript_tap().unwrap();
        tap.set_on(true);
        let mut peer = SpeechPeer::new(37);
        control.set([(1, stream::VOICE, peer.ring.clone(), Arc::default(), Arc::default())]);
        let mut measurement = EchoMeasurement::default();
        let mut delay = vec![0.0; delay_samples];
        for i in 0..measure.end {
            let is_muted = mute.contains(&i);
            muted.store(is_muted, Ordering::Relaxed);
            if i % 2 == 0 {
                peer.send((i / 2) as u32, |x| x);
            }
            let mut speaker = [0.0; 480];
            output.mix_into_mono(48_000.0, &mut speaker);
            render.push_planar(48_000.0, speaker.len(), 1, &speaker);
            let offset = (i * speaker.len()) % delay.len();
            let mic = &mut delay[offset..offset + speaker.len()];
            if i >= pre_render_blocks { input.push_mono(48_000.0, mic); }
            for (d, s) in mic.iter_mut().zip(speaker) { *d = 0.5 * s; }
            measurement.drain(&frames, &tap, is_muted, measure.contains(&i));
        }
        assert_eq!(measurement.muted_frames, mute.len() / 2, "both paths must deliver every muted frame");
        let overflows = reference.as_ref().map_or(0, |r| r.overflows());
        (measurement.rms(), measurement.frames, overflows)
    }

    #[test]
    fn voice_aec_cancels_clip_and_shared_app_audio() {
        use crate::driver::{audio::audio_ports, clip_audio::{clip_speaker, CHUNK_FRAMES}, share_audio::{share_speaker, FRAME, RATE}};
        use makepad_teamtalk::jitter::Insert;

        #[derive(Clone, Copy, Debug)]
        enum Source { Clip, Share }

        // Independent repeatable noise in the two channels makes both sides of the mix audible.
        let mut seed = 37u32;
        let pcm: Vec<i16> = (0..200 * 2 * FRAME).map(|_| {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            ((seed >> 16) as i16) / 2
        }).collect();
        let measured = |source, software: bool| {
            let (mut mic, mut speaker, mut ports) = audio_ports();
            let reference = software.then(|| ports.render_ref());
            let (input, mut frames) = voice_in_with_aec(Instant::now(), Arc::default(), Arc::default(), reference);
            let (output, _mix) = voice_out();
            let mode = if software { crate::driver::EchoCancelMode::Software } else { crate::driver::EchoCancelMode::Off };
            ports.attach(Some(input), output, mode);
            let tap = frames.transcript_tap().unwrap();
            tap.set_on(true);
            let (mut clip, mut feed, transport) = clip_speaker();
            let (mut share, mut control) = share_speaker();
            let ring = Arc::new(JitterRing::new());
            match source {
                Source::Clip => {
                    for (i, samples) in pcm.chunks(2 * CHUNK_FRAMES).enumerate() {
                        let mut chunk = feed.take_spare().unwrap();
                        chunk.start = (i * CHUNK_FRAMES) as u64;
                        chunk.frames = (samples.len() / 2) as u32;
                        chunk.rate = RATE;
                        chunk.last = chunk.start + u64::from(chunk.frames) == (pcm.len() / 2) as u64;
                        for (out, &x) in chunk.pcm_mut().iter_mut().zip(samples) {
                            *out = f32::from(x) / 32768.0;
                        }
                        assert!(feed.send(chunk).is_ok());
                    }
                    transport.set_playing(true);
                }
                Source::Share => control.play(ring.clone()),
            }
            let rate = f64::from(RATE);
            let mut delay = [[0.0; FRAME]; 5]; // 50 ms acoustic path, gain 0.5, no near-end speech.
            let mut measurement = EchoMeasurement::default();
            for (i, samples) in pcm.chunks_exact(2 * FRAME).enumerate() {
                let mut block = [0.0; 2 * FRAME];
                speaker.fill_planar(rate, FRAME, 2, &mut block);
                match source {
                    Source::Clip => clip.add_planar(rate, FRAME, 2, &mut block),
                    Source::Share => {
                        assert_eq!(ring.insert(i as u32, samples, false), Insert::Accepted);
                        share.add_planar(rate, FRAME, 2, &mut block);
                    }
                }
                speaker.tap_reference_planar(rate, FRAME, 2, &block);
                let echo = &mut delay[i % 5];
                mic.push_mono(rate, echo);
                for (j, sample) in echo.iter_mut().enumerate() {
                    *sample = 0.5 * (0.5 * (block[j] + block[FRAME + j]));
                }
                measurement.drain(&frames, &tap, false, i >= 150);
            }
            assert_eq!(measurement.frames, 25, "{source:?} must deliver the full measurement window");
            measurement.rms().0
        };
        for source in [Source::Clip, Source::Share] {
            let (off, on) = (measured(source, false), measured(source, true));
            assert!(off > 0.05, "{source:?} echo must be audible with cancellation off: {off}");
            assert!(20.0 * (off / on).log10() >= 15.0, "{source:?} uplink needs 15 dB echo reduction: {off} -> {on}");
        }
    }

    #[test]
    fn voice_aec_recovers_after_closed_mic_mute_and_device_switch() {
        #[derive(Clone, Copy, Debug)]
        enum Route { LongMute, ShortMute, SameRate, NewRate }

        fn measured(route: Route, software: bool) -> (f64, f64) {
            let muted = Arc::new(AtomicBool::new(false));
            let (mut render, reference) = reference_tap(software);
            let (mut input, mut frames) = voice_in_with_aec(Instant::now(), muted.clone(), Arc::default(), reference.clone());
            let (mut output, mut control) = voice_out();
            let tap = frames.transcript_tap().unwrap();
            tap.set_on(true);
            let mut peer = SpeechPeer::new(37);
            control.set([(1, stream::VOICE, peer.ring.clone(), Arc::default(), Arc::default())]);
            let (gap, reopen, new_delay, rate) = match route {
                Route::LongMute => (70, 8, 1200, 48_000.0),
                Route::ShortMute => (25, 0, 1440, 48_000.0),
                Route::SameRate => (4, 0, 960, 48_000.0),
                Route::NewRate => (0, 0, 882, 44_100.0),
            };
            let closed_mic = matches!(route, Route::LongMute | Route::ShortMute);
            let resume = 150 + gap + reopen;
            let mut delay = vec![0.0; 2400];
            let mut delay_pos = 0;
            let mut measurement = EchoMeasurement::default();
            for i in 0..resume + 200 {
                if i == 150 && closed_mic {
                    if let Some(r) = &reference { r.set_capture_muted(true); }
                    muted.store(true, Ordering::Release);
                }
                if i == 150 && matches!(route, Route::SameRate) {
                    if let Some(r) = &reference { r.request_reset(); }
                }
                if i == 150 + gap && closed_mic {
                    if let Some(r) = &reference { r.set_capture_muted(false); }
                    muted.store(false, Ordering::Release);
                }
                if i == resume {
                    if let Some(r) = &reference {
                        assert_eq!(r.overflows(), 0, "{route:?} must stay quiet before capture resumes");
                        match route {
                            Route::LongMute => assert!(r.paused_overflows() > 0, "the long mute must overflow during the pause"),
                            Route::ShortMute => {
                                assert_eq!(r.available(), 4000, "250 ms of render must be queued before the next mix");
                                assert_eq!(r.paused_overflows(), 0, "the short gap must be detected without overflow");
                            }
                            _ => {}
                        }
                    }
                    delay = vec![0.0; new_delay];
                    delay_pos = 0;
                }
                let device_rate = if i < resume { 48_000.0 } else { rate };
                if i % 2 == 0 { peer.send((i / 2) as u32, |x| x); }
                let mut block = [0.0; 480];
                let samples = &mut block[..(device_rate / 100.0) as usize];
                output.mix_into_mono(device_rate, samples);
                render.push_planar(device_rate, samples.len(), 1, samples);
                for s in samples.iter_mut() {
                    *s = std::mem::replace(&mut delay[delay_pos], 0.5 * *s);
                    delay_pos = (delay_pos + 1) % delay.len();
                }
                if i < 150 || i >= resume { input.push_mono(device_rate, samples); }
                measurement.drain(&frames, &tap, false, i >= resume + 150);
            }
            if let Some(r) = &reference {
                assert_eq!(r.overflows(), 0, "{route:?} must recover without active overflow");
            }
            if matches!(route, Route::NewRate) {
                assert!(measurement.frames >= 24, "the rate switch must deliver at least 24 measurement frames");
            } else {
                assert_eq!(measurement.frames, 25, "{route:?} must deliver every measurement frame");
            }
            measurement.rms()
        }

        for route in [Route::LongMute, Route::ShortMute, Route::SameRate, Route::NewRate] {
            let (wire_off, tap_off) = measured(route, false);
            let (wire_on, tap_on) = measured(route, true);
            assert!(wire_off > 0.05 && tap_off > 0.05, "{route:?} must have audible baseline echo: {wire_off}, {tap_off}");
            let wire_drop = 20.0 * (wire_off / wire_on).log10();
            let tap_drop = 20.0 * (tap_off / tap_on).log10();
            assert!(wire_drop >= 15.0 && tap_drop >= 15.0, "{route:?} recovery dropped uplink by {wire_drop} dB and transcript by {tap_drop} dB");
        }
    }

    #[test]
    fn voice_aec_converges_on_low_latency_echo_after_speaker_opens_first() {
        let ((wire_off, tap_off), frames_off, _) = echo_rms_with(false, 960, 10, 0..0, 160..210);
        let ((wire_on, tap_on), frames_on, overflows) = echo_rms_with(true, 960, 10, 0..0, 160..210);
        assert_eq!((frames_off, frames_on), (25, 25), "both runs must deliver the full measurement window");
        assert_eq!(overflows, 0, "a 100 ms speaker lead must fit in the render ring");
        assert!(wire_off > 0.05 && tap_off > 0.05, "low-latency echo must be audible with cancellation off: {wire_off}, {tap_off}");
        let wire_drop = 20.0 * (wire_off / wire_on).log10();
        let tap_drop = 20.0 * (tap_off / tap_on).log10();
        assert!(wire_drop >= 15.0 && tap_drop >= 15.0, "after speaker pre-render, uplink dropped by {wire_drop} dB and transcript by {tap_drop} dB");
    }

    #[test]
    fn voice_out_clamps_multi_peer_mix_for_dac_and_aec_reference() {
        fn measured(software: bool) -> (f64, f64) {
            let (mut render, reference) = reference_tap(software);
            let (mut input, mut frames) = voice_in_with_aec(Instant::now(), Arc::default(), Arc::default(), reference);
            let (mut output, mut control) = voice_out();
            let tap = frames.transcript_tap().unwrap();
            tap.set_on(true);
            let mut peers = [37, 73, 109, 149].map(SpeechPeer::new);
            control.set(peers.iter().enumerate().map(|(i, peer)| {
                (i as PeerId + 1, stream::VOICE, peer.ring.clone(), Arc::default(), Arc::default())
            }));
            let mut delay = [0.0; 2400];
            let mut measurement = EchoMeasurement::default();
            let mut in_range = true;
            let mut saturated = false;
            let mut peak = 0.0_f32;
            for i in 0..200 {
                if i % 2 == 0 {
                    for peer in &mut peers {
                        peer.send((i / 2) as u32, |x| (2.5 * x).clamp(-0.95, 0.95));
                    }
                }
                let mut speaker = [0.0; 480];
                output.mix_into_mono(48_000.0, &mut speaker);
                render.push_planar(48_000.0, speaker.len(), 1, &speaker);
                let offset = i * speaker.len() % delay.len();
                let mic = &mut delay[offset..offset + speaker.len()];
                input.push_mono(48_000.0, mic);
                for (d, s) in mic.iter_mut().zip(speaker) {
                    in_range &= (-1.0..=1.0).contains(&s);
                    saturated |= s.abs() == 1.0;
                    peak = peak.max(s.abs());
                    *d = 0.5 * s.clamp(-1.0, 1.0);
                }
                measurement.drain(&frames, &tap, false, i >= 150);
            }
            assert!(in_range, "four-peer speaker mix exceeded the DAC range: peak {peak}");
            assert!(saturated, "four overlapping peers must drive the mix to full scale");
            assert_eq!(measurement.frames, 25, "the four-peer echo must deliver all 25 measurement frames");
            measurement.rms()
        }
        let (wire_off, tap_off) = measured(false);
        let (wire_on, tap_on) = measured(true);
        assert!(wire_off > 0.05 && tap_off > 0.05, "the clipped speaker echo must be audible with cancellation off: {wire_off}, {tap_off}");
        let wire_drop = 20.0 * (wire_off / wire_on).log10();
        let tap_drop = 20.0 * (tap_off / tap_on).log10();
        assert!(wire_drop >= 15.0 && tap_drop >= 15.0, "four-peer uplink dropped by {wire_drop} dB and transcript by {tap_drop} dB");
    }

    #[test]
    fn voice_worker_feeds_aec_before_transcription_tap() {
        fn measured_rms(software: bool) -> (f64, f64) {
            let (rms, frame_count) = echo_rms(software, 0..0, 150..200);
            assert_eq!(frame_count, 25, "capture emits every 20 ms frame in the measurement window");
            rms
        }
        let (wire_off, tap_off) = measured_rms(false);
        let (wire_on, tap_on) = measured_rms(true);
        assert!(wire_off > 0.05 && tap_off > 0.05, "echo must be audible with cancellation off: {wire_off}, {tap_off}");
        let wire_drop = 20.0 * (wire_off / wire_on).log10();
        let tap_drop = 20.0 * (tap_off / tap_on).log10();
        assert!(wire_drop >= 15.0, "encoded uplink echo dropped by {wire_drop} dB");
        assert!(tap_drop >= 15.0, "transcript tap echo dropped by {tap_drop} dB");
    }

    #[test]
    fn voice_aec_cancels_immediately_after_unmute() {
        let ((wire_off, tap_off), frames_off) = echo_rms(false, 150..200, 200..220);
        let ((wire_on, tap_on), frames_on) = echo_rms(true, 150..200, 200..220);
        assert_eq!((frames_off, frames_on), (10, 10), "both runs must deliver all ten post-unmute frames");
        assert!(wire_off > 0.05 && tap_off > 0.05, "unmuted echo must be audible with cancellation off: {wire_off}, {tap_off}");
        let wire_drop = 20.0 * (wire_off / wire_on).log10();
        let tap_drop = 20.0 * (tap_off / tap_on).log10();
        assert!(wire_drop >= 15.0, "uplink echo in the first 200 ms after unmute dropped by {wire_drop} dB");
        assert!(tap_drop >= 15.0, "transcript echo in the first 200 ms after unmute dropped by {tap_drop} dB");
    }

    /// Voice from an input callback, through the ring and a decoder, into a peer's jitter buffer,
    /// and out of the output callback: the tone arrives, mute silences it, and a new set of peers
    /// mid-stream keeps the staying peer's playout (no gap in its tone).
    #[test]
    fn voice_flows_from_input_to_output_and_a_new_mix_keeps_the_playout() {
        let marks_me = Arc::new(VoiceMarks::default());
        let muted = Arc::new(AtomicBool::new(false));
        let (mut input, mut frames) = voice_in(Instant::now(), muted.clone(), marks_me.clone());
        let tap = frames.transcript_tap().unwrap();
        let mut samples = vec![1.0];
        input.push_mono(VOICE_RATE, &[0.0; VOICE_FRAME]);
        assert!(tap.pop(&mut samples).is_none() && samples.is_empty(), "the disabled tap writes nothing");
        frames.pop(&mut Vec::new()).expect("the disabled tap still lets voice through");
        tap.set_on(true);
        let (mut output, mut control) = voice_out();
        let ring = Arc::new(JitterRing::new());
        let peer_marks = Arc::new(VoiceMarks::default());
        let level = Arc::new(SourceLevel::default());
        control.set([(1, stream::VOICE, ring.clone(), peer_marks.clone(), level.clone())]);
        let mut decoder = VoiceDecoder::default();
        let (mut phase, mut block, mut out) = (0f32, [0f32; 480], [0f32; 480]);
        let mut payload = Vec::new();
        let (mut sent, mut silent, mut loud, mut quiet_after_loud) = (0, 0, 0, 0);
        for n in 0..300 {
            if n == 200 {
                muted.store(true, Ordering::Relaxed);
            }
            if n == 100 {
                // the same peer and a second one: the first keeps its playout
                control.set([(1, stream::VOICE, ring.clone(), peer_marks.clone(), level.clone()), (2, stream::VOICE, Arc::new(JitterRing::new()), Arc::new(VoiceMarks::default()), Arc::default())]);
            }
            tone(&mut phase, 440.0, 48_000.0, &mut block);
            input.push_mono(48_000.0, &block);
            while let Some(f) = frames.pop(&mut payload) {
                let tapped = tap.pop(&mut samples).expect("each sent frame has a microphone frame");
                assert_eq!(tapped, TapFrame {
                    silent: f.flags & voice_flags::SILENT != 0,
                    talk_start: f.flags & voice_flags::TALK_START != 0,
                    capture_us: f.capture_us,
                }, "tap order, gate and timestamp must match voice frame {}", f.seq);
                assert_eq!(samples.len(), if tapped.silent { 0 } else { VOICE_FRAME }, "only voiced frames carry PCM");
                if n >= 202 {
                    assert!(tapped.silent, "the muted microphone must supply only silence");
                }
                sent += 1;
                silent += (f.flags & voice_flags::SILENT != 0) as u32;
                decoder.insert(&ring, f.seq, f.flags, &payload);
            }
            control.tick();
            out.fill(0.0);
            output.mix_into_mono(48_000.0, &mut out);
            let level = rms(&out);
            if (20..200).contains(&n) {
                if level > 0.1 {
                    loud += 1;
                } else if loud > 0 {
                    quiet_after_loud += 1;
                }
            }
        }
        drop(tap);
        assert!(!frames.queue.tap_on.load(Ordering::Acquire), "dropping the reader disables the callback tap");
        assert!(sent >= 145, "300 blocks of 10 ms make 150 frames of 20 ms, the ring gave {sent}");
        assert!(silent >= 40, "100 muted blocks must send silent frames, {silent} were");
        assert!(loud >= 170, "the tone must play from the second 200 ms on, it did in {loud} of 180 blocks");
        assert_eq!(quiet_after_loud, 0, "the new mix at block 100 must not interrupt the staying peer's tone");
        assert!(peer_marks.level() == 0.0 || !muted.load(Ordering::Relaxed), "marks are read without locks");
        assert_eq!(frames.dropped(), 0, "a ring drained every block drops nothing");
    }

    /// A ring the worker doesn't drain drops the newest frames, counted, and never more than it holds.
    #[test]
    fn a_full_voice_ring_drops_and_counts() {
        let (mut input, frames) = voice_in(Instant::now(), Arc::new(AtomicBool::new(false)), Arc::new(VoiceMarks::default()));
        let (mut phase, mut block) = (0f32, [0f32; 480]);
        for _ in 0..200 {
            tone(&mut phase, 300.0, 48_000.0, &mut block);
            input.push_mono(48_000.0, &block);
        }
        let mut payload = Vec::new();
        let mut seqs = Vec::new();
        while let Some(f) = frames.pop(&mut payload) {
            seqs.push(f.seq);
        }
        assert_eq!(seqs.len(), QUEUE, "the ring holds {QUEUE} frames");
        assert_eq!(seqs, (0..QUEUE as u32).collect::<Vec<_>>(), "the oldest frames stay, in order");
        assert_eq!(frames.dropped(), 100 - QUEUE as u64, "every frame past the ring's room is counted");
        let mut frames = frames;
        let tap = frames.transcript_tap().unwrap();
        tap.set_on(true);
        for _ in 0..2 * (TAP_FRAMES + 7) {
            input.push_mono(48_000.0, &block);
        }
        assert_eq!(tap.dropped(), 7, "the tap counts every overflow without waiting");
        let mut samples = Vec::new();
        let kept = std::iter::from_fn(|| tap.pop(&mut samples)).count();
        assert_eq!(kept, TAP_FRAMES, "a full tap retains exactly its capacity");
    }
}
