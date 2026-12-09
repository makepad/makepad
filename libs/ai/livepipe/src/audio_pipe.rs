#![forbid(unsafe_code)]

//! Full-duplex stereo audio between one realtime callback and one network worker.
//! The ends own their cursors. Only release/acquire publication transfers ownership of a slot.
use makepad_ai_hub::realtime_wire::{self as wire, AudioFrameHeader, AudioFrameKind};
use std::collections::VecDeque;
#[cfg(not(target_has_atomic = "64"))]
use std::sync::atomic::AtomicU32;
#[cfg(target_has_atomic = "64")]
use std::sync::atomic::AtomicU64;
use std::sync::atomic::{
    AtomicUsize,
    Ordering::{Acquire, Relaxed, Release},
};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const MRT3_AUDIO_SAMPLE_RATE_HZ: u32 = 48_000;
pub const MRT3_AUDIO_CHANNELS: u8 = 2;
pub const MRT3_AUDIO_FRAME_PAIRS: usize = 1_920;
pub const MRT3_CAUSAL_OFFSET_MS: f32 = 320.0;
pub const DEFAULT_FADE_MS: f32 = 5.0;
pub const DEFAULT_SERVER_ALGORITHMIC_SHIFT_MS: f32 = 80.0;

#[repr(align(128))]
struct CachePadded<T>(T);

#[derive(Default)]
struct Pair {
    #[cfg(target_has_atomic = "64")]
    bits: AtomicU64,
    #[cfg(not(target_has_atomic = "64"))]
    bits: [AtomicU32; 2],
}

impl Pair {
    fn write(&self, l: f32, r: f32) {
        #[cfg(target_has_atomic = "64")]
        self.bits.store(u64::from(l.to_bits()) | (u64::from(r.to_bits()) << 32), Relaxed);
        #[cfg(not(target_has_atomic = "64"))]
        {
            self.bits[0].store(l.to_bits(), Relaxed);
            self.bits[1].store(r.to_bits(), Relaxed);
        }
    }

    fn read(&self) -> (f32, f32) {
        #[cfg(target_has_atomic = "64")]
        let (l, r) = {
            let bits = self.bits.load(Relaxed);
            (bits as u32, (bits >> 32) as u32)
        };
        #[cfg(not(target_has_atomic = "64"))]
        let (l, r) = (self.bits[0].load(Relaxed), self.bits[1].load(Relaxed));
        (f32::from_bits(l), f32::from_bits(r))
    }
}

pub struct StereoSpscRing {
    slots: Box<[Pair]>,
    head: CachePadded<AtomicUsize>,
    tail: CachePadded<AtomicUsize>,
}

pub struct StereoRingProducer {
    ring: Arc<StereoSpscRing>,
    tail: usize,
    cached_head: usize,
}

pub struct StereoRingConsumer {
    ring: Arc<StereoSpscRing>,
    head: usize,
    cached_tail: usize,
}

impl StereoSpscRing {
    /// Creates an empty stereo ring with capacity rounded up to a power of two.
    /// Panics if that power of two does not fit in a `usize`.
    pub fn channel(min_capacity_pairs: usize) -> (StereoRingProducer, StereoRingConsumer) {
        let cap = min_capacity_pairs.max(2).checked_next_power_of_two().expect("StereoSpscRing capacity overflow");
        let ring = Arc::new(Self {
            slots: (0..cap).map(|_| Pair::default()).collect(),
            head: CachePadded(AtomicUsize::new(0)),
            tail: CachePadded(AtomicUsize::new(0)),
        });
        (
            StereoRingProducer { ring: ring.clone(), tail: 0, cached_head: 0 },
            StereoRingConsumer { ring, head: 0, cached_tail: 0 },
        )
    }

    #[inline]
    fn at(&self, cursor: usize) -> &Pair {
        &self.slots[cursor & (self.slots.len() - 1)]
    }
}

impl StereoRingProducer {
    pub fn capacity(&self) -> usize {
        self.ring.slots.len()
    }
    pub fn len(&self) -> usize {
        self.tail.wrapping_sub(self.ring.head.0.load(Acquire))
    }
    pub fn free(&self) -> usize {
        self.capacity() - self.len()
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    pub fn is_full(&self) -> bool {
        self.len() == self.capacity()
    }

    fn grant(&mut self, want: usize) -> usize {
        let cap = self.capacity();
        if cap - self.tail.wrapping_sub(self.cached_head) < want {
            self.cached_head = self.ring.head.0.load(Acquire);
        }
        want.min(cap - self.tail.wrapping_sub(self.cached_head))
    }

    fn publish(&mut self, n: usize) {
        self.tail = self.tail.wrapping_add(n);
        self.ring.tail.0.store(self.tail, Release);
    }

    pub fn push_pair(&mut self, l: f32, r: f32) -> bool {
        if self.grant(1) == 0 {
            return false;
        }
        self.ring.at(self.tail).write(l, r);
        self.publish(1);
        true
    }

    /// Returns the number of complete stereo pairs accepted.
    pub fn push_interleaved(&mut self, input: &[f32]) -> usize {
        self.push_with(input, |x| x)
    }

    fn push_with(&mut self, input: &[f32], sample: impl Fn(f32) -> f32) -> usize {
        let n = self.grant(input.len() / 2);
        for (i, lr) in input[..2 * n].chunks_exact(2).enumerate() {
            self.ring.at(self.tail.wrapping_add(i)).write(sample(lr[0]), sample(lr[1]));
        }
        if n != 0 {
            self.publish(n);
        }
        n
    }
}

impl StereoRingConsumer {
    pub fn capacity(&self) -> usize {
        self.ring.slots.len()
    }
    pub fn len(&self) -> usize {
        self.ring.tail.0.load(Acquire).wrapping_sub(self.head)
    }
    pub fn free(&self) -> usize {
        self.capacity() - self.len()
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    pub fn is_full(&self) -> bool {
        self.len() == self.capacity()
    }

    fn grant(&mut self, want: usize) -> usize {
        if self.cached_tail.wrapping_sub(self.head) < want {
            self.cached_tail = self.ring.tail.0.load(Acquire);
        }
        want.min(self.cached_tail.wrapping_sub(self.head))
    }

    fn release(&mut self, n: usize) {
        self.head = self.head.wrapping_add(n);
        self.ring.head.0.store(self.head, Release);
    }

    /// Discard pairs published through the current producer cursor.
    pub fn clear(&mut self) -> usize {
        self.cached_tail = self.ring.tail.0.load(Acquire);
        self.skip_to(self.cached_tail)
    }

    /// Discard queued pairs up to this producer cursor. Ignore cursors outside the ring window.
    pub fn skip_to(&mut self, target_tail: usize) -> usize {
        let distance = target_tail.wrapping_sub(self.head);
        if distance > self.capacity() {
            return 0;
        }
        let count = self.grant(distance);
        if count > 0 {
            self.release(count);
        }
        count
    }

    pub fn pop_pair(&mut self) -> Option<(f32, f32)> {
        if self.grant(1) == 0 {
            return None;
        }
        let pair = self.ring.at(self.head).read();
        self.release(1);
        Some(pair)
    }

    pub fn pop_interleaved(&mut self, output: &mut [f32]) -> usize {
        let n = self.grant(output.len() / 2);
        for (i, lr) in output[..2 * n].chunks_exact_mut(2).enumerate() {
            (lr[0], lr[1]) = self.ring.at(self.head.wrapping_add(i)).read();
        }
        if n != 0 {
            self.release(n);
        }
        n
    }
}

#[derive(Clone, Debug)]
pub struct Mrt3BridgeConfig {
    pub sample_rate_hz: u32,
    pub capture_capacity_pairs: usize,
    pub playback_capacity_pairs: usize,
    pub fade_ms: f32,
    pub resume_pairs: usize,
    pub device_io_latency_ms: f32,
    pub server_algorithmic_shift_ms: f32,
}

impl Default for Mrt3BridgeConfig {
    fn default() -> Self {
        Self {
            sample_rate_hz: MRT3_AUDIO_SAMPLE_RATE_HZ,
            capture_capacity_pairs: 8192,
            playback_capacity_pairs: 16384,
            fade_ms: DEFAULT_FADE_MS,
            resume_pairs: MRT3_AUDIO_FRAME_PAIRS,
            device_io_latency_ms: 0.0,
            server_algorithmic_shift_ms: DEFAULT_SERVER_ALGORITHMIC_SHIFT_MS,
        }
    }
}

#[derive(Default)]
pub struct Mrt3BridgeStats {
    capture_overruns: AtomicUsize,
    capture_overrun_pairs: AtomicUsize,
    playback_underruns: AtomicUsize,
    playback_underrun_pairs: AtomicUsize,
    playback_overruns: AtomicUsize,
    playback_overrun_pairs: AtomicUsize,
    playback_flushed_pairs: AtomicUsize,
    flush_to: AtomicUsize,
    generation: AtomicUsize,
}

#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mrt3BridgeStatsSnapshot {
    pub capture_overruns: usize,
    pub capture_overrun_pairs: usize,
    pub playback_underruns: usize,
    pub playback_underrun_pairs: usize,
    pub playback_overruns: usize,
    pub playback_overrun_pairs: usize,
    pub playback_flushed_pairs: usize,
}

impl Mrt3BridgeStats {
    fn snapshot(&self) -> Mrt3BridgeStatsSnapshot {
        Mrt3BridgeStatsSnapshot {
            capture_overruns: self.capture_overruns.load(Relaxed),
            capture_overrun_pairs: self.capture_overrun_pairs.load(Relaxed),
            playback_underruns: self.playback_underruns.load(Relaxed),
            playback_underrun_pairs: self.playback_underrun_pairs.load(Relaxed),
            playback_overruns: self.playback_overruns.load(Relaxed),
            playback_overrun_pairs: self.playback_overrun_pairs.load(Relaxed),
            playback_flushed_pairs: self.playback_flushed_pairs.load(Relaxed),
        }
    }
}

pub struct Mrt3AudioCallbackBridge(Mrt3CallbackSide, Mrt3WorkerSide);

impl Mrt3AudioCallbackBridge {
    pub fn new(cfg: Mrt3BridgeConfig) -> Result<Self, String> {
        if cfg.sample_rate_hz != MRT3_AUDIO_SAMPLE_RATE_HZ {
            return Err("MRT3 requires 48000 Hz audio".into());
        }
        for n in [cfg.capture_capacity_pairs, cfg.playback_capacity_pairs] {
            if n.max(2).checked_next_power_of_two().and_then(|n| std::alloc::Layout::array::<Pair>(n).ok()).is_none() {
                return Err("stereo ring capacity exceeds addressable memory".into());
            }
        }
        if cfg.resume_pairs == 0 || cfg.resume_pairs > cfg.playback_capacity_pairs.max(2).next_power_of_two() {
            return Err("resume threshold must fit in the playback ring".into());
        }
        for ms in [cfg.fade_ms, cfg.device_io_latency_ms, cfg.server_algorithmic_shift_ms] {
            if !ms.is_finite() || ms < 0.0 {
                return Err("bridge durations must be finite and nonnegative".into());
            }
        }
        let (capture_tx, capture_rx) = StereoSpscRing::channel(cfg.capture_capacity_pairs);
        let (playback_tx, playback_rx) = StereoSpscRing::channel(cfg.playback_capacity_pairs);
        let stats = Arc::new(Mrt3BridgeStats::default());
        let callback = Mrt3CallbackSide {
            capture: capture_tx,
            playback: playback_rx,
            stats: stats.clone(),
            generation: 0,
            fade_pairs: ((cfg.fade_ms * 48.0).round() as usize).max(1),
            resume_pairs: cfg.resume_pairs,
            pending_flush: None,
            mode: Fade::StartupSilent,
            last_out: (0.0, 0.0),
        };
        let worker = Mrt3WorkerSide {
            capture: capture_rx,
            playback: playback_tx,
            stats,
            frame: vec![0.0; 2 * MRT3_AUDIO_FRAME_PAIRS].into(),
            sent_frame_index: 0,
            history: VecDeque::new(),
            calibrator: Default::default(),
            fixed_latency_ms: cfg.device_io_latency_ms + cfg.server_algorithmic_shift_ms,
        };
        Ok(Self(callback, worker))
    }

    pub fn split(self) -> (Mrt3CallbackSide, Mrt3WorkerSide) {
        (self.0, self.1)
    }
    pub fn new_pair(cfg: Mrt3BridgeConfig) -> Result<(Mrt3CallbackSide, Mrt3WorkerSide), String> {
        Self::new(cfg).map(Self::split)
    }
}

#[derive(Clone, Copy)]
enum Fade {
    Playing,
    FadingOut { step: usize, hold: (f32, f32), underrun: bool },
    StartupSilent,
    ResetSilent,
    UnderrunSilent,
    FadingIn { step: usize },
}

pub struct Mrt3CallbackSide {
    capture: StereoRingProducer,
    playback: StereoRingConsumer,
    stats: Arc<Mrt3BridgeStats>,
    generation: usize,
    pending_flush: Option<usize>,
    fade_pairs: usize,
    resume_pairs: usize,
    mode: Fade,
    last_out: (f32, f32),
}

fn finite(x: f32) -> f32 {
    if x.is_finite() {
        x
    } else {
        0.0
    }
}

impl Mrt3CallbackSide {
    pub fn process(&mut self, input: &[f32], output: &mut [f32]) {
        let generation = self.stats.generation.load(Acquire);
        if self.generation != generation {
            self.generation = generation;
            self.pending_flush = Some(self.stats.flush_to.load(Relaxed));
            match self.mode {
                Fade::StartupSilent | Fade::ResetSilent | Fade::UnderrunSilent => self.finish_reset(),
                _ => self.mode = Fade::FadingOut { step: 0, hold: self.last_out, underrun: false },
            }
        }
        let dropped = input.len() / 2 - self.capture.push_with(input, finite);
        if dropped > 0 {
            self.stats.capture_overrun_pairs.fetch_add(dropped, Relaxed);
            self.stats.capture_overruns.fetch_add(1, Relaxed);
        }
        let mut missing = 0;
        let mut pairs = output.chunks_exact_mut(2);
        for lr in &mut pairs {
            let (l, r) = self.next(&mut missing);
            self.last_out = (l, r);
            lr.copy_from_slice(&[l, r]);
        }
        pairs.into_remainder().fill(0.0);
        if missing != 0 {
            self.stats.playback_underrun_pairs.fetch_add(missing, Relaxed);
        }
    }

    fn finish_reset(&mut self) {
        if let Some(target) = self.pending_flush.take() {
            let count = self.playback.skip_to(target);
            self.stats.playback_flushed_pairs.fetch_add(count, Relaxed);
        }
        self.mode = Fade::ResetSilent;
    }

    fn next(&mut self, missing: &mut usize) -> (f32, f32) {
        loop {
            match self.mode {
                Fade::Playing | Fade::FadingIn { .. } => {
                    if let Some((l, r)) = self.playback.pop_pair() {
                        let gain = if let Fade::FadingIn { step } = self.mode {
                            let n = step + 1;
                            self.mode = if n == self.fade_pairs { Fade::Playing } else { Fade::FadingIn { step: n } };
                            n as f32 / self.fade_pairs as f32
                        } else {
                            1.0
                        };
                        return (finite(l) * gain, finite(r) * gain);
                    }
                    self.stats.playback_underruns.fetch_add(1, Relaxed);
                    self.mode = Fade::FadingOut { step: 0, hold: self.last_out, underrun: true };
                }
                Fade::FadingOut { step, hold, underrun } => {
                    let n = step + 1;
                    let g = (self.fade_pairs - n) as f32 / self.fade_pairs as f32;
                    if n < self.fade_pairs {
                        self.mode = Fade::FadingOut { step: n, hold, underrun };
                    } else if underrun {
                        self.mode = Fade::UnderrunSilent;
                    } else {
                        self.finish_reset();
                    }
                    *missing += usize::from(underrun);
                    return (hold.0 * g, hold.1 * g);
                }
                Fade::StartupSilent | Fade::ResetSilent | Fade::UnderrunSilent => {
                    if self.playback.len() < self.resume_pairs {
                        *missing += usize::from(matches!(self.mode, Fade::UnderrunSilent));
                        return (0.0, 0.0);
                    }
                    self.mode = Fade::FadingIn { step: 0 };
                }
            }
        }
    }
}

const WINDOW: Duration = Duration::from_secs(2);
const CONTROL_INTERVAL: Duration = Duration::from_millis(500);
const HISTORY_FRAMES: usize = (MRT3_AUDIO_SAMPLE_RATE_HZ as usize * 2) / MRT3_AUDIO_FRAME_PAIRS;

#[derive(Default)]
pub struct Mrt3OffsetCalibrator {
    rtts: VecDeque<(Instant, f32)>,
    previous: Option<(Instant, f32)>,
    last_control: Option<Instant>,
    offset_ms: f32,
}

impl Mrt3OffsetCalibrator {
    fn observe(&mut self, now: Instant, rtt: f32, buffering: f32) -> Option<f32> {
        if self.previous.is_some_and(|(last, _)| now < last) {
            return None;
        }
        while self.rtts.front().is_some_and(|(t, _)| now.duration_since(*t) >= WINDOW)
            || self.rtts.len() >= HISTORY_FRAMES
        {
            self.rtts.pop_front();
        }
        self.rtts.push_back((now, rtt));
        let latency = buffering + self.rtts.iter().map(|(_, ms)| *ms).fold(f32::INFINITY, f32::min);
        let filtered = self.previous.map_or(latency, |(t, old)| {
            let alpha = -(-now.duration_since(t).as_secs_f32()).exp_m1();
            old + (latency - old) * alpha
        });
        self.previous = Some((now, filtered));
        let target = (MRT3_CAUSAL_OFFSET_MS - filtered).clamp(0.0, MRT3_CAUSAL_OFFSET_MS);
        // Send the final zero even when the last nonzero correction was inside the deadband.
        let reaches_zero = target == 0.0 && self.offset_ms > 0.0;
        let inside_deadband = (target - self.offset_ms).abs() < 2.0 && !reaches_zero;
        if self.last_control.is_some_and(|last| now.duration_since(last) < CONTROL_INTERVAL || inside_deadband) {
            return None;
        }
        self.last_control = Some(now);
        self.offset_ms = target;
        Some(target)
    }
}

pub struct Mrt3WorkerSide {
    capture: StereoRingConsumer,
    playback: StereoRingProducer,
    stats: Arc<Mrt3BridgeStats>,
    frame: Box<[f32]>,
    sent_frame_index: u64,
    history: VecDeque<(u64, Instant)>,
    calibrator: Mrt3OffsetCalibrator,
    fixed_latency_ms: f32,
}

impl Mrt3WorkerSide {
    pub fn reset(&mut self) {
        self.capture.clear();
        // Publish this cutoff with the generation. Playback queued after it survives the fade.
        self.stats.flush_to.store(self.playback.tail, Relaxed);
        self.stats.generation.fetch_add(1, Release);
        self.history.clear();
        self.calibrator = Default::default();
    }
    pub fn stats(&self) -> Mrt3BridgeStatsSnapshot {
        self.stats.snapshot()
    }
    pub fn capture_buffered_ms(&self) -> f32 {
        self.capture.len() as f32 / 48.0
    }
    pub fn playback_buffered_ms(&self) -> f32 {
        self.playback.len() as f32 / 48.0
    }
    pub fn current_offset_ms(&self) -> f32 {
        self.calibrator.offset_ms
    }

    pub fn drain_capture_frame(&mut self) -> Option<&[f32]> {
        if self.capture.len() < MRT3_AUDIO_FRAME_PAIRS {
            return None;
        }
        self.capture.pop_interleaved(&mut self.frame);
        Some(&self.frame)
    }

    pub fn encode_capture_frame(&mut self, kind: AudioFrameKind, now: Instant) -> Option<(u32, Vec<u8>)> {
        let index = self.sent_frame_index;
        let payload = wire::f32_to_audio_payload(kind, self.drain_capture_frame()?);
        let header = AudioFrameHeader {
            kind,
            channels: MRT3_AUDIO_CHANNELS,
            frames_per_ch: MRT3_AUDIO_FRAME_PAIRS as u16,
            sample_rate_hz: MRT3_AUDIO_SAMPLE_RATE_HZ,
            frame_index: index as u32,
        };
        if self.history.len() >= HISTORY_FRAMES {
            self.history.pop_front();
        }
        self.history.push_back((index, now));
        self.sent_frame_index += 1;
        Some((index as u32, wire::encode_audio_frame(header, &payload)))
    }

    pub fn push_playback_f32(&mut self, interleaved_lr: &[f32]) -> usize {
        let n = self.playback.push_interleaved(interleaved_lr);
        let dropped = interleaved_lr.len() / 2 - n;
        if dropped > 0 {
            self.stats.playback_overrun_pairs.fetch_add(dropped, Relaxed);
            self.stats.playback_overruns.fetch_add(1, Relaxed);
        }
        n
    }

    pub fn push_playback_pcm16_le(&mut self, pcm: &[u8]) -> Result<usize, String> {
        if pcm.len() % 4 != 0 {
            return Err("incomplete stereo PCM16 pair".into());
        }
        Ok(self.push_playback_f32(&wire::audio_payload_to_f32(AudioFrameKind::Pcm16, pcm)))
    }

    pub fn push_wire_audio_frame(&mut self, bytes: &[u8]) -> Result<(AudioFrameHeader, usize), String> {
        let (hdr, payload) = wire::decode_audio_frame(bytes).map_err(|e| e.to_string())?;
        if hdr.sample_rate_hz != MRT3_AUDIO_SAMPLE_RATE_HZ {
            return Err(format!("MRT3 playback received {} Hz", hdr.sample_rate_hz));
        }
        let samples = wire::audio_payload_to_f32(hdr.kind, payload);
        let n = if hdr.channels == 1 {
            let stereo: Vec<_> = samples.into_iter().flat_map(|x| [x, x]).collect();
            self.push_playback_f32(&stereo)
        } else {
            self.push_playback_f32(&samples)
        };
        Ok((hdr, n))
    }

    pub fn observe_server_output(
        &mut self,
        out_frame_index: u32,
        aux_dropped: u64,
        primed: bool,
        now: Instant,
    ) -> Option<f32> {
        if !primed {
            return None;
        }
        let index = u64::from(out_frame_index).saturating_add(aux_dropped);
        let at = self.history.iter().position(|&(i, _)| i == index)?;
        let rtt = now.checked_duration_since(self.history[at].1)?;
        self.history.drain(..=at);
        if rtt > WINDOW {
            return None;
        }
        let buffering = self.capture_buffered_ms() + self.playback_buffered_ms() + self.fixed_latency_ms;
        self.calibrator.observe(now, rtt.as_secs_f32() * 1000.0, buffering)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    fn ring_fifo() {
        let (mut tx, mut rx) = StereoSpscRing::channel(5);
        assert_eq!(tx.capacity(), 8);
        // Cross the machine cursor wrap as well as many wraps of the physical ring.
        let start = usize::MAX - 3;
        tx.tail = start;
        tx.cached_head = start;
        rx.head = start;
        rx.cached_tail = start;
        tx.ring.head.0.store(start, Relaxed);
        tx.ring.tail.0.store(start, Relaxed);
        tx.push_interleaved(&[1.0; 10]);
        assert_eq!(rx.skip_to(0), 4, "skip across cursor wrap");
        assert_eq!(rx.skip_to(usize::MAX), 0, "ignore a cutoff already consumed");
        assert_eq!(rx.skip_to(3), 1, "skip at most the available data");
        assert!(rx.pop_pair().is_none(), "skipping refreshed the cached tail");
        for lap in 0..20 {
            let samples: Vec<_> = (0..16).map(|i| f32::from_bits(0x80000000 | (lap * 16 + i))).collect();
            assert!(rx.is_empty() && tx.free() == 8);
            assert_eq!(tx.push_interleaved(&samples), 8);
            assert!(tx.is_full() && rx.is_full() && !tx.push_pair(1.0, 2.0));
            let mut out = [0.0; 17];
            assert_eq!(rx.pop_interleaved(&mut out), 8);
            assert!(out.iter().zip(samples).all(|(a, b)| a.to_bits() == b.to_bits()));
            assert!(rx.pop_pair().is_none());
        }
        let (mut tx, mut rx) = StereoSpscRing::channel(127);
        thread::scope(|s| {
            let producer = s.spawn(move || {
                for i in 0..50_001u32 {
                    while !tx.push_pair(f32::from_bits(i), f32::from_bits(!i)) {
                        thread::yield_now();
                    }
                }
            });
            for i in 0..50_001u32 {
                let (l, r) = loop {
                    if let Some(pair) = rx.pop_pair() {
                        break pair;
                    }
                    thread::yield_now();
                };
                assert_eq!((l.to_bits(), r.to_bits()), (i, !i));
            }
            producer.join().unwrap();
            assert!(rx.is_empty());
        });
    }

    fn fade(sine: bool) {
        let cfg = Mrt3BridgeConfig { resume_pairs: 256, ..Default::default() };
        let (mut cb, mut worker) = Mrt3AudioCallbackBridge::new_pair(cfg).unwrap();
        let data: Vec<_> = (0..512)
            .flat_map(|i| {
                let v = if sine { (i as f32 * std::f32::consts::TAU * 220.0 / 48000.0).sin() } else { 1.0 };
                [0.8 * v, -0.6 * v]
            })
            .collect();
        worker.push_playback_f32(&data);
        let mut out = vec![0.0; data.len()];
        cb.process(&[], &mut out);
        assert_eq!(&out[480..], &data[480..]);
        let hold = [out[out.len() - 2], out[out.len() - 1]];
        let mut ramp = vec![0.0; 480];
        cb.process(&[], &mut ramp[..60]);
        worker.push_playback_f32(&data[..510]); // 255 pairs, below the restart threshold
        cb.process(&[], &mut ramp[60..]);
        for (i, lr) in ramp.chunks_exact(2).enumerate() {
            let g = (239 - i) as f32 / 240.0;
            assert_eq!(lr, &[hold[0] * g, hold[1] * g]);
        }
        out.extend(ramp);
        let mut silent = [1.0; 24];
        cb.process(&[], &mut silent);
        assert_eq!(silent, [0.0; 24]);
        out.extend(silent);
        assert_eq!(worker.playback.len(), 255);
        worker.push_playback_f32(&data[510..]);
        let mut recovery = vec![0.0; data.len()];
        cb.process(&[], &mut recovery);
        for (i, (actual, source)) in recovery.chunks_exact(2).zip(data.chunks_exact(2)).enumerate() {
            let gain = (i + 1).min(240) as f32 / 240.0;
            assert_eq!(actual, &[source[0] * gain, source[1] * gain]);
        }
        out.extend(recovery);
        for i in 2..out.len() {
            assert!(out[i].is_finite() && (out[i] - out[i - 2]).abs() < 0.03, "fade discontinuity at {i}");
        }
        assert_eq!(worker.stats().playback_underruns, 1);
        assert_eq!(worker.stats().playback_underrun_pairs, 252);
        worker.reset();
        let mut reset = [0.0; 2];
        cb.process(&[], &mut reset);
        assert_eq!(reset[0], out[out.len() - 2] * (239.0 / 240.0));
    }

    fn reset_flushes_audio() {
        let (mut cb, mut w) =
            Mrt3AudioCallbackBridge::new_pair(Mrt3BridgeConfig { resume_pairs: 2, ..Default::default() }).unwrap();
        let mut out = [1.0; 480];
        cb.process(&[0.25; 12], &mut out);
        assert!(out.iter().all(|&x| x == 0.0));
        assert_eq!(w.stats(), Mrt3BridgeStatsSnapshot::default(), "startup silence");

        // A silent reset consumes only the pre-reset prefix. The new signal starts on sample one.
        w.push_playback_f32(&[0.25; 8]);
        w.reset();
        assert!(w.capture.is_empty());
        w.push_playback_f32(&[0.5; 480]);
        cb.process(&[0.125; 12], &mut out);
        for (i, pair) in out.chunks_exact(2).enumerate() {
            assert_eq!(pair, &[0.5 * ((i + 1) as f32 / 240.0); 2]);
        }
        assert_eq!(w.stats(), Mrt3BridgeStatsSnapshot { playback_flushed_pairs: 4, ..Default::default() });

        // A playing reset emits exactly 240 held-sample fade pairs before releasing its cutoff.
        w.push_playback_f32(&[0.75; 10]);
        w.reset();
        assert!(w.capture.is_empty());
        let mic = [0.625; 2 * MRT3_AUDIO_FRAME_PAIRS];
        cb.process(&mic, &mut out[..2]);
        assert_eq!(w.drain_capture_frame().unwrap(), &mic);
        assert_eq!(w.stats().playback_flushed_pairs, 4);
        w.push_playback_f32(&[-0.5; 480]);
        cb.process(&[], &mut out[2..]);
        for (i, pair) in out.chunks_exact(2).enumerate() {
            assert_eq!(pair, &[0.5 * ((239 - i) as f32 / 240.0); 2]);
        }
        assert_eq!(w.stats(), Mrt3BridgeStatsSnapshot { playback_flushed_pairs: 9, ..Default::default() });
        cb.process(&[], &mut out);
        for (i, pair) in out.chunks_exact(2).enumerate() {
            assert_eq!(pair, &[-0.5 * ((i + 1) as f32 / 240.0); 2]);
        }
        // Reset silence (including a second reset while silent) contributes no missing pairs.
        w.reset();
        cb.process(&[], &mut out);
        cb.process(&[], &mut out);
        assert_eq!(out, [0.0; 480]);
        w.push_playback_f32(&[0.25; 4]);
        w.reset();
        cb.process(&[], &mut []);
        assert_eq!(w.stats(), Mrt3BridgeStatsSnapshot { playback_flushed_pairs: 11, ..Default::default() });
    }

    fn framing_and_counters() {
        let cfg =
            Mrt3BridgeConfig { playback_capacity_pairs: 2048, resume_pairs: 1, fade_ms: 0.0, ..Default::default() };
        let (mut cb, mut network) = Mrt3AudioCallbackBridge::new_pair(cfg).unwrap();
        let capture = vec![0.25; 2 * MRT3_AUDIO_FRAME_PAIRS];
        for (i, kind) in [AudioFrameKind::Pcm16, AudioFrameKind::F32].into_iter().enumerate() {
            cb.process(&capture[..2], &mut []);
            assert!(network.drain_capture_frame().is_none());
            cb.process(&capture[2..], &mut []);
            let (idx, bytes) = network.encode_capture_frame(kind, Instant::now()).unwrap();
            assert_eq!(idx, i as u32);
            assert_eq!(&bytes[..4], b"FRFL");
            let (header, n) = network.push_wire_audio_frame(&bytes).unwrap();
            assert_eq!((header.channels, header.frame_index, header.kind, n), (2, idx, kind, MRT3_AUDIO_FRAME_PAIRS));
            let mut out = vec![0.0; capture.len()];
            cb.process(&[], &mut out);
            assert_eq!(capture, out);
        }
        let header = AudioFrameHeader {
            kind: AudioFrameKind::F32,
            channels: 1,
            frames_per_ch: 2,
            sample_rate_hz: 48000,
            frame_index: 42,
        };
        let payload = wire::f32_to_audio_payload(header.kind, &[0.3, -0.5]);
        network.push_wire_audio_frame(&wire::encode_audio_frame(header, &payload)).unwrap();
        let mut out = [0.0; 4];
        cb.process(&[], &mut out);
        assert_eq!(out, [0.3, 0.3, -0.5, -0.5]);
        assert!(network
            .push_wire_audio_frame(&wire::encode_audio_frame(
                AudioFrameHeader { sample_rate_hz: 44100, ..header },
                &payload
            ))
            .is_err());
        assert!(network.push_playback_pcm16_le(&[0; 3]).is_err());
        assert_eq!(network.push_playback_pcm16_le(&[0, 64, 0, 128]).unwrap(), 1);
        cb.process(&[], &mut out[..2]);
        assert_eq!(out[..2], [0.5, -1.0]);
        network.push_playback_f32(&[f32::NAN, f32::INFINITY]);
        cb.process(&[f32::NEG_INFINITY, f32::NAN], &mut out[..2]);
        assert_eq!(out[..2], [0.0, 0.0]);
        assert_eq!(network.capture.pop_pair(), Some((0.0, 0.0)));
        let cap = cb.capture.capacity();
        let mut input = vec![0.25; (cap + 5) * 2];
        input[cap * 2..].fill(0.75);
        cb.process(&input, &mut []);
        let mut captured = vec![0.0; cap * 2];
        assert_eq!(network.capture.pop_interleaved(&mut captured), cap);
        assert!(captured.iter().all(|&x| x == 0.25));
        let pcap = cb.playback.capacity();
        assert_eq!(network.push_playback_f32(&input[..(pcap + 7) * 2]), pcap);
        assert_eq!(network.push_playback_f32(&[9.0; 4]), 0);
        let stats = network.stats();
        assert_eq!((stats.capture_overruns, stats.capture_overrun_pairs), (1, 5));
        assert_eq!((stats.playback_overruns, stats.playback_overrun_pairs), (2, 9));
        let mut retained = vec![0.0; 2 * pcap];
        cb.playback.pop_interleaved(&mut retained);
        assert!(retained.iter().all(|&x| x == 0.25), "playback overrun keeps the oldest queued pairs");
        let before = (
            cb.capture.ring.slots.as_ptr(),
            cb.playback.ring.slots.as_ptr(),
            network.frame.as_ptr(),
            cb.capture.capacity(),
            cb.playback.capacity(),
            network.frame.len(),
        );
        for _ in 0..10_000 {
            cb.process(&[0.2; 8], &mut out);
        }
        assert_eq!(
            before,
            (
                cb.capture.ring.slots.as_ptr(),
                cb.playback.ring.slots.as_ptr(),
                network.frame.as_ptr(),
                cb.capture.capacity(),
                cb.playback.capacity(),
                network.frame.len()
            )
        );
    }

    fn calibration() {
        let (mut cb, mut net) = Mrt3AudioCallbackBridge::new_pair(Default::default()).unwrap();
        let start = Instant::now();
        let frame = [0.0; 2 * MRT3_AUDIO_FRAME_PAIRS];
        let ms = |n| Duration::from_millis(n);
        for i in 0..2 {
            cb.process(&frame, &mut []);
            net.encode_capture_frame(AudioFrameKind::Pcm16, start + ms(40 * i)).unwrap();
        }
        net.push_playback_f32(&frame);
        cb.process(&frame[..960], &mut []);
        assert_eq!((net.capture_buffered_ms(), net.playback_buffered_ms()), (10.0, 40.0));
        assert_eq!(net.observe_server_output(0, 1, false, start + ms(65)), None);
        // Output zero accompanies input one. RTT 25 + capture 10 + playback 40 + server 80.
        assert_eq!(net.observe_server_output(0, 1, true, start + ms(65)), Some(165.0));
        assert_eq!(net.observe_server_output(0, 1, true, start + ms(65)), None);
        let mut last_update = start + ms(65);
        for i in 2..160 {
            let at = start + ms(i * 40);
            cb.process(&frame, &mut []);
            let (idx, _) = net.encode_capture_frame(AudioFrameKind::Pcm16, at).unwrap();
            let rtt = if i < 20 { 26 } else { 360 };
            let now = at + ms(rtt);
            let previous = net.current_offset_ms();
            if let Some(offset) = net.observe_server_output(idx - 1, 1, true, now) {
                assert!(i >= 20, "1 ms variation stays within deadband");
                assert!(now.duration_since(last_update) >= CONTROL_INTERVAL);
                assert!((0.0..=previous).contains(&offset));
                last_update = now;
            }
        }
        assert_eq!(net.current_offset_ms(), 0.0);
        let mut saw_intermediate = false;
        for i in 170..360 {
            let at = start + ms(i * 40);
            cb.process(&frame, &mut []);
            let (idx, _) = net.encode_capture_frame(AudioFrameKind::Pcm16, at).unwrap();
            let now = at + ms(25);
            let old = net.current_offset_ms();
            if let Some(offset) = net.observe_server_output(idx - 1, 1, true, now) {
                assert!(offset > old && offset <= 165.0);
                assert!(now.duration_since(last_update) >= CONTROL_INTERVAL);
                saw_intermediate |= offset < 160.0;
                last_update = now;
            }
        }
        assert!(saw_intermediate && net.current_offset_ms() >= 163.0, "EMA follows the recovered RTT");
        assert!(net.observe_server_output(0, u64::MAX, true, last_update).is_none());
    }

    #[test]
    fn audio_pipe_callback_zero_alloc_underrun_fade() {
        ring_fifo();
        reset_flushes_audio();
        fade(false);
        fade(true);
        framing_and_counters();
        calibration();
    }
}
