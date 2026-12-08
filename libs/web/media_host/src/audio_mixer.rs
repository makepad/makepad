#![forbid(unsafe_code)]

//! Lock-free, zero-allocation realtime audio mixer for browser `<video>` and `<audio>` elements.
//!
//! Supports up to [`MAX_VOICES`] concurrent media voices. Each voice owns a power-of-two SPSC
//! stereo ring buffer (`RING_FRAMES = 32_768`, ~682 ms at 48 kHz) whose slots carry per-frame
//! `(left, right, pts_ns, generation)`. The realtime audio callback performs zero locks and zero
//! heap allocations, drops stale-generation frames immediately after a seek flush, resamples
//! linearly when `device_rate != 48_000` or `playback_rate != 1.0`, sums voices with soft clipping,
//! and publishes [`AudioClockSnapshot`] for A/V sync.
//!
//! It also mixes up to [`MAX_WEBAUDIO_SLOTS`] live `AudioContext` renderers. A voice tapped by a
//! `MediaElementAudioSourceNode` feeds its 48 kHz frames to the tap instead of the speakers; voices
//! mix before the WebAudio slots in the same callback, so the tap adds no buffer latency. The
//! callback only `try_lock`s (a contended slot or tap skips one block) and never drops a source.

use makepad_platform::audio::{AudioBuffer, AudioInfo};
use makepad_web_types::media::{
    AudioClockSnapshot, AudioOutputHandle, AudioOutputSlot, AudioRenderSource, MediaAudioTap,
};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

/// Maximum concurrent `<video>` / `<audio>` voices mixed into the browser audio output.
pub const MAX_VOICES: usize = 16;
/// Fixed SPSC ring capacity per voice in stereo frames (power of two: ~682 ms at 48 kHz).
pub const RING_FRAMES: usize = 32_768;
const RING_MASK: usize = RING_FRAMES - 1;
/// Canonical internal mixer bus sample rate (matches Opus native 48 kHz).
pub const MIXER_SAMPLE_RATE: u32 = 48_000;
/// Maximum live `AudioContext` renderers mixed into the browser audio output.
pub const MAX_WEBAUDIO_SLOTS: usize = 16;
const TAP_CHUNK: usize = 256;

/// Monotonic host clock in nanoseconds since process-local epoch.
pub fn monotonic_now_ns() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    let elapsed = START.get_or_init(Instant::now).elapsed();
    elapsed.as_nanos().min(u128::from(u64::MAX)) as u64
}

/// One voice's lock-free SPSC ring buffer + atomic playback/clock state.
pub struct AudioVoice {
    active: AtomicBool,
    playing: AtomicBool,
    gain_bits: AtomicU32,
    rate_bits: AtomicU32,
    generation: AtomicU64,
    clock_generation: AtomicU64,
    played_pts_ns: AtomicI64,
    host_time_ns: AtomicU64,
    eos_queued: AtomicBool,
    eos_generation: AtomicU64,
    eos_drained: AtomicBool,
    write_pos: AtomicU64,
    read_pos: AtomicU64,
    /// Fractional sample offset within `read_pos` (f64 bits), mutated only on the audio thread.
    frac_pos_bits: AtomicU64,
    l: Box<[AtomicU32]>,
    r: Box<[AtomicU32]>,
    pts: Box<[AtomicI64]>,
    gen: Box<[AtomicU64]>,
    /// Set while `tap` diverts this voice; read by the audio thread before touching `tap`.
    has_tap: AtomicBool,
    tap: Mutex<Option<Arc<dyn MediaAudioTap>>>,
    /// Fractional 48 kHz frame carried between tapped callbacks (f64 bits, audio thread only).
    tap_frac_bits: AtomicU64,
}

impl AudioVoice {
    fn new() -> Self {
        let mut l = Vec::with_capacity(RING_FRAMES);
        let mut r = Vec::with_capacity(RING_FRAMES);
        let mut pts = Vec::with_capacity(RING_FRAMES);
        let mut gen = Vec::with_capacity(RING_FRAMES);
        for _ in 0..RING_FRAMES {
            l.push(AtomicU32::new(0));
            r.push(AtomicU32::new(0));
            pts.push(AtomicI64::new(0));
            gen.push(AtomicU64::new(0));
        }
        Self {
            active: AtomicBool::new(false),
            playing: AtomicBool::new(false),
            gain_bits: AtomicU32::new(1.0_f32.to_bits()),
            rate_bits: AtomicU32::new(1.0_f32.to_bits()),
            generation: AtomicU64::new(0),
            clock_generation: AtomicU64::new(0),
            played_pts_ns: AtomicI64::new(0),
            host_time_ns: AtomicU64::new(0),
            eos_queued: AtomicBool::new(false),
            eos_generation: AtomicU64::new(0),
            eos_drained: AtomicBool::new(false),
            write_pos: AtomicU64::new(0),
            read_pos: AtomicU64::new(0),
            frac_pos_bits: AtomicU64::new(0.0_f64.to_bits()),
            l: l.into_boxed_slice(),
            r: r.into_boxed_slice(),
            pts: pts.into_boxed_slice(),
            gen: gen.into_boxed_slice(),
            has_tap: AtomicBool::new(false),
            tap: Mutex::new(None),
            tap_frac_bits: AtomicU64::new(0.0_f64.to_bits()),
        }
    }

    /// Diverts this voice into `tap` (or back to the speakers with `None`). Called off the audio
    /// thread; the replaced tap is dropped here, never on the audio thread.
    pub fn set_tap(&self, tap: Option<Arc<dyn MediaAudioTap>>) {
        let on = tap.is_some();
        if !on {
            self.has_tap.store(false, Ordering::Release);
        }
        let old = match self.tap.lock() {
            Ok(mut g) => std::mem::replace(&mut *g, tap),
            Err(p) => std::mem::replace(&mut *p.into_inner(), tap),
        };
        self.tap_frac_bits.store(0.0_f64.to_bits(), Ordering::Relaxed);
        if on {
            self.has_tap.store(true, Ordering::Release);
        }
        drop(old);
    }

    /// Whether a `MediaElementAudioSourceNode` currently diverts this voice.
    pub fn is_tapped(&self) -> bool {
        self.has_tap.load(Ordering::Acquire)
    }

    fn reset_for_claim(&self) {
        self.set_tap(None);
        let next_gen = self.generation.load(Ordering::Acquire).wrapping_add(1);
        self.playing.store(false, Ordering::Release);
        self.gain_bits.store(1.0_f32.to_bits(), Ordering::Release);
        self.rate_bits.store(1.0_f32.to_bits(), Ordering::Release);
        self.eos_queued.store(false, Ordering::Release);
        self.eos_drained.store(false, Ordering::Release);
        self.played_pts_ns.store(0, Ordering::Relaxed);
        self.host_time_ns.store(monotonic_now_ns(), Ordering::Relaxed);
        self.generation.store(next_gen, Ordering::Release);
        self.clock_generation.store(next_gen, Ordering::Release);
        self.active.store(true, Ordering::Release);
    }

    /// Current generation counter of this voice.
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    /// Update playback state atomically (non-blocking).
    pub fn set_playback_state(&self, playing: bool, volume: f32, muted: bool, rate: f64) {
        let gain = if muted || !volume.is_finite() {
            0.0
        } else {
            volume.clamp(0.0, 1.0)
        };
        let clamped_rate = if rate.is_finite() && rate > 0.0 {
            (rate as f32).clamp(0.0625, 16.0)
        } else {
            1.0
        };
        self.gain_bits.store(gain.to_bits(), Ordering::Release);
        self.rate_bits.store(clamped_rate.to_bits(), Ordering::Release);
        self.playing.store(playing, Ordering::Release);
    }

    /// Bump generation so the realtime audio callback discards all older queued audio without
    /// blocking, and anchor the master clock at `target_pts_ns`.
    pub fn flush(&self, generation: u64, target_pts_ns: i64) {
        self.eos_queued.store(false, Ordering::Release);
        self.eos_drained.store(false, Ordering::Release);
        self.generation.store(generation, Ordering::Release);
        self.played_pts_ns.store(target_pts_ns, Ordering::Relaxed);
        self.host_time_ns.store(monotonic_now_ns(), Ordering::Relaxed);
        self.clock_generation.store(generation, Ordering::Release);
    }

    /// Mark end-of-stream for `generation`; `drained_eos` turns true once all frames play out.
    pub fn mark_eos(&self, generation: u64) {
        if self.generation.load(Ordering::Acquire) != generation {
            return;
        }
        self.eos_generation.store(generation, Ordering::Release);
        self.eos_queued.store(true, Ordering::Release);
    }

    /// Free stereo-frame slots currently available in the ring.
    pub fn free_frames(&self) -> usize {
        let w = self.write_pos.load(Ordering::Relaxed);
        let r = self.read_pos.load(Ordering::Acquire);
        RING_FRAMES.saturating_sub(w.saturating_sub(r) as usize)
    }

    /// Buffered stereo frames currently ahead of the DAC.
    pub fn buffered_frames(&self) -> u32 {
        let w = self.write_pos.load(Ordering::Acquire);
        let r = self.read_pos.load(Ordering::Acquire);
        w.saturating_sub(r).min(u64::from(u32::MAX)) as u32
    }

    /// Push up to `samples.len() / 2` interleaved 48 kHz stereo frames for `generation`.
    /// Returns the number of stereo frames accepted (if `generation` is stale, returns all
    /// frames as accepted-and-discarded so the caller moves on immediately).
    pub fn push_interleaved_48k_stereo(
        &self,
        generation: u64,
        start_pts_ns: i64,
        samples: &[f32],
    ) -> usize {
        let total_frames = samples.len() / 2;
        if total_frames == 0 {
            return 0;
        }
        if self.generation.load(Ordering::Acquire) != generation {
            return total_frames;
        }
        let w = self.write_pos.load(Ordering::Relaxed);
        let r = self.read_pos.load(Ordering::Acquire);
        let free = RING_FRAMES.saturating_sub(w.saturating_sub(r) as usize);
        let to_write = free.min(total_frames);
        if to_write == 0 {
            return 0;
        }
        for i in 0..to_write {
            let slot = ((w + i as u64) as usize) & RING_MASK;
            let pts_offset =
                ((i as i128 * 1_000_000_000) / i128::from(MIXER_SAMPLE_RATE)) as i64;
            self.l[slot].store(samples[i * 2].to_bits(), Ordering::Relaxed);
            self.r[slot].store(samples[i * 2 + 1].to_bits(), Ordering::Relaxed);
            self.pts[slot].store(start_pts_ns.saturating_add(pts_offset), Ordering::Relaxed);
            self.gen[slot].store(generation, Ordering::Relaxed);
        }
        self.write_pos.store(w + to_write as u64, Ordering::Release);
        to_write
    }

    /// Latest audio master-clock snapshot.
    pub fn clock_snapshot(&self) -> AudioClockSnapshot {
        let generation = self.clock_generation.load(Ordering::Acquire);
        let played_pts_ns = self.played_pts_ns.load(Ordering::Relaxed);
        let host_time_ns = self.host_time_ns.load(Ordering::Relaxed);
        let buffered_frames = self.buffered_frames();
        let drained_eos = self.eos_drained.load(Ordering::Acquire);
        AudioClockSnapshot {
            played_pts_ns,
            host_time_ns,
            buffered_frames,
            generation,
            drained_eos,
        }
    }

    /// Mix this voice into `left` / `right` on the realtime audio thread, or, when tapped, hand the
    /// 48 kHz frames this block consumes to the tap and add nothing (zero allocs, `try_lock` only).
    fn mix_into(&self, out_rate: f64, host_time_ns: u64, left: &mut [f32], right: &mut [f32]) {
        if !self.has_tap.load(Ordering::Acquire) {
            return self.mix_core(out_rate, host_time_ns, left, right);
        }
        let safe_out_rate = if out_rate.is_finite() && out_rate > 1000.0 { out_rate } else { f64::from(MIXER_SAMPLE_RATE) };
        let frames = left.len().min(right.len()) as f64;
        let exact = frames * f64::from(MIXER_SAMPLE_RATE) / safe_out_rate
            + f64::from_bits(self.tap_frac_bits.load(Ordering::Relaxed));
        let mut want = exact.floor() as usize;
        self.tap_frac_bits.store((exact - want as f64).to_bits(), Ordering::Relaxed);
        let (mut tl, mut tr) = ([0.0f32; TAP_CHUNK], [0.0f32; TAP_CHUNK]);
        while want > 0 {
            let n = want.min(TAP_CHUNK);
            tl[..n].fill(0.0);
            tr[..n].fill(0.0);
            self.mix_core(f64::from(MIXER_SAMPLE_RATE), host_time_ns, &mut tl[..n], &mut tr[..n]);
            if let Ok(guard) = self.tap.try_lock() {
                if let Some(tap) = guard.as_ref() {
                    tap.push_48k_stereo(&tl[..n], &tr[..n]);
                }
            }
            want -= n;
        }
    }

    fn mix_core(&self, out_rate: f64, host_time_ns: u64, left: &mut [f32], right: &mut [f32]) {
        if !self.active.load(Ordering::Acquire) {
            return;
        }
        let cur_gen = self.generation.load(Ordering::Acquire);
        let mut r = self.read_pos.load(Ordering::Relaxed);
        let w = self.write_pos.load(Ordering::Acquire);
        let mut frac = f64::from_bits(self.frac_pos_bits.load(Ordering::Relaxed));

        // Always drop stale-generation frames even when paused so buffers drain after flush.
        let mut dropped_stale = false;
        while r < w {
            let slot = (r as usize) & RING_MASK;
            if self.gen[slot].load(Ordering::Relaxed) < cur_gen {
                r += 1;
                dropped_stale = true;
            } else {
                break;
            }
        }
        if dropped_stale {
            frac = 0.0;
            self.read_pos.store(r, Ordering::Release);
            self.frac_pos_bits.store(frac.to_bits(), Ordering::Relaxed);
        }

        if !self.playing.load(Ordering::Acquire) {
            return;
        }

        let gain = f32::from_bits(self.gain_bits.load(Ordering::Acquire));
        let rate = f64::from(f32::from_bits(self.rate_bits.load(Ordering::Acquire)))
            .clamp(0.0625, 16.0);
        let safe_out_rate = if out_rate.is_finite() && out_rate > 1000.0 {
            out_rate
        } else {
            f64::from(MIXER_SAMPLE_RATE)
        };
        let step = (f64::from(MIXER_SAMPLE_RATE) / safe_out_rate) * rate;
        let frames = left.len().min(right.len());

        let mut last_pts: Option<i64> = None;

        if (step - 1.0).abs() < 1e-6 && frac == 0.0 {
            // Fast 1:1 48 kHz path: zero interpolation math.
            for i in 0..frames {
                while r < w {
                    let slot = (r as usize) & RING_MASK;
                    let g = self.gen[slot].load(Ordering::Relaxed);
                    if g < cur_gen {
                        r += 1;
                    } else {
                        break;
                    }
                }
                if r >= w {
                    break;
                }
                let slot = (r as usize) & RING_MASK;
                let g = self.gen[slot].load(Ordering::Relaxed);
                if g != cur_gen {
                    break;
                }
                let sl = f32::from_bits(self.l[slot].load(Ordering::Relaxed));
                let sr = f32::from_bits(self.r[slot].load(Ordering::Relaxed));
                left[i] += sl * gain;
                right[i] += sr * gain;
                last_pts = Some(self.pts[slot].load(Ordering::Relaxed));
                r += 1;
            }
        } else {
            // Linear resampling path (handles 44.1 kHz DACs and playbackRate != 1.0).
            for i in 0..frames {
                while r < w {
                    let slot = (r as usize) & RING_MASK;
                    if self.gen[slot].load(Ordering::Relaxed) < cur_gen {
                        r += 1;
                        frac = 0.0;
                    } else {
                        break;
                    }
                }
                if r >= w {
                    break;
                }
                let slot0 = (r as usize) & RING_MASK;
                if self.gen[slot0].load(Ordering::Relaxed) != cur_gen {
                    break;
                }
                let l0 = f32::from_bits(self.l[slot0].load(Ordering::Relaxed));
                let r0 = f32::from_bits(self.r[slot0].load(Ordering::Relaxed));
                let t = frac as f32;
                let (sl, sr) = if r + 1 < w {
                    let slot1 = ((r + 1) as usize) & RING_MASK;
                    if self.gen[slot1].load(Ordering::Relaxed) == cur_gen {
                        let l1 = f32::from_bits(self.l[slot1].load(Ordering::Relaxed));
                        let r1 = f32::from_bits(self.r[slot1].load(Ordering::Relaxed));
                        (l0 + (l1 - l0) * t, r0 + (r1 - r0) * t)
                    } else {
                        (l0, r0)
                    }
                } else {
                    (l0, r0)
                };
                left[i] += sl * gain;
                right[i] += sr * gain;
                last_pts = Some(self.pts[slot0].load(Ordering::Relaxed));
                frac += step;
                let advance = frac.floor() as u64;
                if advance > 0 {
                    r = r.saturating_add(advance).min(w);
                    frac -= advance as f64;
                }
            }
        }

        self.read_pos.store(r, Ordering::Release);
        self.frac_pos_bits.store(frac.to_bits(), Ordering::Relaxed);

        if let Some(pts) = last_pts {
            self.played_pts_ns.store(pts, Ordering::Relaxed);
            self.host_time_ns.store(host_time_ns, Ordering::Relaxed);
            self.clock_generation.store(cur_gen, Ordering::Release);
        }

        if r >= w
            && self.eos_queued.load(Ordering::Acquire)
            && self.eos_generation.load(Ordering::Acquire) == cur_gen
        {
            self.eos_drained.store(true, Ordering::Release);
        }
    }
}

/// RAII handle owning one voice slot inside [`BrowserAudioMixer`].
pub struct VoiceHandle {
    mixer: Arc<BrowserAudioMixer>,
    slot: usize,
    voice: Arc<AudioVoice>,
}

impl VoiceHandle {
    pub fn voice(&self) -> &Arc<AudioVoice> {
        &self.voice
    }

    pub fn release(self) {
        drop(self);
    }
}

impl Drop for VoiceHandle {
    fn drop(&mut self) {
        self.voice.set_tap(None);
        self.voice.playing.store(false, Ordering::Release);
        self.voice.active.store(false, Ordering::Release);
        self.mixer.slot_claimed[self.slot].store(false, Ordering::Release);
    }
}

/// One `AudioContext` output slot. `source` is locked only on attach/release (UI thread); the
/// audio thread `try_lock`s it.
#[derive(Default)]
struct WebAudioSlot {
    claimed: AtomicBool,
    active: AtomicBool,
    muted: AtomicBool,
    source: Mutex<Option<Box<dyn AudioRenderSource>>>,
}

/// The [`AudioOutputSlot`] behind an [`AudioOutputHandle`] from [`BrowserAudioMixer::attach_webaudio`].
struct WebAudioSlotHandle {
    mixer: Arc<BrowserAudioMixer>,
    slot: usize,
}

impl AudioOutputSlot for WebAudioSlotHandle {
    fn set_muted(&self, muted: bool) {
        self.mixer.webaudio[self.slot].muted.store(muted, Ordering::Release);
    }

    fn release(&self) -> Option<Box<dyn AudioRenderSource>> {
        let slot = &self.mixer.webaudio[self.slot];
        slot.active.store(false, Ordering::Release);
        let old = match slot.source.lock() {
            Ok(mut g) => g.take(),
            Err(p) => p.into_inner().take(),
        };
        slot.muted.store(false, Ordering::Release);
        slot.claimed.store(false, Ordering::Release);
        old
    }
}

/// Receives what the speakers play, for software echo cancellation of a microphone capture.
/// Called on the realtime audio thread once per rendered block: it must not block or allocate.
pub trait AecRenderTap: Send + Sync {
    /// One block of the final mix as planar stereo at the output device's `sample_rate`.
    fn push_render_stereo(&self, sample_rate: f64, left: &[f32], right: &[f32]);
}

/// Shared multi-voice realtime browser audio mixer.
pub struct BrowserAudioMixer {
    voices: [OnceLock<Arc<AudioVoice>>; MAX_VOICES],
    slot_claimed: [AtomicBool; MAX_VOICES],
    webaudio: [WebAudioSlot; MAX_WEBAUDIO_SLOTS],
    /// Set while `aec_tap` holds a tap; the audio thread reads it before touching the lock.
    has_aec_tap: AtomicBool,
    aec_tap: Mutex<Option<Arc<dyn AecRenderTap>>>,
}

impl Default for BrowserAudioMixer {
    fn default() -> Self {
        Self::new()
    }
}

impl BrowserAudioMixer {
    pub fn new() -> Self {
        Self {
            voices: std::array::from_fn(|_| OnceLock::new()),
            slot_claimed: std::array::from_fn(|_| AtomicBool::new(false)),
            webaudio: std::array::from_fn(|_| WebAudioSlot::default()),
            has_aec_tap: AtomicBool::new(false),
            aec_tap: Mutex::new(None),
        }
    }

    /// Hands every rendered block to `tap` (or stops with `None`). Called off the audio thread; the
    /// replaced tap is dropped here. Without a tap the render path costs one atomic load.
    pub fn set_aec_render_tap(&self, tap: Option<Arc<dyn AecRenderTap>>) {
        let on = tap.is_some();
        if !on {
            self.has_aec_tap.store(false, Ordering::Release);
        }
        let old = match self.aec_tap.lock() {
            Ok(mut g) => std::mem::replace(&mut *g, tap),
            Err(p) => std::mem::replace(&mut *p.into_inner(), tap),
        };
        if on {
            self.has_aec_tap.store(true, Ordering::Release);
        }
        drop(old);
    }

    /// Mixes `source` (one live `AudioContext`) into the output until the handle closes or drops;
    /// `None` when all [`MAX_WEBAUDIO_SLOTS`] are taken.
    pub fn attach_webaudio(self: &Arc<Self>, source: Box<dyn AudioRenderSource>) -> Option<AudioOutputHandle> {
        let slot = (0..MAX_WEBAUDIO_SLOTS).find(|&i| {
            self.webaudio[i].claimed.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire).is_ok()
        })?;
        let s = &self.webaudio[slot];
        let old = match s.source.lock() {
            Ok(mut g) => g.replace(source),
            Err(p) => p.into_inner().replace(source),
        };
        drop(old);
        s.muted.store(false, Ordering::Release);
        s.active.store(true, Ordering::Release);
        Some(AudioOutputHandle::new(Box::new(WebAudioSlotHandle { mixer: Arc::clone(self), slot })))
    }

    /// Live (attached, not yet finished) WebAudio slots.
    pub fn active_webaudio_slots(&self) -> usize {
        self.webaudio.iter().filter(|s| s.active.load(Ordering::Acquire)).count()
    }

    /// Claim a voice slot for a new `<video>`/`<audio>` session (returns `None` if all 16 busy).
    pub fn allocate_voice(self: &Arc<Self>) -> Option<VoiceHandle> {
        for slot in 0..MAX_VOICES {
            if self.slot_claimed[slot]
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                let voice = Arc::clone(self.voices[slot].get_or_init(|| Arc::new(AudioVoice::new())));
                voice.reset_for_claim();
                return Some(VoiceHandle {
                    mixer: Arc::clone(self),
                    slot,
                    voice,
                });
            }
        }
        None
    }

    /// Render one block of mixed stereo output into planar `left`/`right` buffers.
    /// Zero allocations, zero locks — safe for realtime OS audio threads.
    pub fn render(&self, sample_rate: f64, host_time_ns: u64, left: &mut [f32], right: &mut [f32]) {
        left.fill(0.0);
        right.fill(0.0);
        for slot in 0..MAX_VOICES {
            if let Some(voice) = self.voices[slot].get() {
                voice.mix_into(sample_rate, host_time_ns, left, right);
            }
        }
        let device_rate = if sample_rate.is_finite() && sample_rate >= 1.0 { sample_rate.round() as u32 } else { MIXER_SAMPLE_RATE };
        for slot in &self.webaudio {
            if !slot.active.load(Ordering::Acquire) {
                continue;
            }
            // A muted slot renders nothing: zero frames only lets it take its queued commands.
            let muted = slot.muted.load(Ordering::Acquire);
            if let Ok(mut guard) = slot.source.try_lock() {
                if let Some(src) = guard.as_mut() {
                    let (l, r) = if muted { (&mut [][..], &mut [][..]) } else { (&mut *left, &mut *right) };
                    if !src.render_add(device_rate, host_time_ns, l, r) {
                        slot.active.store(false, Ordering::Release);
                    }
                }
            }
        }
        for s in left.iter_mut().chain(right.iter_mut()) {
            *s = if s.is_finite() { s.clamp(-1.0, 1.0) } else { 0.0 };
        }
        if self.has_aec_tap.load(Ordering::Acquire) {
            if let Ok(guard) = self.aec_tap.try_lock() {
                if let Some(tap) = guard.as_ref() {
                    tap.push_render_stereo(sample_rate, left, right);
                }
            }
        }
    }

    /// Render directly into a Makepad [`AudioBuffer`] inside `cx.audio_output(0, ...)`.
    pub fn render_audio_buffer(&self, info: AudioInfo, output: &mut AudioBuffer) {
        let host_time_ns = monotonic_now_ns();
        let channels = output.channel_count();
        if channels == 0 || output.frame_count() == 0 {
            return;
        }
        if channels >= 2 {
            let frames = output.frame_count();
            let (first, rest) = output.data.split_at_mut(frames);
            let right = &mut rest[..frames];
            self.render(info.sample_rate, host_time_ns, first, right);
            for ch in 2..channels {
                output.channel_mut(ch).fill(0.0);
            }
        } else {
            // Mono output device: mix stereo into channel 0.
            let frames = output.frame_count();
            let mono = output.channel_mut(0);
            mono.fill(0.0);
            let mut tmp_l = [0.0f32; 256];
            let mut tmp_r = [0.0f32; 256];
            let mut off = 0;
            while off < frames {
                let n = (frames - off).min(tmp_l.len());
                self.render(info.sample_rate, host_time_ns, &mut tmp_l[..n], &mut tmp_r[..n]);
                for i in 0..n {
                    mono[off + i] = ((tmp_l[i] + tmp_r[i]) * 0.5).clamp(-1.0, 1.0);
                }
                off += n;
            }
        }
    }
}
